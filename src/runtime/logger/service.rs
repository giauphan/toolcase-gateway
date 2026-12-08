//! Logger public interface and non-blocking background writer singleton.

use super::archive::cleanup_expired_logs;
use super::types::LogConfig;
use super::writer::LogWriter;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;

const LOG_CHANNEL_CAPACITY: usize = 4096;

enum LogCommand {
    Entry {
        level: String,
        target: String,
        msg: String,
    },
    Access {
        method: String,
        path: String,
        client_ip: String,
        status: Option<u16>,
        duration_ms: Option<u64>,
    },
    SetDir {
        dir: PathBuf,
        ack: mpsc::SyncSender<()>,
    },
    Cleanup {
        ack: mpsc::SyncSender<io::Result<usize>>,
    },
    Flush {
        ack: mpsc::SyncSender<()>,
    },
    Shutdown {
        ack: mpsc::SyncSender<()>,
    },
}

pub struct Logger {
    tx: mpsc::SyncSender<LogCommand>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    dropped: AtomicU64,
}

impl Logger {
    pub fn new(config: LogConfig) -> Self {
        let (tx, rx) = mpsc::sync_channel::<LogCommand>(LOG_CHANNEL_CAPACITY);
        let handle = match thread::Builder::new()
            .name("gateway-logger".to_string())
            .spawn(move || {
                let mut writer = LogWriter::new(config);
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        LogCommand::Entry { level, target, msg } => {
                            writer.write_entry(&level, &target, &msg);
                        }
                        LogCommand::Access {
                            method,
                            path,
                            client_ip,
                            status,
                            duration_ms,
                        } => {
                            writer.write_access_entry(
                                &method,
                                &path,
                                &client_ip,
                                status,
                                duration_ms,
                            );
                        }
                        LogCommand::SetDir { dir, ack } => {
                            writer.set_dir(dir);
                            let _ = ack.send(());
                        }
                        LogCommand::Cleanup { ack } => {
                            let res = cleanup_expired_logs(
                                &writer.config.dir,
                                writer.config.retention_days,
                            );
                            let _ = ack.send(res);
                        }
                        LogCommand::Flush { ack } => {
                            let _ = ack.send(());
                        }
                        LogCommand::Shutdown { ack } => {
                            let _ = ack.send(());
                            break;
                        }
                    }
                }
            }) {
            Ok(h) => Some(h),
            Err(err) => {
                eprintln!("warning: failed to spawn gateway-logger thread: {err}");
                None
            }
        };
        Self {
            tx,
            worker: Mutex::new(handle),
            dropped: AtomicU64::new(0),
        }
    }

    fn enqueue(&self, cmd: LogCommand) {
        if self.tx.try_send(cmd).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn dropped_entries(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn log(&self, level: &str, target: &str, msg: &str) {
        self.enqueue(LogCommand::Entry {
            level: level.to_string(),
            target: target.to_string(),
            msg: msg.to_string(),
        });
    }

    pub fn log_access(&self, method: &str, path: &str, client_ip: &str) {
        self.enqueue(LogCommand::Access {
            method: method.to_string(),
            path: path.to_string(),
            client_ip: client_ip.to_string(),
            status: None,
            duration_ms: None,
        });
    }

    pub fn log_access_with_status(
        &self,
        method: &str,
        path: &str,
        client_ip: &str,
        status: u16,
        duration_ms: u64,
    ) {
        self.enqueue(LogCommand::Access {
            method: method.to_string(),
            path: path.to_string(),
            client_ip: client_ip.to_string(),
            status: Some(status),
            duration_ms: Some(duration_ms),
        });
    }

    pub fn set_dir<P: AsRef<Path>>(&self, dir: P) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(LogCommand::SetDir {
                dir: dir.as_ref().to_path_buf(),
                ack: ack_tx,
            })
            .is_ok()
        {
            let _ = ack_rx.recv();
        }
    }

    pub fn cleanup_logs(&self) -> io::Result<usize> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.tx
            .send(LogCommand::Cleanup { ack: ack_tx })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "logger worker unavailable"))?;
        ack_rx
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "logger worker disconnected"))?
    }

    /// Waits for all previously queued log entries to be written to disk.
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(LogCommand::Flush { ack: ack_tx }).is_ok() {
            let _ = ack_rx.recv();
        }
    }

    /// Drains queued log entries and joins the background writer thread.
    pub fn shutdown(&self) {
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if self.tx.send(LogCommand::Shutdown { ack: ack_tx }).is_ok() {
                let _ = ack_rx.recv();
            }
            let _ = handle.join();
        }
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static GLOBAL_LOGGER: OnceLock<Logger> = OnceLock::new();

pub fn default_logger() -> &'static Logger {
    GLOBAL_LOGGER.get_or_init(|| Logger::new(LogConfig::default()))
}

/// Log a message with a given level and subsystem target to the global logger.
pub fn log_message(level: &str, target: &str, msg: &str) {
    default_logger().log(level, target, msg);
}

/// Log an HTTP request access entry to the global logger.
pub fn log_access(method: &str, path: &str, client_ip: &str) {
    default_logger().log_access(method, path, client_ip);
}

/// Log an HTTP request access entry with final response status and duration to the global logger.
pub fn log_access_with_status(
    method: &str,
    path: &str,
    client_ip: &str,
    status: u16,
    duration_ms: u64,
) {
    default_logger().log_access_with_status(method, path, client_ip, status, duration_ms);
}

/// Set the log output directory at runtime for the global logger.
pub fn set_log_dir<P: AsRef<Path>>(dir: P) {
    default_logger().set_dir(dir);
}

/// Trigger immediate cleanup of expired logs for the global logger.
pub fn cleanup_expired_logs_default() -> io::Result<usize> {
    default_logger().cleanup_logs()
}

/// Flushes and shuts down the global logger worker thread cleanly.
pub fn shutdown_logger() {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_blocking_logger_delivers_entries_and_rotates_dir() {
        let dir = std::env::temp_dir().join(format!("gw_async_log_{}", uuid::Uuid::new_v4()));
        let logger = Logger::new(LogConfig {
            dir: dir.clone(),
            retention_days: 7,
            max_size_bytes: 1024 * 1024,
            ..LogConfig::default()
        });
        logger.log("INFO", "test", "hello non-blocking logger");
        logger.log_access_with_status("GET", "/health", "127.0.0.1", 200, 3);
        logger.shutdown();
        assert_eq!(logger.dropped_entries(), 0);
        let content = std::fs::read_to_string(dir.join("gateway.log")).expect("log written");
        assert!(content.contains("hello non-blocking logger"));
        assert!(content.contains("GET /health"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
