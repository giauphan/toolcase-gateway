//! Bounded background job queue and fixed worker pool for Muse image/video generation.

use std::collections::VecDeque;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

type QueuedTask = Box<dyn FnOnce() + Send + 'static>;
type WorkerPreflightFn = Arc<dyn Fn(usize) -> io::Result<()> + Send + Sync>;

pub const DEFAULT_MUSE_QUEUE_WORKERS: usize = 32;
pub const MAX_MUSE_QUEUE_WORKERS: usize = 512;
pub const DEFAULT_MUSE_MAX_QUEUE_DEPTH: usize = 2000;
const WORKER_RECOVERY_BACKOFF: Duration = Duration::from_millis(500);

struct PendingQueue {
    tasks: VecDeque<QueuedTask>,
    max_depth: usize,
}

struct QueueInner {
    pending: Mutex<PendingQueue>,
    available: Condvar,
    active_workers: AtomicUsize,
    worker_count: AtomicUsize,
    target_workers: AtomicUsize,
    recoverable: AtomicBool,
    recovery_pending: AtomicBool,
    last_recovery_failure: Mutex<Option<Instant>>,
    worker_stops: Mutex<Vec<Arc<AtomicBool>>>,
    next_worker_id: AtomicUsize,
    scale_lock: Mutex<()>,
    closed: AtomicBool,
    worker_preflight: Option<WorkerPreflightFn>,
}

struct QueueShutdown {
    inner: Arc<QueueInner>,
}

impl Drop for QueueShutdown {
    fn drop(&mut self) {
        let _guard = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner.closed.store(true, Ordering::Release);
        self.inner.available.notify_all();
    }
}

struct ActiveWorkerGuard<'a>(&'a AtomicUsize);

impl<'a> ActiveWorkerGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Bounded FIFO job queue backed by a fixed pool of OS worker threads.
/// Automatically signals idle workers to exit once the last queue handle drops.
#[derive(Clone)]
pub struct MuseJobQueue {
    lifecycle: Arc<QueueShutdown>,
}

impl MuseJobQueue {
    /// Creates a bounded job queue and spawns up to `worker_count` OS worker threads.
    /// Fails closed if zero workers can be started.
    pub fn new(worker_count: usize, max_depth: usize) -> io::Result<Self> {
        Self::new_with_spawner(worker_count, max_depth, None, spawn_queue_worker)
    }

    /// Creates a bounded job queue with a persistent shared worker preflight hook for testing.
    #[doc(hidden)]
    pub fn new_with_shared_preflight<F>(
        worker_count: usize,
        max_depth: usize,
        preflight: F,
    ) -> io::Result<Self>
    where
        F: Fn(usize) -> io::Result<()> + Send + Sync + 'static,
    {
        Self::new_with_spawner(
            worker_count,
            max_depth,
            Some(Arc::new(preflight)),
            spawn_worker_using_inner,
        )
    }

    /// Creates an open recoverable queue whose workers are started lazily on `enqueue` if
    /// initial startup fails under transient OS thread pressure.
    pub fn new_recoverable(worker_count: usize, max_depth: usize) -> Self {
        Self::new_recoverable_with_preflight(worker_count, max_depth, |_| Ok(()))
    }

    /// Creates an open recoverable queue whose workers can be started lazily if initial startup fails.
    #[doc(hidden)]
    pub fn new_recoverable_with_preflight<F>(
        worker_count: usize,
        max_depth: usize,
        mut preflight: F,
    ) -> Self
    where
        F: FnMut(usize) -> io::Result<()>,
    {
        let target_workers = worker_count.clamp(1, MAX_MUSE_QUEUE_WORKERS);
        let cap = max_depth.max(1);
        let inner = Arc::new(QueueInner {
            pending: Mutex::new(PendingQueue {
                tasks: VecDeque::with_capacity(cap.min(256)),
                max_depth: cap,
            }),
            available: Condvar::new(),
            active_workers: AtomicUsize::new(0),
            worker_count: AtomicUsize::new(0),
            target_workers: AtomicUsize::new(target_workers),
            recoverable: AtomicBool::new(true),
            recovery_pending: AtomicBool::new(false),
            last_recovery_failure: Mutex::new(None),
            worker_stops: Mutex::new(Vec::with_capacity(target_workers)),
            next_worker_id: AtomicUsize::new(0),
            scale_lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            worker_preflight: None,
        });
        Self::start_workers_for_inner(&inner, target_workers, |inner_ref, idx, stop| {
            preflight(idx)?;
            spawn_queue_worker(inner_ref, idx, stop)
        });
        Self {
            lifecycle: Arc::new(QueueShutdown { inner }),
        }
    }

    #[doc(hidden)]
    pub fn new_with_preflight<F>(
        worker_count: usize,
        max_depth: usize,
        mut preflight: F,
    ) -> io::Result<Self>
    where
        F: FnMut(usize) -> io::Result<()>,
    {
        Self::new_with_spawner(worker_count, max_depth, None, |inner, idx, stop| {
            preflight(idx)?;
            spawn_queue_worker(inner, idx, stop)
        })
    }

    fn start_workers_for_inner<F>(
        inner: &Arc<QueueInner>,
        target_workers: usize,
        mut spawner: F,
    ) -> Option<io::Error>
    where
        F: FnMut(Arc<QueueInner>, usize, Arc<AtomicBool>) -> io::Result<()>,
    {
        let mut last_err: Option<io::Error> = None;
        let mut stops = inner
            .worker_stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while stops.len() < target_workers
            && inner.worker_count.load(Ordering::Acquire) < target_workers
        {
            let worker_id = inner.next_worker_id.fetch_add(1, Ordering::Relaxed);
            let stop = Arc::new(AtomicBool::new(false));
            match spawner(Arc::clone(inner), worker_id, Arc::clone(&stop)) {
                Ok(()) => {
                    stops.push(stop);
                    inner.worker_count.fetch_add(1, Ordering::AcqRel);
                }
                Err(err) => {
                    crate::runtime::logger::log_message(
                        "ERROR",
                        "museai_queue",
                        &format!("Failed to spawn Muse queue worker {worker_id}: {err}"),
                    );
                    last_err = Some(err);
                    break;
                }
            }
        }
        last_err
    }

    fn new_with_spawner<F>(
        worker_count: usize,
        max_depth: usize,
        worker_preflight: Option<WorkerPreflightFn>,
        spawner: F,
    ) -> io::Result<Self>
    where
        F: FnMut(Arc<QueueInner>, usize, Arc<AtomicBool>) -> io::Result<()>,
    {
        let target_workers = worker_count.clamp(1, MAX_MUSE_QUEUE_WORKERS);
        let cap = max_depth.max(1);
        let inner = Arc::new(QueueInner {
            pending: Mutex::new(PendingQueue {
                tasks: VecDeque::with_capacity(cap.min(256)),
                max_depth: cap,
            }),
            available: Condvar::new(),
            active_workers: AtomicUsize::new(0),
            worker_count: AtomicUsize::new(0),
            target_workers: AtomicUsize::new(target_workers),
            recoverable: AtomicBool::new(false),
            recovery_pending: AtomicBool::new(false),
            last_recovery_failure: Mutex::new(None),
            worker_stops: Mutex::new(Vec::with_capacity(target_workers)),
            next_worker_id: AtomicUsize::new(0),
            scale_lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            worker_preflight,
        });

        let last_err = Self::start_workers_for_inner(&inner, target_workers, spawner);
        if inner.worker_count.load(Ordering::Acquire) == 0 {
            inner.closed.store(true, Ordering::Release);
            inner.available.notify_all();
            return Err(last_err
                .unwrap_or_else(|| io::Error::other("Failed to spawn any Muse job queue worker")));
        }

        Ok(Self {
            lifecycle: Arc::new(QueueShutdown { inner }),
        })
    }

    fn reconcile_workers_locked(inner: &Arc<QueueInner>) -> Option<io::Error> {
        if inner.closed.load(Ordering::Acquire) {
            return None;
        }
        let target_workers = inner.target_workers.load(Ordering::Acquire);
        let should_shrink = {
            let mut stops = inner
                .worker_stops
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if stops.len() > target_workers {
                while stops.len() > target_workers {
                    if let Some(stop) = stops.pop() {
                        stop.store(true, Ordering::Release);
                    }
                }
                true
            } else {
                false
            }
        };
        if should_shrink {
            let _pending_guard = inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.available.notify_all();
            return None;
        }
        Self::start_workers_for_inner(inner, target_workers, spawn_worker_using_inner)
    }

    fn record_reconcile_outcome(
        inner: &Arc<QueueInner>,
        target_workers: usize,
        spawn_err: Option<io::Error>,
    ) {
        if spawn_err.is_some() {
            inner.recovery_pending.store(true, Ordering::Release);
            *inner
                .last_recovery_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        } else if inner.worker_count.load(Ordering::Acquire) >= target_workers {
            inner.recovery_pending.store(false, Ordering::Release);
            *inner
                .last_recovery_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    fn try_recover_workers_locked(inner: &Arc<QueueInner>) {
        let current = inner.worker_count.load(Ordering::Acquire);
        let target = inner.target_workers.load(Ordering::Acquire);
        if current < target && !inner.closed.load(Ordering::Acquire) {
            let backed_off = inner
                .last_recovery_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some_and(|at| at.elapsed() < WORKER_RECOVERY_BACKOFF);
            if !backed_off {
                let spawn_err = Self::reconcile_workers_locked(inner);
                Self::record_reconcile_outcome(inner, target, spawn_err);
            }
        }
    }

    pub fn update_limits(&self, worker_count: usize, max_depth: usize) {
        let inner = &self.lifecycle.inner;
        let next_cap = max_depth.max(1);
        let target_workers = worker_count.clamp(1, MAX_MUSE_QUEUE_WORKERS);
        let _scale_guard = inner
            .scale_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut pending = inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.max_depth = next_cap;
        }
        inner
            .target_workers
            .store(target_workers, Ordering::Release);
        let spawn_err = Self::reconcile_workers_locked(inner);
        Self::record_reconcile_outcome(inner, target_workers, spawn_err);
    }

    pub fn queued_len(&self) -> usize {
        self.lifecycle
            .inner
            .pending
            .lock()
            .map(|q| q.tasks.len())
            .unwrap_or(0)
    }

    pub fn active_workers(&self) -> usize {
        self.lifecycle.inner.active_workers.load(Ordering::Relaxed)
    }

    pub fn max_depth(&self) -> usize {
        self.lifecycle
            .inner
            .pending
            .lock()
            .map(|q| q.max_depth)
            .unwrap_or(DEFAULT_MUSE_MAX_QUEUE_DEPTH)
    }

    pub fn worker_count(&self) -> usize {
        self.lifecycle.inner.worker_count.load(Ordering::Acquire)
    }

    /// Enqueues a job for execution on the bounded worker pool.
    /// Returns `io::ErrorKind::WouldBlock` if the queue has reached `max_depth`.
    pub fn enqueue<F>(&self, job: F) -> io::Result<()>
    where
        F: FnOnce() + Send + 'static,
    {
        let inner = &self.lifecycle.inner;
        if inner.closed.load(Ordering::Acquire) {
            return Err(io::Error::other("Muse job queue is closed; refusing task"));
        }
        let observed_workers = inner.worker_count.load(Ordering::Acquire);
        let observed_target = inner.target_workers.load(Ordering::Acquire);
        if observed_workers < observed_target
            && (inner.recoverable.load(Ordering::Acquire)
                || inner.recovery_pending.load(Ordering::Acquire))
        {
            let _scale_guard = inner
                .scale_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::try_recover_workers_locked(inner);
        }
        if inner.worker_count.load(Ordering::Acquire) == 0 {
            return Err(io::Error::other(
                "Muse job queue has no active workers; refusing task",
            ));
        }
        let mut guard = inner
            .pending
            .lock()
            .map_err(|_| io::Error::other("Muse job queue lock poisoned"))?;
        if guard.tasks.len() >= guard.max_depth {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "Muse job queue is full ({} pending jobs); retry shortly",
                    guard.max_depth
                ),
            ));
        }
        guard.tasks.push_back(Box::new(job));
        inner.available.notify_one();
        Ok(())
    }

    /// Waits up to `timeout` for all queued and active jobs to finish executing.
    pub fn wait_until_idle(&self, timeout: Duration) -> bool {
        let inner = &self.lifecycle.inner;
        let started = Instant::now();
        loop {
            let idle = inner
                .pending
                .lock()
                .map(|q| q.tasks.is_empty() && inner.active_workers.load(Ordering::Acquire) == 0)
                .unwrap_or_else(|p| {
                    let q = p.into_inner();
                    q.tasks.is_empty() && inner.active_workers.load(Ordering::Acquire) == 0
                });
            if idle {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct WorkerExitGuard {
    inner: Arc<QueueInner>,
    stop: Arc<AtomicBool>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let _scale_guard = self
            .inner
            .scale_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut stops = self
                .inner
                .worker_stops
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stops.retain(|s| !Arc::ptr_eq(s, &self.stop));
        }
        let remaining = self.inner.worker_count.fetch_sub(1, Ordering::AcqRel) - 1;
        if !self.inner.closed.load(Ordering::Acquire)
            && remaining < self.inner.target_workers.load(Ordering::Acquire)
        {
            MuseJobQueue::try_recover_workers_locked(&self.inner);
        }
    }
}

fn spawn_worker_using_inner(
    inner: Arc<QueueInner>,
    idx: usize,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    if let Some(preflight) = &inner.worker_preflight {
        preflight(idx)?;
    }
    spawn_queue_worker(inner, idx, stop)
}

fn spawn_queue_worker(inner: Arc<QueueInner>, idx: usize, stop: Arc<AtomicBool>) -> io::Result<()> {
    let builder = thread::Builder::new().name(format!("muse-worker-{idx}"));
    builder
        .spawn(move || {
            let _exit_guard = WorkerExitGuard {
                inner: Arc::clone(&inner),
                stop: Arc::clone(&stop),
            };
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let popped = {
                    let mut guard = match inner.pending.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    while guard.tasks.is_empty()
                        && !inner.closed.load(Ordering::Acquire)
                        && !stop.load(Ordering::Acquire)
                    {
                        guard = match inner.available.wait(guard) {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                    }
                    if stop.load(Ordering::Acquire) {
                        None
                    } else {
                        guard
                            .tasks
                            .pop_front()
                            .map(|job| (job, ActiveWorkerGuard::enter(&inner.active_workers)))
                    }
                };

                match popped {
                    Some((job, _guard)) => {
                        if catch_unwind(AssertUnwindSafe(job)).is_err() {
                            crate::runtime::logger::log_message(
                                "ERROR",
                                "museai_queue",
                                &format!("Muse queue worker {idx} caught task panic; continuing"),
                            );
                        }
                    }
                    None if inner.closed.load(Ordering::Acquire)
                        || stop.load(Ordering::Acquire) =>
                    {
                        break
                    }
                    None => {}
                }
            }
        })
        .map(|_| ())
}

/// Process-wide shared bounded queue used by legacy direct calls (`submit_video`, `submit_image`).
pub fn global_muse_job_queue() -> &'static MuseJobQueue {
    static GLOBAL_QUEUE: OnceLock<MuseJobQueue> = OnceLock::new();
    GLOBAL_QUEUE.get_or_init(|| {
        let workers = std::env::var("GW_MUSEAI_QUEUE_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .map(|n| n.min(MAX_MUSE_QUEUE_WORKERS))
            .unwrap_or(DEFAULT_MUSE_QUEUE_WORKERS);
        let max_depth = std::env::var("GW_MUSEAI_MAX_QUEUE_DEPTH")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MUSE_MAX_QUEUE_DEPTH);
        MuseJobQueue::new_recoverable_with_preflight(workers, max_depth, |_| Ok(()))
    })
}
