//! Request identity and cancellation, with opt-in asynchronous render admission.
//! The two-request scheduler regressed Area dispatch latency in D66 window A/B.
//! Keep it experimental until a replacement demonstrates a consistent benefit.
use std::{
    collections::HashMap,
    future::Future,
    hash::Hash,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Instant,
};

pub(crate) fn legacy() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| std::env::var("KITAB_PDF_SCHEDULE_LEGACY").as_deref() == Ok("1"))
}
pub(crate) fn enabled() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    !legacy()
        && *VALUE.get_or_init(|| std::env::var("KITAB_PDF_SCHEDULE_PRIORITY").as_deref() == Ok("1"))
}
#[derive(Clone)]
pub(crate) struct Ticket(Arc<Request>);
struct Request {
    live: AtomicBool,
    trace_cancel: AtomicBool,
    revoked: OnceLock<Instant>,
    priority: AtomicUsize,
    viewport_managed: bool,
    queue: Mutex<Weak<Queue>>,
}
impl Ticket {
    pub(crate) fn new(priority: usize) -> Self {
        Self::with_policy(priority, true)
    }
    fn with_policy(priority: usize, viewport_managed: bool) -> Self {
        Self(Arc::new(Request {
            live: AtomicBool::new(true),
            trace_cancel: AtomicBool::new(false),
            revoked: OnceLock::new(),
            priority: AtomicUsize::new(priority),
            viewport_managed,
            queue: Mutex::new(Weak::new()),
        }))
    }
    fn wake(&self) {
        let queue = self.0.queue.lock().unwrap().upgrade();
        if let Some(queue) = queue {
            queue.wake();
        }
    }
    pub(crate) fn live(&self) -> bool {
        self.0.live.load(Ordering::Acquire)
    }
    /// Enable before sharing the request with workers or cancellers. Keeping this
    /// inline avoids a diagnostic allocation and clock reads on the default path.
    pub(crate) fn enable_cancel_trace(&self) {
        self.0.trace_cancel.store(true, Ordering::Release);
    }
    pub(crate) fn revoked_at(&self) -> Option<Instant> {
        self.0.revoked.get().copied()
    }
    pub(crate) fn cancel(&self) {
        self.cancel_with_clock(Instant::now);
    }
    fn cancel_with_clock(&self, now: impl FnOnce() -> Instant) {
        if self.0.trace_cancel.load(Ordering::Acquire) {
            // OnceLock retains the first sample across repeated/concurrent calls.
            // Publish it before live=false so an Acquire observer of cancellation
            // can also see the revocation timestamp. Never infer it at receipt.
            self.0.revoked.get_or_init(now);
        }
        self.0.live.store(false, Ordering::Release);
        self.wake();
    }
    pub(crate) fn priority(&self, value: usize) {
        if self.0.priority.swap(value, Ordering::AcqRel) != value {
            self.wake();
        }
    }
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
pub(crate) struct Pending<K: Eq + Hash> {
    entries: HashMap<K, Ticket>,
    generation: Option<u64>,
}
impl<K: Eq + Hash> Default for Pending<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            generation: None,
        }
    }
}
impl<K: Eq + Hash> Pending<K> {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
    pub(crate) fn clear(&mut self) {
        for t in self.entries.values() {
            t.cancel();
        }
        self.entries.clear();
    }
    pub(crate) fn generation(&mut self, generation: u64) {
        if self.generation != Some(generation) {
            self.clear();
            self.generation = Some(generation);
        }
    }
    pub(crate) fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }
    pub(crate) fn insert(&mut self, key: K, priority: usize) -> Option<Ticket> {
        self.insert_with_policy(key, priority, true)
    }
    pub(crate) fn insert_with_policy(
        &mut self,
        key: K,
        priority: usize,
        viewport_managed: bool,
    ) -> Option<Ticket> {
        if let Some(t) = self.entries.get(&key) {
            t.priority(priority.min(t.0.priority.load(Ordering::Acquire)));
            return None;
        }
        let t = Ticket::with_policy(priority, viewport_managed);
        self.entries.insert(key, t.clone());
        Some(t)
    }
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(crate) fn retain_viewport(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|k, t| {
            if !t.0.viewport_managed || keep(k) {
                true
            } else {
                t.cancel();
                false
            }
        });
    }
    pub(crate) fn remove(&mut self, key: &K, ticket: &Ticket) -> bool {
        if self.entries.get(key).is_some_and(|t| t.same(ticket)) {
            self.entries.remove(key);
            true
        } else {
            false
        }
    }
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|k, t| {
            if keep(k) {
                true
            } else {
                t.cancel();
                false
            }
        });
    }
    pub(crate) fn priorities(&self, mut priority: impl FnMut(&K) -> usize) {
        for (k, t) in &self.entries {
            if t.0.viewport_managed {
                t.priority(priority(k));
            }
        }
    }
}
impl<K: Eq + Hash> Drop for Pending<K> {
    fn drop(&mut self) {
        self.clear();
    }
}
struct Entry {
    id: usize,
    request: Weak<Request>,
    waker: Waker,
}
struct State {
    active: usize,
    next: usize,
    entries: Vec<Entry>,
}
struct Queue {
    limit: usize,
    state: Mutex<State>,
}
impl Queue {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            state: Mutex::new(State {
                active: 0,
                next: 0,
                entries: Vec::new(),
            }),
        })
    }
    fn wake(&self) {
        let wakers: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|e| e.waker.clone())
            .collect();
        for w in wakers {
            w.wake();
        }
    }
    fn acquire(self: &Arc<Self>, ticket: Ticket) -> Admission {
        *ticket.0.queue.lock().unwrap() = Arc::downgrade(self);
        Admission {
            queue: self.clone(),
            ticket,
            id: None,
            bypass: false,
        }
    }
}
fn global() -> &'static Arc<Queue> {
    static QUEUE: OnceLock<Arc<Queue>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        Queue::new(
            std::env::var("KITAB_PDF_SCHEDULE_CAPACITY")
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(2)
                .clamp(1, 32),
        )
    })
}
pub(crate) fn acquire(ticket: Ticket) -> Admission {
    let mut admission = global().acquire(ticket);
    admission.bypass = !enabled();
    admission
}
pub(crate) struct Admission {
    queue: Arc<Queue>,
    ticket: Ticket,
    id: Option<usize>,
    bypass: bool,
}
pub(crate) struct Permit {
    queue: Option<Arc<Queue>>,
}
impl Future for Admission {
    type Output = Option<Permit>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.bypass {
            return Poll::Ready(this.ticket.live().then_some(Permit { queue: None }));
        }
        let mut s = this.queue.state.lock().unwrap();
        if !this.ticket.live() {
            if let Some(id) = this.id.take() {
                s.entries.retain(|e| e.id != id);
            }
            drop(s);
            this.queue.wake();
            return Poll::Ready(None);
        }
        let id = *this.id.get_or_insert_with(|| {
            s.next += 1;
            let id = s.next;
            s.entries.push(Entry {
                id,
                request: Arc::downgrade(&this.ticket.0),
                waker: cx.waker().clone(),
            });
            id
        });
        if let Some(e) = s.entries.iter_mut().find(|e| e.id == id) {
            e.waker = cx.waker().clone();
        }
        let first = s
            .entries
            .iter()
            .filter_map(|e| {
                e.request
                    .upgrade()
                    .filter(|r| r.live.load(Ordering::Acquire))
                    .map(|r| (r.priority.load(Ordering::Acquire), e.id))
            })
            .min();
        if s.active < this.queue.limit && first.is_some_and(|(_, first)| first == id) {
            s.active += 1;
            s.entries.retain(|e| e.id != id);
            this.id = None;
            drop(s);
            this.queue.wake();
            Poll::Ready(Some(Permit {
                queue: Some(this.queue.clone()),
            }))
        } else {
            Poll::Pending
        }
    }
}
impl Drop for Admission {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.queue
                .state
                .lock()
                .unwrap()
                .entries
                .retain(|e| e.id != id);
            self.queue.wake();
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(q) = &self.queue {
            q.state.lock().unwrap().active -= 1;
            q.wake();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn poll(f: &mut Admission) -> Poll<Option<Permit>> {
        Pin::new(f).poll(&mut Context::from_waker(Waker::noop()))
    }
    #[test]
    fn disabled_cancellation_never_samples_the_clock() {
        let ticket = Ticket::new(0);
        assert!(!ticket.0.trace_cancel.load(Ordering::Acquire));
        assert!(ticket.revoked_at().is_none());
        for _ in 0..2 {
            ticket.cancel_with_clock(|| panic!("disabled cancellation sampled the clock"));
        }
        assert!(!ticket.live());
        assert!(ticket.revoked_at().is_none());
        assert!(!ticket.0.trace_cancel.load(Ordering::Acquire));
    }
    #[test]
    fn traced_cancellation_retains_first_time_before_publishing_false() {
        let ticket = Ticket::new(0);
        ticket.enable_cancel_trace();
        let first = Instant::now();
        ticket.cancel_with_clock(|| {
            assert!(ticket.live(), "the clock must precede live=false");
            first
        });
        assert!(!ticket.live());
        assert_eq!(ticket.revoked_at(), Some(first));
        ticket.cancel_with_clock(|| panic!("a second cancellation replaced the first time"));
        ticket.priority(0);
        ticket.enable_cancel_trace();
        assert!(
            !ticket.live(),
            "tracing and reprioritizing cannot revive a ticket"
        );
        assert_eq!(ticket.revoked_at(), Some(first));
    }
    #[test]
    fn traced_cancellation_is_published_to_acquire_observers() {
        let ticket = Ticket::new(0);
        ticket.enable_cancel_trace();
        let cancelled = ticket.clone();
        // The observer's first Acquire view of live=false must already expose the
        // timestamp. join() alone would let a broken publish order pass.
        let observer = {
            let ticket = ticket.clone();
            std::thread::spawn(move || {
                while ticket.live() {
                    std::thread::yield_now();
                }
                ticket.revoked_at()
            })
        };
        std::thread::spawn(move || cancelled.cancel())
            .join()
            .unwrap();
        assert!(observer.join().unwrap().is_some());
        assert!(!ticket.live());
        assert!(ticket.revoked_at().is_some());
    }
    #[test]
    fn bypass_does_not_count_active_and_honours_cancel() {
        let q = Queue::new(1);
        let ticket = Ticket::new(0);
        let mut admission = q.acquire(ticket.clone());
        admission.bypass = true;
        let Poll::Ready(Some(permit)) = poll(&mut admission) else {
            panic!()
        };
        assert_eq!(q.state.lock().unwrap().active, 0);
        drop(permit);
        ticket.cancel();
        let mut cancelled = q.acquire(ticket);
        cancelled.bypass = true;
        assert!(matches!(poll(&mut cancelled), Poll::Ready(None)));
    }
    #[test]
    fn equal_priority_is_fifo() {
        let q = Queue::new(1);
        let mut initial = q.acquire(Ticket::new(0));
        let Poll::Ready(Some(held)) = poll(&mut initial) else {
            panic!()
        };
        let mut first = q.acquire(Ticket::new(1));
        let mut second = q.acquire(Ticket::new(1));
        assert!(poll(&mut first).is_pending());
        assert!(poll(&mut second).is_pending());
        drop(held);
        assert!(poll(&mut second).is_pending());
        let Poll::Ready(Some(held)) = poll(&mut first) else {
            panic!()
        };
        assert!(poll(&mut second).is_pending());
        drop(held);
        assert!(matches!(poll(&mut second), Poll::Ready(Some(_))));
    }
    #[test]
    fn auxiliary_requests_survive_viewport_changes() {
        let mut pending = Pending::default();
        let thumbnail = pending.insert_with_policy(1, 2, false).unwrap();
        let presentation = pending.insert_with_policy(2, 0, false).unwrap();
        let page = pending.insert(3, 0).unwrap();
        pending.priorities(|_| 2);
        pending.retain_viewport(|_| false);
        assert!(thumbnail.live());
        assert!(presentation.live());
        assert!(!page.live());
        assert_eq!(presentation.0.priority.load(Ordering::Acquire), 0);
        pending.generation(8);
        assert!(!thumbnail.live());
        assert!(!presentation.live());
    }
    #[test]
    fn cancellation_wakes_the_registered_queue() {
        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let q = Queue::new(1);
        let mut first = q.acquire(Ticket::new(0));
        let Poll::Ready(Some(_held)) = poll(&mut first) else {
            panic!()
        };
        let ticket = Ticket::new(2);
        let mut waiting = q.acquire(ticket.clone());
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        assert!(
            Pin::new(&mut waiting)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        ticket.priority(0);
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        ticket.cancel();
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
        assert!(matches!(poll(&mut waiting), Poll::Ready(None)));
    }
    #[test]
    fn capacity_priority_and_drop() {
        let q = Queue::new(1);
        let mut first = q.acquire(Ticket::new(0));
        let Poll::Ready(Some(p)) = poll(&mut first) else {
            panic!()
        };
        let mut low = q.acquire(Ticket::new(2));
        let mut high = q.acquire(Ticket::new(0));
        assert!(poll(&mut low).is_pending());
        assert!(poll(&mut high).is_pending());
        drop(p);
        assert!(poll(&mut low).is_pending());
        let Poll::Ready(Some(p)) = poll(&mut high) else {
            panic!()
        };
        assert!(poll(&mut low).is_pending());
        drop(p);
        assert!(poll(&mut low).is_ready());
    }
    #[test]
    fn cancelled_and_dropped_waiters_do_not_block() {
        let q = Queue::new(1);
        let mut f = q.acquire(Ticket::new(0));
        let Poll::Ready(Some(p)) = poll(&mut f) else {
            panic!()
        };
        let t = Ticket::new(0);
        let mut a = q.acquire(t.clone());
        assert!(poll(&mut a).is_pending());
        t.cancel();
        assert!(matches!(poll(&mut a), Poll::Ready(None)));
        let mut b = q.acquire(Ticket::new(0));
        assert!(poll(&mut b).is_pending());
        drop(b);
        drop(p);
        assert!(q.state.lock().unwrap().entries.is_empty());
        assert_eq!(q.state.lock().unwrap().active, 0);
    }
    #[test]
    fn stale_completion_cannot_remove_replacement_and_cancel_is_final() {
        let mut p = Pending::default();
        let old = p.insert(4, 2).unwrap();
        p.clear();
        let new = p.insert(4, 0).unwrap();
        assert!(!old.live());
        assert!(!p.remove(&4, &old));
        assert!(p.contains(&4));
        assert!(new.live());
        drop(p);
        assert!(!new.live());
    }
    #[test]
    fn demand_promotes_pending_prefetch_and_generation_cancels() {
        let mut p = Pending::default();
        p.generation(1);
        let t = p.insert(9, 2).unwrap();
        assert!(p.insert(9, 0).is_none());
        assert_eq!(t.0.priority.load(Ordering::Acquire), 0);
        p.generation(2);
        assert!(!t.live());
        assert!(!p.contains(&9));
    }
}
