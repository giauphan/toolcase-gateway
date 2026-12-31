//! Bounded warm worker pool for persistent `stdio-stream` personal modules.
//!
//! Reuses long-lived child processes that read newline-delimited JSON lines from `stdin`
//! and emit one JSON response line per request on `stdout`, eliminating repeated fork/exec
//! and SQLite/rules cold-start overhead on hot modules.

use super::stdio::{format_crash_message, spawn_module_child};
use crate::gateway::modules::PersonalManifest;
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStderr};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_IDLE_WORKERS_PER_KEY: usize = 4;
const WORKER_IDLE_TTL: Duration = Duration::from_secs(60);
const REAPER_INTERVAL: Duration = Duration::from_secs(30);
const DAEMON_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const MAX_STDERR_DIAG_BYTES: usize = 4096;
pub(crate) const MAX_STDOUT_LINE_BYTES: usize = 96 * 1024 * 1024;

/// Returns true when a persistent `stdio-stream` module runs long-lived background workers
/// (such as async video renderers, cleanup daemons, or scheduled jobs) that must NOT be
/// killed by the 60s idle-stdin reaper while background work is still in flight.
fn is_long_lived_daemon_module(manifest: &PersonalManifest) -> bool {
    manifest.id.eq_ignore_ascii_case("muse-ai")
        || manifest.capabilities.iter().any(|cap| {
            matches!(
                cap.trim().to_ascii_lowercase().as_str(),
                "daemon" | "keep_alive" | "cron" | "video" | "async_jobs"
            )
        })
}

pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                String::from_utf8(buf)
                    .map(Some)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            };
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "personal module response exceeded byte limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "personal module response exceeded byte limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WorkerKey {
    module_id: String,
    sub_provider_id: String,
    entrypoint: String,
    state_dir: PathBuf,
}

impl WorkerKey {
    fn from_manifest(manifest: &PersonalManifest, sub_provider_id: Option<&str>) -> Self {
        Self {
            module_id: manifest.id.clone(),
            sub_provider_id: sub_provider_id.unwrap_or_default().to_string(),
            entrypoint: manifest.entrypoint.clone(),
            state_dir: crate::gateway::installer::get_state_dir(),
        }
    }
}

pub(crate) fn spawn_draining_stderr_reader(
    stderr: Option<ChildStderr>,
) -> (mpsc::Receiver<String>, JoinHandle<()>) {
    let (tx_err, rx_err) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        if let Some(mut err_stream) = stderr {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match err_stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() < MAX_STDERR_DIAG_BYTES {
                            let remaining = MAX_STDERR_DIAG_BYTES - buf.len();
                            buf.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
            let _ = tx_err.send(String::from_utf8_lossy(&buf).to_string());
        }
    });
    (rx_err, handle)
}

struct WarmWorker {
    child: Child,
    generation: u64,
    keep_alive: bool,
    stdin_tx: Option<mpsc::SyncSender<Vec<u8>>>,
    stdout_rx: mpsc::Receiver<io::Result<String>>,
    stderr_rx: mpsc::Receiver<String>,
    writer_handle: Option<JoinHandle<()>>,
    _reader_handle: JoinHandle<()>,
    _stderr_handle: JoinHandle<()>,
    last_used: Instant,
}

impl WarmWorker {
    fn spawn(
        manifest: &PersonalManifest,
        sub_provider_id: Option<&str>,
        generation: u64,
    ) -> Result<Self, (u16, String)> {
        let keep_alive = is_long_lived_daemon_module(manifest);
        let mut child = spawn_module_child(manifest, sub_provider_id)?;
        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err((
                    502,
                    "Failed to capture stdin for persistent module".to_string(),
                ));
            }
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err((
                    502,
                    "Failed to capture stdout for persistent module".to_string(),
                ));
            }
        };

        let (stderr_rx, stderr_handle) = spawn_draining_stderr_reader(child.stderr.take());
        let (tx, stdout_rx) = mpsc::sync_channel::<io::Result<String>>(2);
        let tx_writer = tx.clone();
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<Vec<u8>>(1);

        let writer_handle = std::thread::spawn(move || {
            while let Ok(bytes) = stdin_rx.recv() {
                if let Err(e) = stdin.write_all(&bytes).and_then(|()| stdin.flush()) {
                    let _ = tx_writer.try_send(Err(e));
                    break;
                }
            }
        });

        let reader_handle = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_bounded_line(&mut reader, MAX_STDOUT_LINE_BYTES) {
                    Ok(None) => {
                        let _ = tx.try_send(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "persistent personal module closed stdout",
                        )));
                        break;
                    }
                    Ok(Some(line)) => {
                        if tx.try_send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.try_send(Err(e));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            generation,
            keep_alive,
            stdin_tx: Some(stdin_tx),
            stdout_rx,
            stderr_rx,
            writer_handle: Some(writer_handle),
            _reader_handle: reader_handle,
            _stderr_handle: stderr_handle,
            last_used: Instant::now(),
        })
    }

    fn is_alive(&mut self) -> bool {
        if !self.keep_alive && self.last_used.elapsed() > WORKER_IDLE_TTL {
            return false;
        }
        if !matches!(self.stdout_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            return false;
        }
        matches!(self.child.try_wait(), Ok(None))
    }

    fn roundtrip(&mut self, line_bytes: Vec<u8>) -> Result<String, (bool, u16, String)> {
        self.roundtrip_with_timeout(line_bytes, super::stdio::resolve_personal_module_timeout())
    }

    fn roundtrip_with_timeout(
        &mut self,
        line_bytes: Vec<u8>,
        timeout: Duration,
    ) -> Result<String, (bool, u16, String)> {
        let Some(ref tx) = self.stdin_tx else {
            return Err((true, 502, "Warm worker stdin channel closed".to_string()));
        };
        if tx.try_send(line_bytes).is_err() {
            return Err((
                true,
                502,
                "Failed to queue request for warm module".to_string(),
            ));
        }

        match self.stdout_rx.recv_timeout(timeout) {
            Ok(Ok(line)) if !line.trim().is_empty() => {
                self.last_used = Instant::now();
                Ok(line)
            }
            Ok(Ok(_)) => Err((
                false,
                502,
                format_crash_message(std::mem::replace(&mut self.stderr_rx, mpsc::channel().1)),
            )),
            Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                self.stdin_tx.take();
                let detail = self
                    .stderr_rx
                    .recv_timeout(Duration::from_millis(150))
                    .unwrap_or_default();
                let msg = if detail.trim().is_empty() {
                    "Persistent personal module closed stdout unexpectedly".to_string()
                } else {
                    format!("Persistent personal module crashed: {}", detail.trim())
                };
                Err((false, 502, msg))
            }
            Ok(Err(e)) => Err((
                false,
                502,
                format!("Failed to write or read persistent module stream: {e}"),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let detail = self
                    .stderr_rx
                    .recv_timeout(Duration::from_millis(100))
                    .unwrap_or_default();
                let msg = if detail.trim().is_empty() {
                    "Persistent personal module closed stdout unexpectedly".to_string()
                } else {
                    format!("Persistent personal module crashed: {}", detail.trim())
                };
                Err((false, 502, msg))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err((
                false,
                504,
                format!(
                    "Personal module execution timed out ({}s limit)",
                    timeout.as_secs()
                ),
            )),
        }
    }

    fn shutdown_graceful(mut self) {
        self.stdin_tx.take();
        let writer_handle = self.writer_handle.take();
        if self.keep_alive {
            let mut child = self.child;
            let _ = std::thread::Builder::new()
                .name("daemon-worker-drain".to_string())
                .spawn(move || {
                    let deadline = Instant::now() + DAEMON_SHUTDOWN_GRACE;
                    let mut exited = false;
                    loop {
                        if writer_handle.as_ref().map_or(true, JoinHandle::is_finished)
                            && matches!(child.try_wait(), Ok(Some(_)))
                        {
                            exited = true;
                            break;
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        std::thread::sleep(remaining.min(Duration::from_millis(50)));
                    }
                    if !exited {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                });
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut step_us = 250_u64;
        let mut exited = false;
        loop {
            if writer_handle.as_ref().map_or(true, JoinHandle::is_finished)
                && matches!(self.child.try_wait(), Ok(Some(_)))
            {
                exited = true;
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_micros(step_us)));
            step_us = (step_us * 2).min(5_000);
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn shutdown_forced(mut self) {
        self.stdin_tx.take();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

struct PoolState {
    workers: HashMap<WorkerKey, VecDeque<WarmWorker>>,
    generations: HashMap<String, u64>,
}

fn global_pool() -> &'static Mutex<PoolState> {
    static POOL: OnceLock<Mutex<PoolState>> = OnceLock::new();
    static REAPER: OnceLock<()> = OnceLock::new();
    let pool = POOL.get_or_init(|| {
        Mutex::new(PoolState {
            workers: HashMap::new(),
            generations: HashMap::new(),
        })
    });
    REAPER.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("personal-stdio-reaper".to_string())
            .spawn(|| loop {
                std::thread::sleep(REAPER_INTERVAL);
                prune_expired_workers();
            });
    });
    pool
}

fn prune_expired_workers() {
    let mut stale = Vec::new();
    if let Ok(mut guard) = global_pool().lock() {
        let now = Instant::now();
        guard.workers.retain(|_, queue| {
            let mut idx = 0;
            while idx < queue.len() {
                let expired = if queue[idx].keep_alive {
                    !matches!(queue[idx].child.try_wait(), Ok(None))
                } else {
                    now.duration_since(queue[idx].last_used) > WORKER_IDLE_TTL
                };
                if expired {
                    if let Some(w) = queue.remove(idx) {
                        stale.push(w);
                    }
                } else {
                    idx += 1;
                }
            }
            !queue.is_empty()
        });
    }
    for worker in stale {
        worker.shutdown_graceful();
    }
}

fn current_generation(module_id: &str) -> u64 {
    global_pool()
        .lock()
        .ok()
        .and_then(|g| g.generations.get(module_id).copied())
        .unwrap_or(0)
}

fn pop_warm_worker(key: &WorkerKey) -> (Option<WarmWorker>, u64) {
    let mut retired = Vec::new();
    let mut popped = None;
    let mut gen = 0;

    if let Ok(mut guard) = global_pool().lock() {
        gen = guard.generations.get(&key.module_id).copied().unwrap_or(0);
        if let Some(queue) = guard.workers.get_mut(key) {
            while let Some(mut worker) = queue.pop_back() {
                if worker.generation == gen && worker.is_alive() {
                    popped = Some(worker);
                    break;
                }
                retired.push(worker);
            }
        }
    }

    for worker in retired {
        worker.shutdown_graceful();
    }
    (popped, gen)
}

fn push_warm_worker(key: WorkerKey, mut worker: WarmWorker) {
    if !worker.is_alive() {
        worker.shutdown_forced();
        return;
    }
    let mut retired = Vec::new();
    let now = Instant::now();

    if let Ok(mut guard) = global_pool().lock() {
        let gen = guard.generations.get(&key.module_id).copied().unwrap_or(0);
        if worker.generation != gen {
            retired.push(worker);
        } else {
            let queue = guard.workers.entry(key).or_default();
            while let Some(front) = queue.front() {
                let front_expired =
                    !front.keep_alive && now.duration_since(front.last_used) > WORKER_IDLE_TTL;
                if front_expired || queue.len() >= MAX_IDLE_WORKERS_PER_KEY {
                    if let Some(old) = queue.pop_front() {
                        retired.push(old);
                    }
                } else {
                    break;
                }
            }
            queue.push_back(worker);
        }
    } else {
        retired.push(worker);
    }

    for old in retired {
        old.shutdown_graceful();
    }
}

/// Evicts and terminates all pooled warm workers belonging to `module_id` and bumps its generation
/// so any in-flight workers checked out before invalidation are shut down on return.
pub fn evict_personal_workers(module_id: &str) {
    let drained: Vec<VecDeque<WarmWorker>> = match global_pool().lock() {
        Ok(mut guard) => {
            let entry = guard.generations.entry(module_id.to_string()).or_insert(0);
            *entry = entry.wrapping_add(1);
            let keys: Vec<WorkerKey> = guard
                .workers
                .keys()
                .filter(|k| k.module_id == module_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.workers.remove(&k))
                .collect()
        }
        Err(_) => return,
    };
    for queue in drained {
        for worker in queue {
            worker.shutdown_graceful();
        }
    }
}

/// Executes a request payload against a persistent `stdio-stream` module worker pool.
pub(crate) fn execute_persistent_stdio(
    manifest: &PersonalManifest,
    sub_provider_id: Option<&str>,
    payload: &serde_json::Value,
) -> Result<String, (u16, String)> {
    let mut line_bytes = match serde_json::to_vec(payload) {
        Ok(v) => v,
        Err(e) => {
            return Err((
                500,
                format!("Failed to serialize personal module payload: {e}"),
            ));
        }
    };
    line_bytes.push(b'\n');

    let key = WorkerKey::from_manifest(manifest, sub_provider_id);
    let (popped, mut gen) = pop_warm_worker(&key);
    if let Some(mut worker) = popped {
        match worker.roundtrip(line_bytes.clone()) {
            Ok(resp) => {
                push_warm_worker(key, worker);
                return Ok(resp);
            }
            Err((retry_before_delivery, code, msg)) => {
                worker.shutdown_forced();
                if !retry_before_delivery {
                    return Err((code, msg));
                }
                gen = current_generation(&manifest.id);
            }
        }
    }

    let mut fresh = WarmWorker::spawn(manifest, sub_provider_id, gen)?;
    match fresh.roundtrip(line_bytes) {
        Ok(resp) => {
            push_warm_worker(key, fresh);
            Ok(resp)
        }
        Err((_, code, msg)) => {
            fresh.shutdown_forced();
            Err((code, msg))
        }
    }
}

#[cfg(test)]
#[path = "worker_pool_tests.rs"]
mod tests;
