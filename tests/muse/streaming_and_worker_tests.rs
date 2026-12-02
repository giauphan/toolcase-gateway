//! Streaming Range/Content-Range tests and worker-pool resize/recovery tests for Muse.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use toolcase_gateway::museai::queue::MuseJobQueue;

fn parse_http_status(head: &str) -> u16 {
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}

fn send_media_request(
    port: u16,
    job_id: &str,
    method: &str,
    range_header: Option<&str>,
) -> (u16, String, Vec<u8>) {
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let range_line = range_header
        .map(|v| format!("Range: {v}\r\n"))
        .unwrap_or_default();
    write!(
        client,
        "{method} /muse-ai/v1/videos/{job_id}/content HTTP/1.1\r\nHost: localhost\r\n{range_line}Connection: close\r\n\r\n"
    )
    .unwrap();
    client.flush().unwrap();
    let mut raw = Vec::new();
    client.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = parse_http_status(&head);
    let body = raw[split + 4..].to_vec();
    (status, head, body)
}

#[test]
fn test_muse_streaming_media_and_http_range_serving() {
    let job_id = format!("vid-stream-{}", uuid::Uuid::new_v4());
    let payload: Vec<u8> = (0..32768).map(|i| (i % 251) as u8).collect();
    let media_path = toolcase_gateway::museai::video::save_video_media(&job_id, &payload).unwrap();

    struct StreamTestGuard {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        media_path: std::path::PathBuf,
    }
    impl Drop for StreamTestGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = std::fs::remove_file(&self.media_path);
        }
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let jid_clone = job_id.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        let mut handled = 0usize;
        while handled < 8 && !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    handled += 1;
                    let _ = client.set_nonblocking(false);
                    let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
                    let req = toolcase_gateway::http::read_request(&mut client).unwrap();
                    toolcase_gateway::museai::video::handle_get_video_content(
                        &mut client,
                        &jid_clone,
                        &req,
                    )
                    .unwrap();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("streaming test server accept failed: {e}"),
            }
        }
    });
    let mut guard = StreamTestGuard {
        stop: Arc::clone(&stop),
        handle: Some(srv),
        media_path,
    };

    // 1. Range request (bytes=1000-1999)
    let (s1, h1, b1) = send_media_request(port, &job_id, "GET", Some("bytes=1000-1999"));
    assert_eq!(s1, 206);
    assert!(h1
        .lines()
        .any(|line| line.eq_ignore_ascii_case("Content-Range: bytes 1000-1999/32768")));
    assert!(h1.lines().any(|line| line
        .to_ascii_lowercase()
        .starts_with("content-disposition:")));
    assert_eq!(b1, &payload[1000..=1999]);

    // 2. Full GET request
    let (s2, _, b2) = send_media_request(port, &job_id, "GET", None);
    assert_eq!(s2, 200);
    assert_eq!(b2, payload.as_slice());

    // 3. HEAD request with Range header must ignore Range and return 200 OK with full Content-Length
    let (s3, h3, b3) = send_media_request(port, &job_id, "HEAD", Some("bytes=0-9"));
    assert_eq!(s3, 200);
    let parsed_head_len = h3
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("Content-Length")
                .then(|| val.trim().parse::<usize>().ok())?
        })
        .expect("HEAD response missing Content-Length");
    assert_eq!(parsed_head_len, payload.len());
    assert!(b3.is_empty());

    // 4. Multi-range GET header must fall back to full 200 OK rather than serving a mangled 206
    let (s4, _, b4) = send_media_request(port, &job_id, "GET", Some("bytes=10-19,900-909"));
    assert_eq!(s4, 200);
    assert_eq!(b4, payload.as_slice());

    // 5. Overflowing end offset clamps to EOF (206)
    let (s5, _, b5) = send_media_request(
        port,
        &job_id,
        "GET",
        Some("bytes=32700-18446744073709551616"),
    );
    assert_eq!(s5, 206);
    assert_eq!(b5, &payload[32700..]);

    // 6. Case-insensitive unit `Bytes` on last byte returns 1-byte 206 Partial Content
    let (s6, h6, b6) = send_media_request(port, &job_id, "GET", Some("Bytes=32767-"));
    assert_eq!(s6, 206);
    assert!(h6
        .lines()
        .any(|line| line.eq_ignore_ascii_case("Content-Range: bytes 32767-32767/32768")));
    assert_eq!(b6, &payload[32767..]);

    // 7. Valid byte range starting at or past EOF (including > usize::MAX) returns 416 with Content-Range
    let (s7, h7, b7) =
        send_media_request(port, &job_id, "GET", Some("bytes=18446744073709551616-"));
    assert_eq!(s7, 416);
    assert!(h7
        .lines()
        .any(|line| line.eq_ignore_ascii_case("Content-Range: bytes */32768")));
    assert!(b7.is_empty());

    // 8. Malformed non-numeric range falls back to 200 OK
    let (s8, _, b8) = send_media_request(port, &job_id, "GET", Some("bytes=notanumber-"));
    assert_eq!(s8, 200);
    assert_eq!(b8, payload.as_slice());

    guard.stop.store(true, Ordering::Release);
    guard.handle.take().unwrap().join().unwrap();
    let _ = std::fs::remove_file(&guard.media_path);
}

#[test]
fn test_single_worker_queue_replaces_worker_when_worker_abnormally_exits_via_drop_panic() {
    let drop_ran = Arc::new(AtomicBool::new(false));
    struct BombDrop(Arc<AtomicBool>);
    impl Drop for BombDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            panic!("panic during panic payload drop unwinds worker thread");
        }
    }

    let queue = MuseJobQueue::new(1, 16).unwrap();
    assert_eq!(queue.worker_count(), 1);

    let orig_tid = Arc::new(std::sync::Mutex::new(None::<std::thread::ThreadId>));
    let orig_tid_worker = Arc::clone(&orig_tid);
    let drop_ran_worker = Arc::clone(&drop_ran);
    queue
        .enqueue(move || {
            *orig_tid_worker.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::thread::current().id());
            let bomb = BombDrop(drop_ran_worker);
            std::panic::panic_any(bomb);
        })
        .unwrap();
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    assert!(drop_ran.load(Ordering::Acquire));

    let replacement_deadline = Instant::now() + Duration::from_secs(2);
    while queue.worker_count() < 1 && Instant::now() < replacement_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(queue.worker_count(), 1);

    let followup_tid = Arc::new(std::sync::Mutex::new(None::<std::thread::ThreadId>));
    let followup_tid_worker = Arc::clone(&followup_tid);
    queue
        .enqueue(move || {
            *followup_tid_worker
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
        })
        .unwrap();
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    let tid1 = orig_tid
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("original task thread id recorded");
    let tid2 = followup_tid
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("follow-up task thread id recorded");
    assert_ne!(
        tid1, tid2,
        "replacement worker must be a distinct OS thread"
    );
}

#[test]
fn test_update_limits_retires_excess_workers_and_scales_back_up() {
    let queue = MuseJobQueue::new(3, 64).unwrap();
    assert_eq!(queue.worker_count(), 3);

    queue.update_limits(1, 64);
    let shrink_deadline = Instant::now() + Duration::from_secs(2);
    while queue.worker_count() > 1 && Instant::now() < shrink_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(queue.worker_count(), 1);

    let active_now = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    for _ in 0..4 {
        let active_c = Arc::clone(&active_now);
        let max_c = Arc::clone(&max_seen);
        queue
            .enqueue(move || {
                let cur = active_c.fetch_add(1, Ordering::AcqRel) + 1;
                max_c.fetch_max(cur, Ordering::AcqRel);
                thread::sleep(Duration::from_millis(20));
                active_c.fetch_sub(1, Ordering::AcqRel);
            })
            .unwrap();
    }
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    assert_eq!(max_seen.load(Ordering::Acquire), 1);

    queue.update_limits(2, 64);
    assert_eq!(queue.worker_count(), 2);
}
