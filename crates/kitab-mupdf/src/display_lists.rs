// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared, count-bounded LRU and single-flight reservations. Waiting happens
//! on callers, never on a MuPDF worker. Clearing also revokes builders' right
//! to publish; an in-use Arc may outlive eviction.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::{DocId, lock};

pub(crate) const CAPACITY: usize = 8;

/// Independent JSONL trace: GUI launches need not retain stderr. A disabled
/// trace does no I/O. The dedicated path avoids mixing JSON schemas in UI logs.
pub(crate) fn trace(event: &str, key: Option<Key>) {
    use std::io::Write;
    static OUTPUT: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let output = OUTPUT.get_or_init(|| {
        let path = std::env::var_os("KITAB_PDF_MUPDF_DISPLAY_LIST_TRACE")?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(Mutex::new)
    });
    if let Some(output) = output {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let mut output = lock(output);
        match key {
            Some(k) => {
                let _ = writeln!(
                    output,
                    "{{\"us\":{time},\"event\":\"{event}\",\"doc\":{},\"revision\":{},\"page\":{}}}",
                    k.doc.0, k.revision, k.page
                );
            }
            None => {
                let _ = writeln!(output, "{{\"us\":{time},\"event\":\"{event}\"}}");
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub doc: DocId,
    pub revision: u64,
    pub page: u32,
}

enum Entry<T> {
    Building(u64),
    Ready { value: Arc<T>, used: u64 },
}

struct State<T> {
    entries: HashMap<Key, Entry<T>>,
    clock: u64,
}

pub(crate) struct Cache<T> {
    state: Mutex<State<T>>,
    wake: Condvar,
    capacity: usize,
}

pub(crate) enum Acquired<T> {
    Ready(Arc<T>),
    Build(Ticket<T>),
    Cancelled,
}

pub(crate) struct Ticket<T> {
    cache: Arc<Cache<T>>,
    key: Key,
    serial: u64,
}

impl<T> Cache<T> {
    pub fn new(capacity: usize) -> Arc<Self> {
        assert!(capacity > 0);
        Arc::new(Self {
            state: Mutex::new(State {
                entries: HashMap::new(),
                clock: 0,
            }),
            wake: Condvar::new(),
            capacity,
        })
    }

    pub fn acquire(self: &Arc<Self>, key: Key, stale: impl Fn() -> bool) -> Acquired<T> {
        let mut state = lock(&self.state);
        loop {
            if stale() {
                return Acquired::Cancelled;
            }
            state.clock += 1;
            let now = state.clock;
            match state.entries.get_mut(&key) {
                Some(Entry::Ready { value, used }) => {
                    *used = now;
                    return Acquired::Ready(value.clone());
                }
                Some(Entry::Building(_)) => {}
                None => {
                    if state.entries.len() >= self.capacity {
                        let oldest = state
                            .entries
                            .iter()
                            .filter_map(|(k, e)| match e {
                                Entry::Ready { used, .. } => Some((*k, *used)),
                                Entry::Building(_) => None,
                            })
                            .min_by_key(|(_, used)| *used)
                            .map(|(k, _)| k);
                        if let Some(oldest) = oldest {
                            state.entries.remove(&oldest);
                        }
                    }
                    if state.entries.len() < self.capacity {
                        state.entries.insert(key, Entry::Building(now));
                        return Acquired::Build(Ticket {
                            cache: self.clone(),
                            key,
                            serial: now,
                        });
                    }
                }
            }
            // Cancellation of an individual waiter doesn't cancel the builder.
            state = self
                .wake
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn clear_doc(&self, doc: DocId) {
        lock(&self.state).entries.retain(|key, _| key.doc != doc);
        self.wake.notify_all();
    }

    pub fn clear(&self) {
        lock(&self.state).entries.clear();
        self.wake.notify_all();
    }
}

impl<T> Ticket<T> {
    /// Only complete, still-wanted recordings reach this method. A pressure
    /// clear may have revoked the reservation: return the list to this render
    /// without putting it back into the cache.
    pub fn publish(self, value: T, stale: impl Fn() -> bool) -> Option<Arc<T>> {
        let mut state = lock(&self.cache.state);
        if stale() {
            return None;
        }
        let value = Arc::new(value);
        if matches!(state.entries.get(&self.key), Some(Entry::Building(s)) if *s == self.serial) {
            state.clock += 1;
            let used = state.clock;
            state.entries.insert(
                self.key,
                Entry::Ready {
                    value: value.clone(),
                    used,
                },
            );
        }
        drop(state);
        self.cache.wake.notify_all();
        Some(value)
    }
}

impl<T> Drop for Ticket<T> {
    fn drop(&mut self) {
        let mut state = lock(&self.cache.state);
        if matches!(state.entries.get(&self.key), Some(Entry::Building(s)) if *s == self.serial) {
            state.entries.remove(&self.key);
        }
        self.cache.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(page: u32) -> Key {
        Key {
            doc: DocId(1),
            revision: 0,
            page,
        }
    }
    fn ticket(cache: &Arc<Cache<u32>>, key: Key) -> Ticket<u32> {
        match cache.acquire(key, || false) {
            Acquired::Build(t) => t,
            _ => panic!("expected reservation"),
        }
    }

    #[test]
    fn lru_is_bounded_and_hits_refresh_recency() {
        let cache = Cache::new(2);
        ticket(&cache, key(0)).publish(0, || false);
        ticket(&cache, key(1)).publish(1, || false);
        assert!(matches!(
            cache.acquire(key(0), || false),
            Acquired::Ready(_)
        ));
        ticket(&cache, key(2)).publish(2, || false);
        assert_eq!(lock(&cache.state).entries.len(), 2);
        assert!(!lock(&cache.state).entries.contains_key(&key(1)));
    }

    #[test]
    fn cancelled_or_failed_build_never_publishes_and_can_retry() {
        let cache = Cache::new(2);
        assert!(ticket(&cache, key(0)).publish(9, || true).is_none());
        drop(ticket(&cache, key(0))); // record error / panic path
        assert!(ticket(&cache, key(0)).publish(7, || false).is_some());
    }

    #[test]
    fn clear_revokes_inflight_publish_without_revoking_users() {
        let cache = Cache::new(2);
        let old = ticket(&cache, key(0));
        cache.clear_doc(DocId(1));
        let fresh = ticket(&cache, key(0));
        let retained = old.publish(1, || false).unwrap();
        assert_eq!(*retained, 1);
        assert!(matches!(
            lock(&cache.state).entries.get(&key(0)),
            Some(Entry::Building(_))
        ));
        fresh.publish(2, || false);
        cache.clear();
        assert!(lock(&cache.state).entries.is_empty());
        assert_eq!(*retained, 1);
    }

    #[test]
    fn single_flight_waiters_share_one_completed_value() {
        let cache = Cache::new(2);
        let build = ticket(&cache, key(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = cache.clone();
        let join = std::thread::spawn(move || {
            tx.send(()).unwrap();
            match waiter.acquire(key(0), || false) {
                Acquired::Ready(value) => value,
                _ => panic!("second builder"),
            }
        });
        rx.recv().unwrap();
        let value = build.publish(42, || false).unwrap();
        assert!(Arc::ptr_eq(&value, &join.join().unwrap()));
    }

    #[test]
    fn building_reservations_are_bounded_across_documents() {
        let cache = Cache::new(2);
        let _first = ticket(&cache, key(0));
        let other = Key {
            doc: DocId(2),
            ..key(0)
        };
        let _second = ticket(&cache, other);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let third = Key {
            doc: DocId(3),
            ..key(0)
        };
        let result = cache.acquire(third, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 1
        });
        assert!(matches!(result, Acquired::Cancelled));
        assert_eq!(lock(&cache.state).entries.len(), 2);
    }

    #[test]
    fn cancelled_waiter_leaves_builder_intact_and_revision_is_a_new_key() {
        let cache = Cache::new(2);
        let build = ticket(&cache, key(0));
        assert!(matches!(
            cache.acquire(key(0), || true),
            Acquired::Cancelled
        ));
        build.publish(1, || false);
        let new = Key {
            revision: 1,
            ..key(0)
        };
        assert!(ticket(&cache, new).publish(2, || false).is_some());
    }
}
