//! Domain types, validation, duration planning, and manifest persistence for multi-scene
//! (up to 60-second) and Muse Video 2 single-clip (up to 30-second) video generation.

use super::attachment::{parse_and_validate_attachments, VideoAttachment};
use crate::providers::museai::media::{validate_prompt_text, MAX_VIDEO_DURATION_SECS};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Outbound port abstracting media frame extraction, clip stitching, and duration probing
/// so the multi-scene application layer remains decoupled from FFmpeg/OS processes.
pub trait VideoStitcherPort {
    fn extract_last_frame_png(&self, video_path: &Path) -> io::Result<Vec<u8>>;
    fn stitch_clips(
        &self,
        clip_paths: &[PathBuf],
        output_path: &Path,
        requested_aspect_ratio: Option<&str>,
    ) -> io::Result<()>;
    fn probe_duration_secs(&self, video_path: &Path) -> Option<f64>;
}

/// Default per-scene duration in seconds for multi-scene screenplays (6 x 10s = 60s).
pub const MAX_SINGLE_CLIP_SECS: u64 = 10;
/// Maximum single-clip duration natively supported by Muse Video 2 (`30s`, verified Dec 2026).
pub const MAX_VIDEO2_SINGLE_CLIP_SECS: u64 = 30;
/// Maximum number of sequential scenes in a single multi-scene short video job.
pub const MAX_MULTI_SCENE_COUNT: usize = 6;
/// Maximum total duration across all scenes in a multi-scene video job.
pub const MAX_MULTI_SCENE_TOTAL_SECS: u64 = MAX_VIDEO_DURATION_SECS;

/// Validated specification for a single scene turn within a multi-scene video plan.
#[derive(Debug, Clone)]
pub struct SceneSpec {
    pub index: usize,
    pub title: Option<String>,
    pub prompt: String,
    pub duration: u64,
    pub attachments: Vec<VideoAttachment>,
    pub attachment_urls: Vec<String>,
}

/// Validated multi-scene generation plan decomposed into sequential Muse clips.
#[derive(Debug, Clone)]
pub struct MultiScenePlan {
    pub scenes: Vec<SceneSpec>,
    pub total_duration: u64,
    pub continuity: bool,
    pub auto_expanded: bool,
}

/// Persisted progress record for an individual scene clip.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SceneProgressRecord {
    pub scene_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub clip_job_id: String,
    pub prompt: String,
    pub duration: u64,
    pub status: String,
    pub video_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity_frame_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Persisted sidecar manifest tracking multi-scene progress and final stitching metadata.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MultiSceneManifest {
    pub parent_job_id: String,
    pub total_scenes: usize,
    pub completed_scenes: usize,
    pub current_scene: usize,
    pub continuity: bool,
    pub auto_expanded: bool,
    pub stitched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_duration_secs: Option<f64>,
    pub scenes: Vec<SceneProgressRecord>,
}

/// Splits a target duration (`<= 60s`) into sequential clip durations each `<= 10s`.
pub fn split_duration_into_clips(total_secs: u64) -> Vec<u64> {
    split_duration_into_clips_with_max(total_secs, MAX_SINGLE_CLIP_SECS)
}

/// Splits a target duration (`<= 60s`) into sequential clip durations each `<= max_clip_secs`.
pub fn split_duration_into_clips_with_max(total_secs: u64, max_clip_secs: u64) -> Vec<u64> {
    let cap = max_clip_secs.clamp(1, MAX_VIDEO2_SINGLE_CLIP_SECS);
    let clamped = total_secs.clamp(1, MAX_MULTI_SCENE_TOTAL_SECS);
    let mut remaining = clamped;
    let mut chunks = Vec::with_capacity(MAX_MULTI_SCENE_COUNT);
    while remaining > 0 {
        let clip = remaining.min(cap);
        chunks.push(clip);
        remaining = remaining.saturating_sub(clip);
    }
    chunks
}

/// Resolves the maximum single-clip duration for non-screenplay prompts (`30s` Muse Video 2 default).
pub fn effective_single_clip_max_secs(body: &serde_json::Value) -> u64 {
    if body.get("single_clip").and_then(|v| v.as_bool()) == Some(false) {
        return MAX_SINGLE_CLIP_SECS;
    }
    if let Some(explicit) = body.get("max_clip_duration").and_then(|v| v.as_u64()) {
        return explicit.clamp(MAX_SINGLE_CLIP_SECS, MAX_VIDEO2_SINGLE_CLIP_SECS);
    }
    if let Ok(raw) = std::env::var("GW_MUSEAI_MAX_SINGLE_CLIP_SECS") {
        if let Ok(parsed) = raw.trim().parse::<u64>() {
            return parsed.clamp(MAX_SINGLE_CLIP_SECS, MAX_VIDEO2_SINGLE_CLIP_SECS);
        }
    }
    MAX_VIDEO2_SINGLE_CLIP_SECS
}

fn explicit_scene_duration_cap(body: &serde_json::Value) -> u64 {
    if body
        .get("model")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("muse-video-2"))
    {
        return MAX_VIDEO2_SINGLE_CLIP_SECS;
    }
    if let Some(explicit) = body.get("max_clip_duration").and_then(|v| v.as_u64()) {
        return explicit.clamp(MAX_SINGLE_CLIP_SECS, MAX_VIDEO2_SINGLE_CLIP_SECS);
    }
    MAX_SINGLE_CLIP_SECS
}

fn parse_scene_duration(value: Option<&serde_json::Value>, max_secs: u64) -> io::Result<u64> {
    match value {
        None => Ok(MAX_SINGLE_CLIP_SECS),
        Some(v) => {
            let parsed = v.as_u64().or_else(|| {
                v.as_str()
                    .and_then(|text| text.strip_suffix('s').unwrap_or(text).parse::<u64>().ok())
            });
            let secs = parsed.filter(|s| *s > 0).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "scene duration must be a positive integer",
                )
            })?;
            if secs > max_secs {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "individual scene duration ({secs}s) exceeds Muse single-clip maximum of {max_secs} seconds"
                    ),
                ));
            }
            Ok(secs)
        }
    }
}

pub fn parse_continuity_flag(body: &serde_json::Value) -> bool {
    if let Some(val) = body
        .get("continuity")
        .or_else(|| body.get("carry_last_frame"))
    {
        if let Some(b) = val.as_bool() {
            return b;
        }
        if let Some(s) = val.as_str() {
            let trimmed = s.trim();
            return !(trimmed.eq_ignore_ascii_case("false")
                || trimmed == "0"
                || trimmed.eq_ignore_ascii_case("no"));
        }
    }
    true
}

/// Extracts the primary prompt from either top-level `prompt` or `scenes[0].prompt`.
pub fn extract_primary_prompt(body: &serde_json::Value) -> io::Result<String> {
    if let Some(raw) = body.get("prompt").and_then(|v| v.as_str()) {
        if !raw.trim().is_empty() {
            return validate_prompt_text(raw);
        }
    }
    if let Some(scenes) = body.get("scenes").and_then(|v| v.as_array()) {
        if let Some(first_prompt) = scenes
            .first()
            .and_then(|s| s.get("prompt"))
            .and_then(|v| v.as_str())
        {
            return validate_prompt_text(first_prompt);
        }
    }
    if let Some(raw) = body.get("prompt").and_then(|v| v.as_str()) {
        return validate_prompt_text(raw);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "missing 'prompt' field",
    ))
}

fn parse_explicit_scenes(
    scenes_val: &serde_json::Value,
    scene_max_secs: u64,
    continuity: bool,
    base_attachments: &[VideoAttachment],
) -> io::Result<Option<MultiScenePlan>> {
    let items = scenes_val.as_array().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "'scenes' must be a JSON array of scene objects",
        )
    })?;

    if items.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "'scenes' array must contain at least one scene",
        ));
    }

    if items.len() > MAX_MULTI_SCENE_COUNT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "'scenes' exceeds maximum of {MAX_MULTI_SCENE_COUNT} scenes (max {MAX_MULTI_SCENE_TOTAL_SECS}s total)"
            ),
        ));
    }

    let mut specs = Vec::with_capacity(items.len());
    let mut total_duration: u64 = 0;

    for (idx, item) in items.iter().enumerate() {
        if !item.is_object() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("scene {} must be a JSON object", idx + 1),
            ));
        }
        let raw_prompt = item.get("prompt").and_then(|v| v.as_str()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("scene {} is missing a 'prompt' field", idx + 1),
            )
        })?;
        let prompt = validate_prompt_text(raw_prompt)?;
        let duration = parse_scene_duration(item.get("duration"), scene_max_secs)?;
        total_duration = total_duration.saturating_add(duration);

        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut attachments = parse_and_validate_attachments(item)?;
        if idx == 0 && attachments.is_empty() && !base_attachments.is_empty() {
            attachments = base_attachments.to_vec();
        }
        let attachment_urls = attachments
            .iter()
            .map(|a| a.as_reference().to_string())
            .collect();

        specs.push(SceneSpec {
            index: idx + 1,
            title,
            prompt,
            duration,
            attachments,
            attachment_urls,
        });
    }

    if total_duration > MAX_MULTI_SCENE_TOTAL_SECS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "total duration across scenes ({total_duration}s) exceeds maximum of {MAX_MULTI_SCENE_TOTAL_SECS} seconds"
            ),
        ));
    }

    if specs.len() == 1 {
        return Ok(None);
    }

    Ok(Some(MultiScenePlan {
        scenes: specs,
        total_duration,
        continuity,
        auto_expanded: false,
    }))
}

fn build_auto_expanded_plan(
    prompt: &str,
    total_duration: u64,
    chunk_max_secs: u64,
    continuity: bool,
    base_attachments: &[VideoAttachment],
) -> MultiScenePlan {
    let chunks = split_duration_into_clips_with_max(total_duration, chunk_max_secs);
    let total_scenes = chunks.len();
    let mut specs = Vec::with_capacity(total_scenes);

    for (idx, clip_dur) in chunks.into_iter().enumerate() {
        let scene_num = idx + 1;
        let beat_label = if scene_num == 1 {
            "Opening Beat"
        } else if scene_num == total_scenes {
            "Closing Beat"
        } else {
            "Continuation Beat"
        };
        let beat_prompt = if scene_num == 1 {
            format!("Scene {scene_num}/{total_scenes} ({beat_label}, {clip_dur}s): {prompt}")
        } else {
            format!(
                "Scene {scene_num}/{total_scenes} ({beat_label}, {clip_dur}s): Continue the story and visual motion seamlessly from the previous scene — {prompt}"
            )
        };
        let attachments = if idx == 0 {
            base_attachments.to_vec()
        } else {
            Vec::new()
        };
        let attachment_urls = attachments
            .iter()
            .map(|a| a.as_reference().to_string())
            .collect();

        specs.push(SceneSpec {
            index: scene_num,
            title: Some(format!("Turn {scene_num}: {beat_label}")),
            prompt: beat_prompt,
            duration: clip_dur,
            attachments,
            attachment_urls,
        });
    }

    MultiScenePlan {
        scenes: specs,
        total_duration,
        continuity,
        auto_expanded: true,
    }
}

/// Parses an explicit `scenes` array, decomposes an inline multi-scene screenplay (`Cảnh 1..N` /
/// `Scene 1..N`), or handles single-prompt Muse Video 2 single clips (`<= 30s` default, burning
/// 1 weekly clip slot instead of 2–3) while auto-expanding longer durations (`> 30s`).
pub fn parse_multi_scene_plan(
    body: &serde_json::Value,
    primary_prompt: &str,
    requested_duration: u64,
    base_attachments: &[VideoAttachment],
) -> io::Result<Option<MultiScenePlan>> {
    let continuity = parse_continuity_flag(body);

    if let Some(scenes_val) = body.get("scenes") {
        if !scenes_val.is_null() {
            let scene_cap = explicit_scene_duration_cap(body);
            return parse_explicit_scenes(scenes_val, scene_cap, continuity, base_attachments);
        }
    }

    let has_explicit_duration = body.get("duration").is_some_and(|v| !v.is_null());
    if requested_duration > MAX_SINGLE_CLIP_SECS || !has_explicit_duration {
        if let Some(inline_plan) = super::inline_script::try_parse_inline_script_scenes(
            primary_prompt,
            has_explicit_duration.then_some(requested_duration),
            continuity,
            base_attachments,
        ) {
            return Ok(Some(inline_plan));
        }
    }

    let single_clip_max = effective_single_clip_max_secs(body);
    if requested_duration > single_clip_max {
        let chunk_max = body
            .get("max_clip_duration")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(MAX_SINGLE_CLIP_SECS, MAX_VIDEO2_SINGLE_CLIP_SECS))
            .unwrap_or(MAX_SINGLE_CLIP_SECS);
        return Ok(Some(build_auto_expanded_plan(
            primary_prompt,
            requested_duration,
            chunk_max,
            continuity,
            base_attachments,
        )));
    }

    Ok(None)
}

pub fn scene_manifest_path(job_id: &str) -> io::Result<PathBuf> {
    let base = super::super::lifecycle::job_file_path(job_id)?;
    Ok(base.with_extension("scenes"))
}

pub fn save_scene_manifest(manifest: &MultiSceneManifest) -> io::Result<()> {
    let path = scene_manifest_path(&manifest.parent_job_id)?;
    let tmp_path = path.with_extension("scenes.tmp");
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp_path, json)?;
    fs::rename(&tmp_path, &path)?;
    Ok(())
}

pub fn load_scene_manifest(job_id: &str) -> Option<MultiSceneManifest> {
    let path = scene_manifest_path(job_id).ok()?;
    let target = if path.is_file() {
        path
    } else {
        let legacy = path.with_extension("scenes.json");
        if legacy.is_file() {
            legacy
        } else {
            return None;
        }
    };
    let data = fs::read_to_string(target).ok()?;
    serde_json::from_str(&data).ok()
}

pub fn enrich_video_response_with_scenes(job_id: &str, response: &mut serde_json::Value) {
    let Some(manifest) = load_scene_manifest(job_id) else {
        return;
    };
    if let Some(obj) = response.as_object_mut() {
        obj.insert(
            "total_scenes".to_string(),
            serde_json::Value::from(manifest.total_scenes),
        );
        obj.insert(
            "completed_scenes".to_string(),
            serde_json::Value::from(manifest.completed_scenes),
        );
        obj.insert(
            "current_scene".to_string(),
            serde_json::Value::from(manifest.current_scene),
        );
        obj.insert(
            "continuity".to_string(),
            serde_json::Value::from(manifest.continuity),
        );
        obj.insert(
            "auto_expanded".to_string(),
            serde_json::Value::from(manifest.auto_expanded),
        );
        obj.insert(
            "stitched".to_string(),
            serde_json::Value::from(manifest.stitched),
        );
        if let Some(actual_secs) = manifest.actual_duration_secs {
            if let Some(num) = serde_json::Number::from_f64(actual_secs) {
                obj.insert(
                    "actual_duration_secs".to_string(),
                    serde_json::Value::Number(num),
                );
            }
        }
        if let Ok(scenes_val) = serde_json::to_value(&manifest.scenes) {
            obj.insert("scenes".to_string(), scenes_val);
        }
    }
}
