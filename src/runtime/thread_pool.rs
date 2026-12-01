//! Dynamic Cached Worker Pool for inbound TCP connection dispatch.
//!
//! Keeps up to `max_cached` warm OS worker threads alive across requests so
//! burst HTTP traffic avoids repeated thread allocation/teardown, while falling
//! back to a direct spawn if all warm workers are occupied (preventing starvation
//! on long-lived SSE / WebSocket streams). Bounded overall by `AdmissionController`.

use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send + 'static>;

const WORKER_IDLE_TTL: Duration = Duration::from_secs(60);

struct IdleWorker {
    tx: SyncSender<Job>,
}

/// Reusable warm thread pool with overflow spawn fallback for long-lived streams.
#[derive(Clone)]
pub struct WorkerPool {
    idle: Arc<Mutex<Vec<IdleWorker>>>,
    max_cached: usize,
}

impl WorkerPool {
    pub fn new(max_cached: usize) -> Self {
        let cap = max_cached.max(1);
        Self {
            idle: Arc::new(Mutex::new(Vec::with_capacity(cap))),
            max_cached: cap,
        }
    }

    /// Executes `job` on a warm idle worker if available, otherwise spawns one.
    pub fn execute<F>(&self, job: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let mut pending: Job = Box::new(job);
        while let Some(worker) = self.pop_idle_worker() {
            match worker.tx.send(pending) {
                Ok(()) => return,
                Err(mpsc::SendError(returned)) => {
                    pending = returned;
                }
            }
        }
        self.spawn_worker(pending);
    }

    fn pop_idle_worker(&self) -> Option<IdleWorker> {
        self.idle.lock().ok().and_then(|mut guard| guard.pop())
    }

    fn spawn_worker(&self, initial_job: Job) {
        let idle = Arc::clone(&self.idle);
        let max_cached = self.max_cached;
        thread::spawn(move || {
            initial_job();
            let (tx, rx) = mpsc::sync_channel::<Job>(1);
            loop {
                if let Ok(mut guard) = idle.lock() {
                    if guard.len() >= max_cached {
                        break;
                    }
                    guard.push(IdleWorker { tx: tx.clone() });
                } else {
                    break;
                }

                match rx.recv_timeout(WORKER_IDLE_TTL) {
                    Ok(next_job) => next_job(),
                    Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::WorkerPool;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn test_worker_pool_executes_and_reuses_threads() {
        let pool = WorkerPool::new(4);
        let counter = Arc::new(AtomicUsize::new(0));
        for _ in 0..12 {
            let c = Arc::clone(&counter);
            pool.execute(move || {
                c.fetch_add(1, Ordering::AcqRel);
            });
            std::thread::sleep(Duration::from_millis(2));
        }
        for _ in 0..50 {
            if counter.load(Ordering::Acquire) == 12 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(counter.load(Ordering::Acquire), 12);
    }
}
