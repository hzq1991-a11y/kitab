//! Default-off render diagnostics. Source labels describe the requesting call site,
//! not visibility: list demand includes overdraw. No file I/O runs on the UI thread.
use crate::engine::Wanted;
use crate::render_schedule::Ticket;
use std::cell::Cell;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static ENABLED: OnceLock<bool> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);
static FRAMES: AtomicU64 = AtomicU64::new(1);
static EPOCH: OnceLock<Instant> = OnceLock::new();
static QUEUED: AtomicUsize = AtomicUsize::new(0);
thread_local! { static REQUEST: Cell<u64> = const { Cell::new(0) }; }

/// Synchronous engine scopes can correlate with the calling UI request. Zero
/// means no UI request; this intentionally does not propagate into spawned work.
pub fn current_request() -> u64 {
    REQUEST.get()
}

fn scoped<T>(id: u64, work: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST.set(self.0);
        }
    }
    let _restore = Restore(REQUEST.replace(id));
    work()
}

pub(crate) struct RenderTrace(Option<Record>);
struct Record {
    id: u64,
    doc: u64,
    req: kitab_core::RenderRequest,
    source: &'static str,
    queued: Instant,
    polled: Option<Instant>,
    started: Option<Instant>,
    done: Option<Instant>,
    depth: usize,
    waiting: bool,
    ran: bool,
    cancellation: Option<Cancellation>,
}
struct Cancellation {
    ticket: Ticket,
    observed: Arc<OnceLock<Instant>>,
}
impl RenderTrace {
    pub(crate) fn enqueue(doc: u64, req: kitab_core::RenderRequest, source: &'static str) -> Self {
        Self::new(
            *ENABLED.get_or_init(|| {
                std::env::var_os("KITAB_PDF_PIPELINE_TRACE").is_some_and(|p| !p.is_empty())
            }),
            doc,
            req,
            source,
        )
    }
    fn new(enabled: bool, doc: u64, req: kitab_core::RenderRequest, source: &'static str) -> Self {
        if enabled {
            EPOCH.get_or_init(Instant::now);
        }
        Self(enabled.then(|| Record {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            doc,
            req,
            source,
            queued: Instant::now(),
            polled: None,
            started: None,
            done: None,
            depth: QUEUED.fetch_add(1, Ordering::Relaxed) + 1,
            waiting: true,
            ran: false,
            cancellation: None,
        }))
    }
    /// Observe existing demand checks without adding calls or changing their result.
    /// Ticket revocation is the producer timestamp; observation may be much later,
    /// or absent when an engine short-circuits on its own generation check.
    pub(crate) fn observe_wanted(&mut self, ticket: &Ticket, wanted: Wanted) -> Wanted {
        let Some(record) = &mut self.0 else {
            return wanted;
        };
        ticket.enable_cancel_trace();
        let observed = Arc::new(OnceLock::new());
        record.cancellation = Some(Cancellation {
            ticket: ticket.clone(),
            observed: Arc::clone(&observed),
        });
        Arc::new(move || {
            let live = wanted();
            if !live {
                observed.get_or_init(Instant::now);
            }
            live
        })
    }
    /// Call at the first instruction of the UI future, before background dispatch.
    /// This is distinct from engine start and performs no I/O on the UI thread.
    pub(crate) fn first_poll(&mut self) {
        if let Some(r) = &mut self.0 {
            r.polled.get_or_insert_with(Instant::now);
        }
    }
    pub(crate) fn cancelled_before_run(&mut self) {
        if let Some(r) = &mut self.0 {
            if r.waiting {
                QUEUED.fetch_sub(1, Ordering::Relaxed);
                r.waiting = false;
            }
            let now = Instant::now();
            r.started = Some(now);
            r.done = Some(now);
        }
    }
    pub(crate) fn run<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let Some(r) = &mut self.0 else {
            return work();
        };
        if r.waiting {
            QUEUED.fetch_sub(1, Ordering::Relaxed);
            r.waiting = false;
        }
        let _ = sink(); // Worker-only initialization; never open files on the UI thread.
        r.ran = true;
        r.started = Some(Instant::now());
        let result = scoped(r.id, work);
        r.done = Some(Instant::now());
        result
    }
    /// UI receipt is not paint or presentation latency. Formatting occurs only
    /// when enabled; the caller hands the returned record to a background task.
    pub(crate) fn received(
        &self,
        result: &Result<Option<kitab_core::Rendered>, String>,
    ) -> Option<String> {
        let r = self.0.as_ref()?;
        let received = Instant::now();
        let outcome = match result {
            Ok(Some(_)) => "ready",
            Ok(None) => "cancelled",
            Err(_) => "error",
        };
        let started = r.started?;
        // Unmarked call sites retain their queue interval in dispatch_ns.
        let polled = r.polled.unwrap_or(r.queued);
        let stamp = |at: Option<Instant>| {
            at.and_then(|at| at.checked_duration_since(*EPOCH.get()?))
                .map_or_else(|| "none".to_owned(), |at| at.as_nanos().to_string())
        };
        let revoked = stamp(r.cancellation.as_ref().and_then(|c| c.ticket.revoked_at()));
        let observed = stamp(
            r.cancellation
                .as_ref()
                .and_then(|c| c.observed.get().copied()),
        );
        Some(format!(
            "pipeline ui id={} doc={} page={} generation={} source={} scale={} tile={:?} qdepth={} queued_ns={} start_ns={} done_ns={} received_ns={} queue_ns={} engine_ns={} ui_ns={} outcome={} poll_marked={} first_poll_ns={} poll_ns={} dispatch_ns={} engine_started={} revoked_ns={} observed_ns={}\n",
            r.id,
            r.doc,
            r.req.page,
            r.req.generation,
            r.source,
            r.req.scale,
            r.req.tile,
            r.depth,
            r.queued.duration_since(*EPOCH.get()?).as_nanos(),
            started.duration_since(*EPOCH.get()?).as_nanos(),
            r.done?.duration_since(*EPOCH.get()?).as_nanos(),
            received.duration_since(*EPOCH.get()?).as_nanos(),
            started.duration_since(r.queued).as_nanos(),
            r.done?.duration_since(started).as_nanos(),
            received.duration_since(r.done?).as_nanos(),
            outcome,
            r.polled.is_some(),
            polled.duration_since(*EPOCH.get()?).as_nanos(),
            polled.duration_since(r.queued).as_nanos(),
            started.duration_since(polled).as_nanos(),
            r.ran,
            revoked,
            observed,
        ))
    }
}

pub(crate) fn frame_enabled() -> bool {
    *ENABLED.get_or_init(|| {
        std::env::var_os("KITAB_PDF_PIPELINE_TRACE").is_some_and(|p| !p.is_empty())
    })
}

/// One actual reader view render (not each GPU compositor presentation). The
/// separate present hook tells how long the resulting frame took to submit.
pub(crate) fn frame(
    page: Option<u32>,
    scale: f32,
    gesture: bool,
    glide: bool,
    pending: usize,
    ready: usize,
    wanted: usize,
) {
    if !frame_enabled() {
        return;
    }
    let epoch = *EPOCH.get_or_init(Instant::now);
    let _ = sink();
    write_line(format!(
        "pipeline frame id={} elapsed_ns={} page={} scale={:.7} gesture={} glide={} pending={} ready={} wanted={}\n",
        FRAMES.fetch_add(1, Ordering::Relaxed),
        epoch.elapsed().as_nanos(),
        page.map_or_else(|| "none".to_owned(), |p| p.to_string()),
        scale,
        u8::from(gesture),
        u8::from(glide),
        pending,
        ready,
        wanted,
    ));
}
/// Opt-in tile demand accounting at the UI cache lookup. Each visible grid cell
/// is one lookup: a resident same-generation key is a hit; otherwise it is a
/// miss, even if an identical miss is already pending. Disabled rendering only
/// checks the cached flag and never writes or walks the cache for this counter.
pub(crate) fn tile_lookup(
    page: u32,
    scale_key: u32,
    generation: u64,
    hits: usize,
    misses: usize,
) {
    if !frame_enabled() {
        return;
    }
    let _ = sink();
    write_line(format!(
        "pipeline tile_lookup page={page} scale_key={scale_key} generation={generation} hits={hits} misses={misses}\n"
    ));
}
impl Drop for RenderTrace {
    fn drop(&mut self) {
        if self.0.as_ref().is_some_and(|r| r.waiting) {
            QUEUED.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
static SINK: OnceLock<Option<SyncSender<String>>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Bracket the wall-clock sample with trace-monotonic times so external input
/// injectors can align their timestamps, retaining the sampling uncertainty.
/// Called only by the diagnostic writer; disabled rendering never samples it.
fn clock_anchor() -> Option<String> {
    let epoch = *EPOCH.get()?;
    let before = Instant::now();
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let after = Instant::now();
    Some(format!(
        "pipeline clock mono_before_ns={} unix_ns={} mono_after_ns={}\n",
        before.duration_since(epoch).as_nanos(),
        unix.as_nanos(),
        after.duration_since(epoch).as_nanos(),
    ))
}

fn sink() -> Option<&'static SyncSender<String>> {
    SINK.get_or_init(|| {
        let path = std::env::var_os("KITAB_PDF_PIPELINE_TRACE")?;
        let (tx, rx) = sync_channel::<String>(1024);
        std::thread::Builder::new()
            .name("render-trace".into())
            .spawn(move || {
                let mut file = match OpenOptions::new().create(true).append(true).open(path) {
                    Ok(file) => file,
                    Err(error) => {
                        eprintln!("render trace: {error}");
                        return;
                    }
                };
                let mut last_clock = None;
                for line in rx {
                    if last_clock.is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(1)) {
                        if let Some(clock) = clock_anchor()
                            && let Err(error) = file.write_all(clock.as_bytes())
                        {
                            eprintln!("render trace: {error}");
                            break;
                        }
                        last_clock = Some(Instant::now());
                    }
                    let lost = DROPPED.swap(0, Ordering::Relaxed);
                    if lost != 0 {
                        let _ = writeln!(file, "pipeline ui dropped={lost}");
                    }
                    if let Err(error) = file.write_all(line.as_bytes()) {
                        eprintln!("render trace: {error}");
                        break;
                    }
                }
            })
            .ok()?;
        Some(tx)
    })
    .as_ref()
}
/// Called on a background worker for cancellation before any engine run.
pub(crate) fn write_terminal_line(line: String) {
    let _ = sink();
    write_line(line);
}
pub(crate) fn write_line(line: String) {
    if SINK
        .get()
        .and_then(Option::as_ref)
        .is_none_or(|tx| tx.try_send(line).is_err())
    {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    static TEST_QUEUE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    #[test]
    fn dropped_queued_request_releases_counter() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let before = QUEUED.load(Ordering::Relaxed);
        let trace = RenderTrace::new(true, 9, req(), "prefetch");
        assert_eq!(QUEUED.load(Ordering::Relaxed), before + 1);
        drop(trace);
        assert_eq!(QUEUED.load(Ordering::Relaxed), before);
    }
    fn req() -> kitab_core::RenderRequest {
        kitab_core::RenderRequest {
            page: 2,
            scale: 1.5,
            rotation: 0,
            tile: None,
            generation: 7,
        }
    }
    #[test]
    fn disabled_calls_work_without_trace_or_scope() {
        let mut trace = RenderTrace::new(false, 9, req(), "demand");
        assert!(trace.0.is_none());
        assert_eq!(
            trace.run(|| {
                assert_eq!(current_request(), 0);
                42
            }),
            42
        );
        assert!(trace.received(&Ok(None)).is_none());
    }
    #[test]
    fn enabled_records_queue_engine_and_receipt_separately() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let mut trace = RenderTrace::new(true, 9, req(), "prefetch");
        let id = trace.0.as_ref().unwrap().id;
        trace.run(|| assert_eq!(current_request(), id));
        assert_eq!(current_request(), 0);
        let line = trace.received(&Ok(None)).unwrap();
        assert!(line.contains("source=prefetch"));
        assert!(line.contains("page=2 generation=7"));
        assert!(line.contains("outcome=cancelled"));
        for name in ["queue_ns=", "engine_ns=", "ui_ns="] {
            let value = line
                .split(name)
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap();
            assert!(value.parse::<u128>().is_ok());
        }
        assert!(!trace.0.as_ref().unwrap().waiting);
    }
    #[test]
    fn first_poll_is_idempotent_and_splits_queue_time() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let mut trace = RenderTrace::new(true, 9, req(), "tile_demand");
        trace.first_poll();
        let polled = trace.0.as_ref().unwrap().polled.unwrap();
        trace.first_poll();
        assert_eq!(trace.0.as_ref().unwrap().polled, Some(polled));
        trace.run(|| ());
        let line = trace.received(&Ok(None)).unwrap();
        let field = |name: &str| -> u128 {
            line.split_whitespace()
                .find_map(|s| s.strip_prefix(name))
                .unwrap()
                .parse()
                .unwrap()
        };
        assert!(line.contains("poll_marked=true"));
        assert_eq!(
            field("queue_ns="),
            field("poll_ns=") + field("dispatch_ns=")
        );
        assert_eq!(
            field("first_poll_ns="),
            field("queued_ns=") + field("poll_ns=")
        );
        let mut disabled = RenderTrace::new(false, 9, req(), "tile_demand");
        disabled.first_poll();
        assert!(disabled.0.is_none());
    }
    #[test]
    fn cancellation_before_engine_has_zero_engine_time() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let mut trace = RenderTrace::new(true, 9, req(), "prefetch");
        trace.first_poll();
        trace.cancelled_before_run();
        let line = trace.received(&Ok(None)).unwrap();
        assert!(line.contains("engine_started=false"));
        assert!(line.contains("engine_ns=0 "));
        assert!(line.contains("outcome=cancelled"));
        assert!(!trace.0.as_ref().unwrap().waiting);
    }
    #[test]
    fn clock_anchor_preserves_wall_and_monotonic_sample_bounds() {
        let _lock = TEST_QUEUE.lock().unwrap();
        EPOCH.get_or_init(Instant::now);
        let wall_before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mono_before = EPOCH.get().unwrap().elapsed().as_nanos();
        let line = clock_anchor().unwrap();
        let mono_after = EPOCH.get().unwrap().elapsed().as_nanos();
        let wall_after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        assert!(line.starts_with("pipeline clock "));
        let field = |name: &str| -> u128 {
            line.split_whitespace()
                .find_map(|s| s.strip_prefix(name))
                .unwrap()
                .parse()
                .unwrap()
        };
        assert!(wall_before <= field("unix_ns=") && field("unix_ns=") <= wall_after);
        assert!(mono_before <= field("mono_before_ns="));
        assert!(field("mono_before_ns=") <= field("mono_after_ns="));
        assert!(field("mono_after_ns=") <= mono_after);
    }
    fn ns(line: &str, name: &str) -> Option<u128> {
        line.split_whitespace()
            .find_map(|s| s.strip_prefix(name))
            .and_then(|s| s.parse().ok())
    }
    #[test]
    fn disabled_observation_returns_same_callback_without_sampling_or_metadata() {
        let mut trace = RenderTrace::new(false, 9, req(), "demand");
        let ticket = Ticket::new(0);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let original: Wanted = Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            true
        });
        let wrapped = trace.observe_wanted(&ticket, Arc::clone(&original));
        assert!(Arc::ptr_eq(&original, &wrapped));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(wrapped());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        ticket.cancel();
        assert!(ticket.revoked_at().is_none());
        assert!(trace.0.is_none());
    }
    #[test]
    fn revocation_precedes_observation_and_first_observation_is_retained() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let mut trace = RenderTrace::new(true, 9, req(), "demand");
        let ticket = Ticket::new(0);
        let live = ticket.clone();
        let wanted = trace.observe_wanted(&ticket, Arc::new(move || live.live()));
        assert!(wanted());
        ticket.cancel();
        assert!(!wanted());
        let first = *trace
            .0
            .as_ref()
            .unwrap()
            .cancellation
            .as_ref()
            .unwrap()
            .observed
            .get()
            .unwrap();
        assert!(!wanted());
        trace.run(|| ());
        let line = trace.received(&Ok(None)).unwrap();
        assert!(ns(&line, "revoked_ns=").unwrap() <= ns(&line, "observed_ns=").unwrap());
        assert_eq!(
            trace
                .0
                .as_ref()
                .unwrap()
                .cancellation
                .as_ref()
                .unwrap()
                .observed
                .get(),
            Some(&first)
        );
    }
    #[test]
    fn observation_does_not_latch_or_repeat_the_original_predicate() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let mut trace = RenderTrace::new(true, 9, req(), "demand");
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let wanted = trace.observe_wanted(
            &Ticket::new(0),
            Arc::new(move || counter.fetch_add(1, Ordering::Relaxed) != 0),
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(!wanted());
        assert!(wanted());
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
    #[test]
    fn revocation_after_engine_done_has_no_execution_overlap() {
        let _lock = TEST_QUEUE.lock().unwrap();
        let mut trace = RenderTrace::new(true, 9, req(), "demand");
        let ticket = Ticket::new(0);
        let wanted = trace.observe_wanted(&ticket, Arc::new(|| true));
        trace.run(|| assert!(wanted()));
        ticket.cancel();
        let result = Ok(Some(kitab_core::Rendered::Bytes(kitab_core::Bitmap {
            width: 1,
            height: 1,
            bgra: vec![0; 4],
        })));
        let line = trace.received(&result).unwrap();
        assert!(line.contains("outcome=ready"));
        assert!(ns(&line, "done_ns=").unwrap() <= ns(&line, "revoked_ns=").unwrap());
        assert!(line.contains("observed_ns=none"));
    }
    #[test]
    fn nested_scope_and_unwind_restore_caller() {
        scoped(11, || {
            scoped(22, || assert_eq!(current_request(), 22));
            assert_eq!(current_request(), 11);
            let _ = std::panic::catch_unwind(|| scoped(33, || panic!("probe")));
            assert_eq!(current_request(), 11);
            std::thread::spawn(|| assert_eq!(current_request(), 0))
                .join()
                .unwrap();
        });
        assert_eq!(current_request(), 0);
    }
}
