//! FFmpeg/FFprobe infrastructure adapter for last-frame extraction and multi-clip MP4 stitching.
//!
//! All external process invocations pass arguments directly (no shell interpolation) and enforce
//! bounded wall-clock timeouts to protect synchronous gateway worker threads.

use super::scenes::VideoStitcherPort;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Concrete FFmpeg/FFprobe infrastructure adapter implementing [`VideoStitcherPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FfmpegStitcher;

impl VideoStitcherPort for FfmpegStitcher {
    fn extract_last_frame_png(&self, video_path: &Path) -> io::Result<Vec<u8>> {
        extract_last_frame_png(video_path)
    }

    fn stitch_clips(
        &self,
        clip_paths: &[PathBuf],
        output_path: &Path,
        requested_aspect_ratio: Option<&str>,
    ) -> io::Result<()> {
        stitch_video_clips_with_aspect(clip_paths, output_path, requested_aspect_ratio)
    }

    fn probe_duration_secs(&self, video_path: &Path) -> Option<f64> {
        probe_video_duration_secs(video_path)
    }
}

const FFMPEG_TIMEOUT: Duration = Duration::from_secs(120);
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClipStreamProfile {
    width: u32,
    height: u32,
    video_codec: String,
    has_audio: bool,
}

fn spawn_pipe_reader<R: io::Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        buf
    })
}

fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("required media binary not found: {e}"),
            )
        } else {
            e
        }
    })?;

    // Drain stdout and stderr concurrently so >64 KiB output cannot deadlock the child process.
    let stdout_handle = spawn_pipe_reader(child.stdout.take());
    let stderr_handle = spawn_pipe_reader(child.stderr.take());

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => {
                let stdout = stdout_handle.join().unwrap_or_default();
                let stderr = stderr_handle.join().unwrap_or_default();
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            None if Instant::now() >= deadline => {
                if let Err(kill_err) = child.kill() {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_ffmpeg",
                        &format!("Failed to kill timed-out media process: {kill_err}"),
                    );
                }
                if let Err(wait_err) = child.wait() {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_ffmpeg",
                        &format!("Failed to reap timed-out media process: {wait_err}"),
                    );
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("media command timed out after {}s", timeout.as_secs()),
                ));
            }
            None => thread::sleep(POLL_INTERVAL),
        }
    }
}

fn cleanup_temp_file(path: &Path) {
    if path.exists() {
        if let Err(e) = fs::remove_file(path) {
            crate::runtime::logger::log_message(
                "WARN",
                "museai_ffmpeg",
                &format!(
                    "Failed to remove temporary media file {}: {e}",
                    path.display()
                ),
            );
        }
    }
}

/// Probes a video file's container duration in seconds via `ffprobe`.
pub fn probe_video_duration_secs(video_path: &Path) -> Option<f64> {
    if !video_path.is_file() {
        return None;
    }
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(video_path);

    let output = run_command_with_timeout(&mut cmd, FFPROBE_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let secs = text.trim().parse::<f64>().ok()?;
    (secs.is_finite() && secs > 0.0).then_some(secs)
}

fn probe_clip_profile(video_path: &Path) -> Option<ClipStreamProfile> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "stream=codec_type,codec_name,width,height",
        "-of",
        "json",
    ])
    .arg(video_path);

    let output = run_command_with_timeout(&mut cmd, FFPROBE_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let streams = json.get("streams")?.as_array()?;

    let mut width = 0u32;
    let mut height = 0u32;
    let mut video_codec = String::new();
    let mut has_audio = false;

    for stream in streams {
        match stream.get("codec_type").and_then(|v| v.as_str()) {
            Some("video") if video_codec.is_empty() => {
                width = stream
                    .get("width")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                height = stream
                    .get("height")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                video_codec = stream
                    .get("codec_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            Some("audio") => {
                has_audio = true;
            }
            _ => {}
        }
    }

    if width == 0 || height == 0 || video_codec.is_empty() {
        return None;
    }

    Some(ClipStreamProfile {
        width,
        height,
        video_codec,
        has_audio,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VideoMediaMetadata {
    pub width: u32,
    pub height: u32,
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub has_audio: bool,
}

/// Probes dimensions, duration, audio presence, and file size of a local MP4 for Telegram `sendVideo`.
pub fn probe_local_video_metadata(video_path: &Path) -> Option<VideoMediaMetadata> {
    let file_size_bytes = fs::metadata(video_path).ok()?.len();
    if file_size_bytes == 0 {
        return None;
    }
    let profile = probe_clip_profile(video_path)?;
    let duration_secs = probe_video_duration_secs(video_path).unwrap_or(10.0);
    Some(VideoMediaMetadata {
        width: profile.width,
        height: profile.height,
        duration_secs,
        file_size_bytes,
        has_audio: profile.has_audio,
    })
}

pub fn cache_local_video_metadata(video_path: &Path) -> Option<VideoMediaMetadata> {
    let meta = probe_local_video_metadata(video_path)?;
    let sidecar = video_path.with_extension("vmeta.json");
    if let Ok(json) = serde_json::to_vec(&meta) {
        let parent = sidecar.parent().unwrap_or_else(|| Path::new("."));
        let tmp_sidecar = parent.join(format!(".tmp-vmeta-{}.json", Uuid::new_v4().simple()));
        if fs::write(&tmp_sidecar, json).is_ok() && fs::rename(&tmp_sidecar, &sidecar).is_err() {
            let _ = fs::remove_file(&tmp_sidecar);
        }
    }
    Some(meta)
}

pub fn load_or_probe_local_video_metadata(video_path: &Path) -> Option<VideoMediaMetadata> {
    if !video_path.is_file() {
        return None;
    }
    let sidecar = video_path.with_extension("vmeta.json");
    if let Ok(bytes) = fs::read(&sidecar) {
        if let Ok(meta) = serde_json::from_slice::<VideoMediaMetadata>(&bytes) {
            return Some(meta);
        }
    }
    cache_local_video_metadata(video_path)
}

fn thumbnail_transcode_lock(thumb_path: &Path) -> &'static std::sync::Mutex<()> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::{Mutex, OnceLock};
    const STRIPES: usize = 64;
    static LOCKS: OnceLock<[Mutex<()>; STRIPES]> = OnceLock::new();
    let table = LOCKS.get_or_init(|| std::array::from_fn(|_| Mutex::new(())));
    let mut hasher = DefaultHasher::new();
    thumb_path.hash(&mut hasher);
    let idx = usize::try_from(hasher.finish() % (STRIPES as u64)).unwrap_or(0);
    &table[idx]
}

/// Generates or returns a cached Telegram-compatible JPEG thumbnail (`<= 320px`, `< 200 KB`).
/// Guarded by a 64-stripe singleflight lock to prevent concurrent `ffmpeg` thumbnail stampedes.
pub fn ensure_video_thumbnail_jpeg(video_path: &Path, thumb_path: &Path) -> io::Result<PathBuf> {
    if thumb_path.is_file() && fs::metadata(thumb_path).is_ok_and(|m| m.len() > 0) {
        return Ok(thumb_path.to_path_buf());
    }
    let _singleflight = thumbnail_transcode_lock(thumb_path)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if thumb_path.is_file() && fs::metadata(thumb_path).is_ok_and(|m| m.len() > 0) {
        return Ok(thumb_path.to_path_buf());
    }
    if !video_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "source video not found for thumbnail generation",
        ));
    }
    if let Some(parent) = thumb_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_jpg = thumb_path.with_extension(format!("tmp-{}.jpg", Uuid::new_v4()));
    let dur = probe_video_duration_secs(video_path).unwrap_or(0.0);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    if dur > 0.6 {
        cmd.args(["-ss", "0.25"]);
    }
    cmd.arg("-i")
        .arg(video_path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(320,iw)':'min(320,ih)':force_original_aspect_ratio=decrease,format=yuvj420p",
            "-q:v",
            "5",
            "-f",
            "image2",
        ])
        .arg(&tmp_jpg);

    let out = run_command_with_timeout(&mut cmd, FFMPEG_TIMEOUT)?;
    if !out.status.success() || !fs::metadata(&tmp_jpg).is_ok_and(|m| m.len() > 0) {
        cleanup_temp_file(&tmp_jpg);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!(
            "ffmpeg failed to generate video thumbnail: {}",
            stderr.trim()
        )));
    }
    if let Err(e) = fs::rename(&tmp_jpg, thumb_path) {
        cleanup_temp_file(&tmp_jpg);
        return Err(e);
    }
    Ok(thumb_path.to_path_buf())
}

fn try_extract_png_with_seek(video_path: &Path, tmp_png: &Path, pre_args: &[&str]) -> bool {
    cleanup_temp_file(tmp_png);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"])
        .args(pre_args)
        .arg("-i")
        .arg(video_path)
        .args(["-update", "1", "-frames:v", "1", "-f", "image2"])
        .arg(tmp_png);
    run_command_with_timeout(&mut cmd, FFMPEG_TIMEOUT)
        .map(|o| o.status.success())
        .unwrap_or(false)
        && fs::metadata(tmp_png).is_ok_and(|m| m.len() > 0)
}

/// Extracts the final frame of a local MP4 video as PNG bytes for visual continuity chaining.
pub fn extract_last_frame_png(video_path: &Path) -> io::Result<Vec<u8>> {
    if !video_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "source video not found for frame extraction: {}",
                video_path.display()
            ),
        ));
    }

    let tmp_png = std::env::temp_dir().join(format!("muse-last-frame-{}.png", Uuid::new_v4()));
    let mut extracted = try_extract_png_with_seek(video_path, &tmp_png, &["-sseof", "-0.15"])
        || try_extract_png_with_seek(video_path, &tmp_png, &["-sseof", "-0.75"]);

    if !extracted {
        if let Some(dur) = probe_video_duration_secs(video_path).filter(|d| *d > 0.25) {
            let seek_ts = format!("{:.3}", (dur - 0.12).max(0.0));
            extracted = try_extract_png_with_seek(video_path, &tmp_png, &["-ss", &seek_ts]);
        }
    }

    if !extracted {
        // Only ultra-short (<0.25s) single-frame clips fall back to unseeked extraction.
        let mut fallback = Command::new("ffmpeg");
        fallback
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(video_path)
            .args(["-frames:v", "1", "-f", "image2"])
            .arg(&tmp_png);
        let out = run_command_with_timeout(&mut fallback, FFMPEG_TIMEOUT)?;
        if !out.status.success() {
            cleanup_temp_file(&tmp_png);
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(io::Error::other(format!(
                "ffmpeg failed to extract last frame: {}",
                stderr.trim()
            )));
        }
    }

    let bytes = fs::read(&tmp_png);
    cleanup_temp_file(&tmp_png);
    let bytes = bytes?;
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "extracted last frame PNG was empty",
        ));
    }
    Ok(bytes)
}

fn escape_concat_path(path: &Path) -> io::Result<String> {
    let abs = fs::canonicalize(path)?;
    let raw = abs.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "clip path contains non-UTF-8 characters",
        )
    })?;
    Ok(raw.replace('\'', "'\\''"))
}

fn try_stream_copy_concat(clip_paths: &[PathBuf], tmp_out: &Path) -> io::Result<()> {
    let list_path = std::env::temp_dir().join(format!("muse-concat-{}.txt", Uuid::new_v4()));
    let mut manifest = String::with_capacity(clip_paths.len() * 64);
    for path in clip_paths {
        let escaped = escape_concat_path(path)?;
        manifest.push_str("file '");
        manifest.push_str(&escaped);
        manifest.push_str("'\n");
    }
    fs::write(&list_path, manifest)?;

    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ])
    .arg(&list_path)
    .args(["-c", "copy", "-movflags", "+faststart"])
    .arg(tmp_out);

    let output = run_command_with_timeout(&mut cmd, FFMPEG_TIMEOUT);
    cleanup_temp_file(&list_path);

    let output = output?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "ffmpeg stream-copy concat failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

fn target_dimensions_for_aspect_ratio(aspect_ratio: &str) -> Option<(u32, u32)> {
    match aspect_ratio.trim() {
        "9:16" => Some((720, 1280)),
        "16:9" => Some((1280, 720)),
        "1:1" => Some((720, 720)),
        "4:3" => Some((960, 720)),
        "5:4" => Some((900, 720)),
        _ => None,
    }
}

fn profile_matches_aspect_ratio(profile: &ClipStreamProfile, target_w: u32, target_h: u32) -> bool {
    if profile.width == 0 || profile.height == 0 || target_w == 0 || target_h == 0 {
        return false;
    }
    let clip_ratio = f64::from(profile.width) / f64::from(profile.height);
    let target_ratio = f64::from(target_w) / f64::from(target_h);
    (clip_ratio - target_ratio).abs() / target_ratio <= 0.03
}

fn run_normalized_reencode_concat(
    clip_paths: &[PathBuf],
    profiles: &[Option<ClipStreamProfile>],
    target_dims: Option<(u32, u32)>,
    tmp_out: &Path,
) -> io::Result<()> {
    let (target_w, target_h) = target_dims
        .or_else(|| {
            profiles
                .iter()
                .flatten()
                .next()
                .map(|p| ((p.width / 2) * 2, (p.height / 2) * 2))
                .filter(|(w, h)| *w >= 2 && *h >= 2)
        })
        .unwrap_or((720, 1280));

    let any_have_audio = profiles
        .iter()
        .any(|p| p.as_ref().is_some_and(|prof| prof.has_audio));

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    for path in clip_paths {
        cmd.arg("-i").arg(path);
    }

    let mut filter = String::with_capacity(clip_paths.len() * 160);
    for (idx, path) in clip_paths.iter().enumerate() {
        // Preserve Muse's native 24 fps cadence instead of forcing 24->30 fps judder.
        filter.push_str(&format!(
            "[{idx}:v]scale={target_w}:{target_h}:force_original_aspect_ratio=increase,\
             crop={target_w}:{target_h},setsar=1,fps=24,format=yuv420p[v{idx}];"
        ));
        if any_have_audio {
            let clip_has_audio = profiles
                .get(idx)
                .and_then(|p| p.as_ref())
                .is_some_and(|prof| prof.has_audio);
            if clip_has_audio {
                filter.push_str(&format!(
                    "[{idx}:a]aresample=async=1:first_pts=0,aformat=sample_fmts=fltp:sample_rates=44100:channel_layouts=stereo[a{idx}];"
                ));
            } else {
                let dur = probe_video_duration_secs(path).unwrap_or(10.0).max(0.1);
                filter.push_str(&format!(
                    "anullsrc=channel_layout=stereo:sample_rate=44100:d={dur:.3},aformat=sample_fmts=fltp:sample_rates=44100:channel_layouts=stereo[a{idx}];"
                ));
            }
        }
    }

    for idx in 0..clip_paths.len() {
        filter.push_str(&format!("[v{idx}]"));
        if any_have_audio {
            filter.push_str(&format!("[a{idx}]"));
        }
    }

    if any_have_audio {
        filter.push_str(&format!(
            "concat=n={}:v=1:a=1[outv][outa]",
            clip_paths.len()
        ));
    } else {
        filter.push_str(&format!("concat=n={}:v=1:a=0[outv]", clip_paths.len()));
    }

    cmd.args(["-filter_complex", &filter, "-map", "[outv]"]);
    if any_have_audio {
        cmd.args(["-map", "[outa]", "-c:a", "aac", "-ac", "2", "-b:a", "128k"]);
    }
    // Cap video bitrate at 4.5 Mbps so 60s stitched videos remain safely under Telegram's 50 MB Bot API limit.
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-maxrate",
        "4500k",
        "-bufsize",
        "9000k",
        "-max_muxing_queue_size",
        "9999",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
    ])
    .arg(tmp_out);

    let output = run_command_with_timeout(&mut cmd, FFMPEG_TIMEOUT)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "ffmpeg normalized concat failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

/// Concatenates one or more local MP4 clips sequentially into `output_path` atomically.
pub fn stitch_video_clips(clip_paths: &[PathBuf], output_path: &Path) -> io::Result<()> {
    stitch_video_clips_with_aspect(clip_paths, output_path, None)
}

/// Concatenates local MP4 clips sequentially into `output_path` and normalizes aspect ratio
/// if any clip diverges from `requested_aspect_ratio`.
pub fn stitch_video_clips_with_aspect(
    clip_paths: &[PathBuf],
    output_path: &Path,
    requested_aspect_ratio: Option<&str>,
) -> io::Result<()> {
    if clip_paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot stitch empty clip list",
        ));
    }
    for path in clip_paths {
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("clip file missing for stitching: {}", path.display()),
            ));
        }
    }

    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp_out = parent.join(format!(".tmp-stitch-{}.mp4", Uuid::new_v4()));

    let target_dims = requested_aspect_ratio.and_then(target_dimensions_for_aspect_ratio);
    let profiles: Vec<Option<ClipStreamProfile>> =
        clip_paths.iter().map(|p| probe_clip_profile(p)).collect();

    let matches_target_aspect = match target_dims {
        Some((tw, th)) => profiles.iter().all(|p| {
            p.as_ref()
                .is_some_and(|prof| profile_matches_aspect_ratio(prof, tw, th))
        }),
        None => true,
    };

    if clip_paths.len() == 1 && matches_target_aspect {
        fs::copy(&clip_paths[0], &tmp_out)?;
        return finalize_stitched_output(&tmp_out, output_path);
    }

    let compatible_for_copy = matches_target_aspect
        && clip_paths.len() > 1
        && profiles
            .first()
            .and_then(|p| p.as_ref())
            .is_some_and(|first| {
                profiles
                    .iter()
                    .all(|other| other.as_ref().is_some_and(|o| o == first))
            });

    let concat_result = if compatible_for_copy {
        match try_stream_copy_concat(clip_paths, &tmp_out) {
            Ok(()) => Ok(()),
            Err(copy_err) => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_ffmpeg",
                    &format!(
                        "Stream-copy concat failed ({copy_err}); falling back to normalized re-encode"
                    ),
                );
                cleanup_temp_file(&tmp_out);
                run_normalized_reencode_concat(clip_paths, &profiles, target_dims, &tmp_out)
            }
        }
    } else {
        run_normalized_reencode_concat(clip_paths, &profiles, target_dims, &tmp_out)
    };

    if let Err(e) = concat_result {
        cleanup_temp_file(&tmp_out);
        return Err(e);
    }

    finalize_stitched_output(&tmp_out, output_path)
}

/// Ensures an existing local MP4 matches `requested_aspect_ratio` (no-op if already matching).
pub fn ensure_video_aspect_ratio(
    video_path: &Path,
    requested_aspect_ratio: &str,
) -> io::Result<()> {
    let Some((tw, th)) = target_dimensions_for_aspect_ratio(requested_aspect_ratio) else {
        return Ok(());
    };
    if !video_path.is_file() {
        return Ok(());
    }
    let Some(prof) = probe_clip_profile(video_path) else {
        return Ok(());
    };
    if profile_matches_aspect_ratio(&prof, tw, th) {
        return Ok(());
    }
    let clips = [video_path.to_path_buf()];
    stitch_video_clips_with_aspect(&clips, video_path, Some(requested_aspect_ratio))
}

fn finalize_stitched_output(tmp_out: &Path, output_path: &Path) -> io::Result<()> {
    let meta = fs::metadata(tmp_out)?;
    if meta.len() == 0 {
        cleanup_temp_file(tmp_out);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stitched MP4 output was empty",
        ));
    }
    if let Err(e) = fs::rename(tmp_out, output_path) {
        cleanup_temp_file(tmp_out);
        return Err(e);
    }
    Ok(())
}
