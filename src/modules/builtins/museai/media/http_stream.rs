//! Zero-allocation disk-to-socket HTTP media streaming adapter with Range support.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::Path;

enum ByteRangeOutcome {
    Satisfiable(u64, u64),
    Unsatisfiable,
    Ignore,
}

fn parse_saturating_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut acc = 0u64;
    for byte in raw.bytes() {
        let digit = u64::from(byte - b'0');
        acc = acc.saturating_mul(10).saturating_add(digit);
    }
    Some(acc)
}

fn parse_single_byte_range(range_val: &str, total_len: u64) -> ByteRangeOutcome {
    let Some((unit, spec_raw)) = range_val.trim().split_once('=') else {
        return ByteRangeOutcome::Ignore;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return ByteRangeOutcome::Ignore;
    }
    let range_spec = spec_raw.trim();
    if range_spec.contains(',') {
        return ByteRangeOutcome::Ignore;
    }
    let Some((start_raw, end_raw)) = range_spec.split_once('-') else {
        return ByteRangeOutcome::Ignore;
    };
    let start_str = start_raw.trim();
    let end_str = end_raw.trim();
    if end_str.contains('-') {
        return ByteRangeOutcome::Ignore;
    }

    let (start, end) = if start_str.is_empty() {
        let Some(suffix_len) = parse_saturating_u64(end_str) else {
            return ByteRangeOutcome::Ignore;
        };
        if suffix_len == 0 || total_len == 0 {
            return ByteRangeOutcome::Unsatisfiable;
        }
        (
            total_len.saturating_sub(suffix_len),
            total_len.saturating_sub(1),
        )
    } else {
        let Some(start) = parse_saturating_u64(start_str) else {
            return ByteRangeOutcome::Ignore;
        };
        if start >= total_len {
            return ByteRangeOutcome::Unsatisfiable;
        }
        let end = if end_str.is_empty() {
            total_len - 1
        } else {
            let Some(parsed_end) = parse_saturating_u64(end_str) else {
                return ByteRangeOutcome::Ignore;
            };
            parsed_end.min(total_len - 1)
        };
        (start, end)
    };
    if start <= end {
        ByteRangeOutcome::Satisfiable(start, end)
    } else {
        ByteRangeOutcome::Unsatisfiable
    }
}

/// Streams a file directly from disk to a `TcpStream` with optional HTTP `Range` support.
pub fn stream_media_file(
    client: &mut TcpStream,
    path: &Path,
    content_type: &str,
    disposition: &str,
    range_header: Option<&str>,
    is_head: bool,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let total_len = file.metadata()?.len();

    if let Some(range_val) = range_header {
        match parse_single_byte_range(range_val, total_len) {
            ByteRangeOutcome::Satisfiable(start, end) => {
                let content_len = end - start + 1;
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     Content-Type: {content_type}\r\n\
                     Content-Range: bytes {start}-{end}/{total_len}\r\n\
                     Content-Length: {content_len}\r\n\
                     Accept-Ranges: bytes\r\n\
                     Access-Control-Allow-Origin: *\r\n\
                     Access-Control-Allow-Headers: Range, Content-Type, Accept\r\n\
                     Access-Control-Expose-Headers: Content-Range, Content-Length, Accept-Ranges\r\n\
                     Content-Disposition: {disposition}\r\n\
                     Connection: close\r\n\r\n"
                );
                client.write_all(header.as_bytes())?;
                if !is_head {
                    file.seek(SeekFrom::Start(start))?;
                    copy_exact_len(&mut file, client, content_len)?;
                }
                return client.flush();
            }
            ByteRangeOutcome::Unsatisfiable => {
                let header = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     Content-Range: bytes */{total_len}\r\n\
                     Content-Length: 0\r\n\
                     Accept-Ranges: bytes\r\n\
                     Access-Control-Allow-Origin: *\r\n\
                     Access-Control-Allow-Headers: Range, Content-Type, Accept\r\n\
                     Access-Control-Expose-Headers: Content-Range, Content-Length, Accept-Ranges\r\n\
                     Connection: close\r\n\r\n"
                );
                client.write_all(header.as_bytes())?;
                return client.flush();
            }
            ByteRangeOutcome::Ignore => {}
        }
    }

    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {total_len}\r\n\
         Accept-Ranges: bytes\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: Range, Content-Type, Accept\r\n\
         Access-Control-Expose-Headers: Content-Range, Content-Length, Accept-Ranges\r\n\
         Content-Disposition: {disposition}\r\n\
         Connection: close\r\n\r\n"
    );
    client.write_all(header.as_bytes())?;
    if !is_head {
        copy_exact_len(&mut file, client, total_len)?;
    }
    client.flush()
}

fn copy_exact_len(reader: &mut File, writer: &mut TcpStream, mut remaining: u64) -> io::Result<()> {
    let mut buf = [0u8; 16384];
    while remaining > 0 {
        let to_read = usize::try_from(remaining)
            .unwrap_or(buf.len())
            .min(buf.len());
        let n = match reader.read(&mut buf[..to_read]) {
            Ok(n) => n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("unexpected EOF streaming media ({remaining} bytes remaining)"),
            ));
        }
        writer.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}
