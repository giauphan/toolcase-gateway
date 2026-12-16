//! Multi-scene video application use case: chains sequential <=10s Muse clips with
//! optional last-frame visual continuity and stitches completed clips via `VideoStitcherPort`.

use super::attachment::{VideoAttachment, MAX_ATTACHMENTS_PER_REQUEST};
use super::ffmpeg::FfmpegStitcher;
use super::media::{has_video_media, video_media_path};
use super::request::{build_attachment_item, ValidatedVideoRequest};
use super::scenes::{
    enrich_video_response_with_scenes, save_scene_manifest, MultiSceneManifest, MultiScenePlan,
    SceneProgressRecord, SceneSpec, VideoStitcherPort,
};
use super::url::{
    build_video_prompt_with_attachments, extract_url_from_text, is_supported_video_url,
    is_vm_media_url,
};
use crate::config::Config;
use crate::providers::museai::media::ArtifactWait;
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_REMOTE_CLIP_BYTES: u64 = 150 * 1024 * 1024;
const MULTISCENE_GATE_HEARTBEAT_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

struct MultiSceneGate {
    active: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}

struct MultiScenePermit<'a> {
    gate: &'a MultiSceneGate,
}

impl Drop for MultiScenePermit<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .gate
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = guard.saturating_sub(1);
        self.gate.cv.notify_one();
    }
}

fn global_multiscene_gate() -> &'static MultiSceneGate {
    static GATE: std::sync::OnceLock<MultiSceneGate> = std::sync::OnceLock::new();
    GATE.get_or_init(|| MultiSceneGate {
        active: std::sync::Mutex::new(0),
        cv: std::sync::Condvar::new(),
    })
}

pub fn effective_multiscene_concurrency_limit() -> usize {
    if let Some(explicit) = std::env::var("GW_MUSEAI_MAX_CONCURRENT_MULTISCENE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return explicit.min(64);
    }
    crate::providers::museai::threads::active_cleanup_account_pool()
        .map(|p| p.total_capacity())
        .filter(|&cap| cap > 0)
        .map(|cap| cap.clamp(2, 16))
        .unwrap_or(4)
}

pub fn active_multiscene_orchestrations() -> usize {
    *global_multiscene_gate()
        .active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn acquire_multiscene_permit(parent_job_id: &str) -> MultiScenePermit<'static> {
    let gate = global_multiscene_gate();
    let mut guard = gate
        .active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if *guard < effective_multiscene_concurrency_limit() {
            *guard += 1;
            return MultiScenePermit { gate };
        }
        let (next_guard, wait_res) = gate
            .cv
            .wait_timeout(guard, MULTISCENE_GATE_HEARTBEAT_WAIT)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard = next_guard;
        if wait_res.timed_out() {
            drop(guard);
            let _ = super::super::lifecycle::update_video_job(parent_job_id, "queued", None, None);
            guard = gate
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

fn media_direct_bypass_enabled() -> bool {
    !std::env::var("GW_MUSEAI_MEDIA_BYPASS_PROXY")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
}

fn download_clip_with_proxy(raw_url: &str, proxy: Option<&str>) -> Option<Vec<u8>> {
    use std::io::Read;
    let agent = crate::providers::museai::transport::ureq_agent_for_proxy_with_timeout(
        raw_url,
        proxy,
        std::time::Duration::from_secs(90),
    )
    .ok()?;
    let resp = agent.get(raw_url).call().ok()?;
    let mut reader = resp.into_body().into_reader().take(MAX_REMOTE_CLIP_BYTES);
    let mut bytes = Vec::new();
    if reader.read_to_end(&mut bytes).is_err() || bytes.len() < 1024 {
        return None;
    }
    Some(bytes)
}

pub(crate) fn try_cache_remote_clip(raw_url: &str, clip_job_id: &str, config: &Config) -> bool {
    if !raw_url.starts_with("https://") || !is_supported_video_url(raw_url) {
        return false;
    }
    let mut media_cfg = config.clone();
    let static_proxy_ok = crate::providers::museai::chat::apply_static_media_proxy(
        &mut media_cfg,
        ArtifactWait::Video,
    )
    .is_ok();
    let proxy = (static_proxy_ok && !media_cfg.museai_proxy_url.trim().is_empty())
        .then_some(media_cfg.museai_proxy_url.as_str());
    let bytes = if proxy.is_some() && media_direct_bypass_enabled() {
        download_clip_with_proxy(raw_url, None).or_else(|| download_clip_with_proxy(raw_url, proxy))
    } else {
        download_clip_with_proxy(raw_url, proxy)
    };
    bytes.is_some_and(|b| super::media::save_video_media(clip_job_id, &b).is_ok())
}

fn build_clip_attachments(
    scene: &SceneSpec,
    prev_frame_image_id: Option<&str>,
) -> Vec<VideoAttachment> {
    let mut attachments = Vec::with_capacity(
        (scene.attachments.len() + usize::from(prev_frame_image_id.is_some()))
            .min(MAX_ATTACHMENTS_PER_REQUEST),
    );
    if let Some(frame_id) = prev_frame_image_id {
        attachments.push(VideoAttachment::InternalImage {
            job_id: frame_id.to_string(),
            path: format!("/muse-ai/v1/images/{frame_id}/content"),
        });
    }
    for att in &scene.attachments {
        if attachments.len() >= MAX_ATTACHMENTS_PER_REQUEST {
            break;
        }
        attachments.push(att.clone());
    }
    attachments
}

fn build_clip_request_payload(
    clip_job_id: &str,
    req: &ValidatedVideoRequest,
    scene: &SceneSpec,
    attachments: &[VideoAttachment],
    has_continuity_frame: bool,
) -> io::Result<Vec<u8>> {
    let display_refs: Vec<String> = attachments
        .iter()
        .enumerate()
        .map(|(i, a)| match a {
            VideoAttachment::DataUri { .. } => format!("<attached image {}>", i + 1),
            _ => a.as_reference().to_string(),
        })
        .collect();

    let effective_prompt = if has_continuity_frame && scene.index > 1 {
        format!(
            "Continue seamlessly from the attached final frame of the previous scene (preserving character anatomy, posture, outfit, and props while immediately executing this new scene action and lighting progression without freezing on the prior pose or repeating previous dialogue): {}",
            scene.prompt
        )
    } else {
        scene.prompt.clone()
    };

    let mut full_prompt = build_video_prompt_with_attachments(
        &req.upstream_model,
        &effective_prompt,
        &req.aspect_ratio,
        scene.duration,
        &display_refs,
    );
    if let Some(ref neg) = req.negative_prompt {
        full_prompt.push_str(&format!(" Avoid: {neg}."));
    }

    let mut request_val = serde_json::json!({
        "model": "muse",
        "job_id": clip_job_id,
        "messages": [{"role": "user", "content": full_prompt}]
    });
    if !attachments.is_empty() {
        let items: Vec<serde_json::Value> = attachments
            .iter()
            .enumerate()
            .map(|(i, att)| build_attachment_item(i, att))
            .collect();
        request_val["attachment_items"] = serde_json::Value::Array(items);
    }
    serde_json::to_vec(&request_val).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn extract_continuity_frame<S: VideoStitcherPort>(
    stitcher: &S,
    clip_job_id: &str,
) -> Option<String> {
    let clip_path = video_media_path(clip_job_id);
    if !clip_path.is_file() {
        return None;
    }
    match stitcher.extract_last_frame_png(&clip_path) {
        Ok(png_bytes) => {
            let frame_id = format!("img-cont-{clip_job_id}");
            match crate::providers::museai::image::save_image_media(&frame_id, &png_bytes, "png") {
                Ok(_) => Some(frame_id),
                Err(e) => {
                    log_warn(&format!(
                        "Failed to save continuity frame {clip_job_id}: {e}"
                    ));
                    None
                }
            }
        }
        Err(e) => {
            log_warn(&format!(
                "Could not extract last frame from {clip_job_id} ({e}); continuing without frame handoff"
            ));
            None
        }
    }
}

fn log_warn(msg: &str) {
    crate::runtime::logger::log_message("WARN", "museai_video", msg);
}

fn save_manifest_best_effort(manifest: &MultiSceneManifest, context: &str) {
    if let Err(e) = save_scene_manifest(manifest) {
        log_warn(&format!(
            "Failed to persist scene manifest ({context}) for {}: {e}",
            manifest.parent_job_id
        ));
    }
}

fn classify_scene_error(e: &io::Error) -> (&'static str, Option<&'static str>) {
    if e.get_ref()
        .and_then(
            <dyn std::error::Error + Send + Sync>::downcast_ref::<
                crate::providers::museai::MuseApprovalRequired,
            >,
        )
        .is_some()
    {
        ("approval_required", Some("manual_required"))
    } else if matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof
    ) {
        ("submission_unknown", None)
    } else {
        ("failed", None)
    }
}

fn record_scene_failure(
    manifest: &mut MultiSceneManifest,
    idx: usize,
    parent_status: &str,
    approval_status: Option<&str>,
    thread_id: Option<&str>,
    err_msg: &str,
) {
    manifest.scenes[idx].status = "failed".to_string();
    manifest.scenes[idx].error = Some(err_msg.to_string());
    save_manifest_best_effort(manifest, "scene failure");
    if let Err(e) = super::super::lifecycle::update_video_job_with_error(
        &manifest.parent_job_id,
        parent_status,
        approval_status,
        thread_id,
        Some(err_msg),
    ) {
        log_warn(&format!(
            "Failed to mark multi-scene job {} as {parent_status}: {e}",
            manifest.parent_job_id
        ));
    }
}

fn persist_completed_parent_job(
    req: &ValidatedVideoRequest,
    video_url: &str,
    status: &str,
    media_validated: bool,
    thread_id: Option<String>,
) -> serde_json::Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    if media_validated {
        let _ = super::ffmpeg::cache_local_video_metadata(&video_media_path(&req.allocated_job_id));
    }

    let _guard = super::super::lifecycle::lock_video_job_stripe(&req.allocated_job_id);
    let existing = super::super::lifecycle::load_video_job_unlocked(&req.allocated_job_id).ok();
    let created_at = existing.as_ref().map(|e| e.created_at).unwrap_or(now);

    let mut record = super::super::lifecycle::VideoJobRecord {
        job_id: req.allocated_job_id.clone(),
        owner_id: "default-owner".to_string(),
        model: req.upstream_model.clone(),
        requested_model: req.requested_model.clone(),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        duration: req.duration,
        thread_id,
        created_at,
        last_activity_at: now,
        pinned: false,
        status: status.to_string(),
        media_validated,
        output_verified: media_validated,
        video_url: video_url.to_string(),
        revisions: Vec::new(),
        approval_status: None,
        approval_id: None,
        submission_key: req.submission_key.clone(),
        last_checked_at: Some(now),
        attachment_url: req.attachment_url.clone(),
        attachment_urls: req.attachment_urls.clone(),
        error: None,
    };

    if let Some(prev) = existing {
        record.pinned = prev.pinned;
        record.revisions = prev.revisions;
        record.approval_status = prev.approval_status;
        record.approval_id = prev.approval_id;
        record.submission_key = prev.submission_key;
    }

    if let Err(e) = super::super::lifecycle::save_video_job(&record) {
        log_warn(&format!(
            "Failed to persist multi-scene job {}: {e}",
            req.allocated_job_id
        ));
    }

    let mut out = serde_json::json!({
        "id": req.allocated_job_id,
        "object": "video.generation",
        "created": created_at,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": req.requested_model,
        "resolved_model": req.upstream_model,
        "model": req.upstream_model,
        "prompt": req.prompt,
        "requested_aspect_ratio": req.aspect_ratio,
        "requested_duration": req.duration,
        "status": status,
        "provider_status": "artifact_url_reported",
        "output_verified": media_validated,
        "media_validated": media_validated,
        "video_url": video_url
    });
    super::response::enrich_video_json_with_telegram_metadata(&record, &mut out);
    out
}

fn parse_clip_completion(
    completion: &str,
) -> Result<(String, Option<String>), (io::ErrorKind, String)> {
    let completion_json: serde_json::Value = serde_json::from_str(completion).map_err(|e| {
        (
            io::ErrorKind::InvalidData,
            format!("returned invalid completion JSON: {e}"),
        )
    })?;

    let content = completion_json
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("");

    let thread_id = completion_json
        .get("thread_id")
        .or_else(|| completion_json.get("session_id"))
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_string);

    let raw_video_url = extract_url_from_text(content);
    if raw_video_url.is_empty() {
        if crate::providers::museai::chat::is_muse_quota_or_rate_limit_text(content) {
            let r = crate::providers::museai::chat::summarize_muse_assistant_reason(content);
            let msg = if r.is_empty() {
                "Muse account quota or rate limit reached during video generation".to_string()
            } else {
                format!("Muse account quota or rate limit reached during video generation: {r}")
            };
            return Err((io::ErrorKind::WouldBlock, msg));
        }
        let reason = if crate::providers::museai::chat::explicit_video_refusal(content) {
            format!("Muse video generation was declined: {content}")
        } else {
            "Muse video generation completed without a supported public HTTPS artifact".to_string()
        };
        return Err((io::ErrorKind::Unsupported, reason));
    }

    Ok((raw_video_url, thread_id))
}

/// Executes a multi-scene video plan using the default FFmpeg infrastructure adapter.
pub fn execute_multi_scene_request<F>(
    req: ValidatedVideoRequest,
    plan: MultiScenePlan,
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    execute_multi_scene_with_stitcher(req, plan, config, &FfmpegStitcher, request_completion)
}

fn init_scene_manifest(parent_job_id: &str, plan: &MultiScenePlan) -> MultiSceneManifest {
    MultiSceneManifest {
        parent_job_id: parent_job_id.to_string(),
        total_scenes: plan.scenes.len(),
        completed_scenes: 0,
        current_scene: 1,
        continuity: plan.continuity,
        auto_expanded: plan.auto_expanded,
        stitched: false,
        actual_duration_secs: None,
        scenes: plan
            .scenes
            .iter()
            .map(|s| SceneProgressRecord {
                scene_index: s.index,
                title: s.title.clone(),
                clip_job_id: format!("{parent_job_id}-s{}", s.index),
                prompt: s.prompt.clone(),
                duration: s.duration,
                status: "pending".to_string(),
                video_url: String::new(),
                continuity_frame_id: None,
                error: None,
            })
            .collect(),
    }
}

fn touch_parent_job_processing(job_id: &str, last_thread_id: Option<&str>) {
    if let Err(e) =
        super::super::lifecycle::update_video_job(job_id, "processing", None, last_thread_id)
    {
        log_warn(&format!(
            "Failed to touch parent job {job_id} activity: {e}"
        ));
    }
}

fn is_non_retryable_scene_io_error(err: &io::Error) -> bool {
    let is_approval = err
        .get_ref()
        .and_then(
            <dyn std::error::Error + Send + Sync>::downcast_ref::<
                crate::providers::museai::MuseApprovalRequired,
            >,
        )
        .is_some();
    is_approval || err.kind() == io::ErrorKind::InvalidInput
}

fn execute_single_scene_attempt<F>(
    clip_payload: &[u8],
    config: &Config,
    request_completion: &F,
) -> Result<(String, Option<String>), (io::Error, bool)>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    let completion =
        request_completion(clip_payload, config, ArtifactWait::Video).map_err(|e| {
            let non_retryable = is_non_retryable_scene_io_error(&e);
            (e, non_retryable)
        })?;
    parse_clip_completion(&completion).map_err(|(kind, msg)| {
        let non_retryable = kind == io::ErrorKind::InvalidInput
            || crate::providers::museai::chat::is_content_policy_refusal(&msg);
        (io::Error::new(kind, msg), non_retryable)
    })
}

fn run_scene_with_retry<F>(
    clip_payload: &[u8],
    config: &Config,
    scene_index: usize,
    total_scenes: usize,
    request_completion: &F,
) -> io::Result<(String, Option<String>)>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    const MAX_SCENE_ATTEMPTS: usize = 2;
    let mut first_specific_err: Option<io::Error> = None;
    let mut last_err = io::Error::other("scene execution did not run");
    for attempt in 1..=MAX_SCENE_ATTEMPTS {
        match execute_single_scene_attempt(clip_payload, config, request_completion) {
            Ok(parsed) => return Ok(parsed),
            Err((err, non_retryable)) => {
                if err.to_string().to_ascii_lowercase().contains("cooldown") {
                    if let Some(root) = first_specific_err {
                        return Err(root);
                    }
                }
                if non_retryable || attempt == MAX_SCENE_ATTEMPTS {
                    last_err = err;
                    break;
                }
                first_specific_err = Some(err);
                log_warn(&format!(
                    "Scene {scene_index}/{total_scenes} attempt {attempt} failed transiently; retrying scene once"
                ));
            }
        }
    }
    Err(last_err)
}

fn format_scene_failure_once(scene_index: usize, total_scenes: usize, raw_err: &str) -> String {
    let prefix = format!("Scene {scene_index}/{total_scenes} failed: ");
    let mut body = raw_err.trim();
    while let Some(rest) = body.strip_prefix(&prefix) {
        body = rest.trim();
    }
    format!("{prefix}{body}")
}

fn fail_scene_and_notify_webhook(
    req: &ValidatedVideoRequest,
    manifest: &mut MultiSceneManifest,
    idx: usize,
    scene_index: usize,
    last_thread_id: Option<&str>,
    err: &io::Error,
) -> String {
    let err_msg = format_scene_failure_once(scene_index, manifest.total_scenes, &err.to_string());
    let (parent_status, approval_status) = classify_scene_error(err);
    record_scene_failure(
        manifest,
        idx,
        parent_status,
        approval_status,
        last_thread_id,
        &err_msg,
    );
    crate::providers::museai::webhook::dispatch_webhook_async(
        req.webhook.as_ref(),
        "video.failed",
        &req.allocated_job_id,
        serde_json::json!({
            "id": req.allocated_job_id,
            "object": "video.generation",
            "status": parent_status,
            "error_message": err_msg
        }),
    );
    err_msg
}

fn resolve_scene_clip_artifact(
    raw_video_url: String,
    clip_job_id: &str,
    config: &Config,
    local_clip_paths: &mut Vec<PathBuf>,
) -> (String, &'static str, bool) {
    let has_local_clip =
        has_video_media(clip_job_id) || try_cache_remote_clip(&raw_video_url, clip_job_id, config);
    if has_local_clip {
        local_clip_paths.push(video_media_path(clip_job_id));
        return (
            format!("/muse-ai/v1/videos/{clip_job_id}/content"),
            "completed",
            true,
        );
    }
    let clip_url = if is_vm_media_url(&raw_video_url) {
        format!("/muse-ai/v1/videos/{clip_job_id}/content")
    } else {
        raw_video_url
    };
    (clip_url, "artifact_reported", false)
}

fn finalize_stitched_or_fallback_video<S: VideoStitcherPort>(
    req: &ValidatedVideoRequest,
    stitcher: &S,
    manifest: &mut MultiSceneManifest,
    local_clip_paths: &[PathBuf],
    last_thread_id: Option<&str>,
) -> io::Result<(String, &'static str, bool)> {
    if local_clip_paths.len() != manifest.total_scenes {
        let fallback_url = manifest
            .scenes
            .first()
            .map(|s| s.video_url.clone())
            .unwrap_or_default();
        return Ok((fallback_url, "artifact_reported", false));
    }

    let output_path = video_media_path(&req.allocated_job_id);
    if let Err(stitch_err) =
        stitcher.stitch_clips(local_clip_paths, &output_path, Some(&req.aspect_ratio))
    {
        let err_msg = format!(
            "Failed to stitch {} scene clips: {stitch_err}",
            manifest.total_scenes
        );
        if let Err(e) = super::super::lifecycle::update_video_job_with_error(
            &req.allocated_job_id,
            "failed",
            None,
            last_thread_id,
            Some(&err_msg),
        ) {
            log_warn(&format!(
                "Failed to mark stitched failure for {}: {e}",
                req.allocated_job_id
            ));
        }
        return Err(io::Error::other(err_msg));
    }

    manifest.stitched = true;
    manifest.actual_duration_secs = stitcher.probe_duration_secs(&output_path);
    save_manifest_best_effort(manifest, "stitched");
    Ok((
        format!("/muse-ai/v1/videos/{}/content", req.allocated_job_id),
        "completed",
        true,
    ))
}

/// Executes a multi-scene video plan sequentially against an injected [`VideoStitcherPort`].
pub fn execute_multi_scene_with_stitcher<S, F>(
    req: ValidatedVideoRequest,
    plan: MultiScenePlan,
    config: &Config,
    stitcher: &S,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    S: VideoStitcherPort,
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    let total_scenes = plan.scenes.len();
    let mut manifest = init_scene_manifest(&req.allocated_job_id, &plan);
    save_manifest_best_effort(&manifest, "init");
    let _multiscene_permit = acquire_multiscene_permit(&req.allocated_job_id);

    let mut local_clip_paths: Vec<PathBuf> = Vec::with_capacity(total_scenes);
    let mut prev_frame_image_id: Option<String> = None;
    let mut last_thread_id: Option<String> = None;

    for (idx, scene) in plan.scenes.iter().enumerate() {
        let clip_job_id = manifest.scenes[idx].clip_job_id.clone();
        manifest.current_scene = scene.index;
        manifest.scenes[idx].status = "generating".to_string();

        let used_continuity = plan
            .continuity
            .then_some(prev_frame_image_id.as_deref())
            .flatten();
        if let Some(frame_id) = used_continuity {
            manifest.scenes[idx].continuity_frame_id = Some(frame_id.to_string());
        }
        save_manifest_best_effort(&manifest, "scene start");
        touch_parent_job_processing(&req.allocated_job_id, last_thread_id.as_deref());

        let clip_attachments = build_clip_attachments(scene, used_continuity);
        let clip_payload = build_clip_request_payload(
            &clip_job_id,
            &req,
            scene,
            &clip_attachments,
            used_continuity.is_some(),
        )?;

        let (raw_video_url, tid) = match run_scene_with_retry(
            &clip_payload,
            config,
            scene.index,
            total_scenes,
            &request_completion,
        ) {
            Ok(parsed) => parsed,
            Err(e) => {
                let formatted = fail_scene_and_notify_webhook(
                    &req,
                    &mut manifest,
                    idx,
                    scene.index,
                    last_thread_id.as_deref(),
                    &e,
                );
                if e.get_ref()
                    .and_then(
                        <dyn std::error::Error + Send + Sync>::downcast_ref::<
                            crate::providers::museai::MuseApprovalRequired,
                        >,
                    )
                    .is_some()
                {
                    return Err(e);
                }
                return Err(io::Error::new(e.kind(), formatted));
            }
        };
        if tid.is_some() {
            last_thread_id = tid;
        }

        let (clip_url, clip_status, has_local_clip) =
            resolve_scene_clip_artifact(raw_video_url, &clip_job_id, config, &mut local_clip_paths);

        manifest.scenes[idx].video_url = clip_url;
        manifest.scenes[idx].status = clip_status.to_string();
        manifest.completed_scenes += 1;
        save_manifest_best_effort(&manifest, "scene complete");

        prev_frame_image_id = (idx + 1 < total_scenes && plan.continuity && has_local_clip)
            .then(|| extract_continuity_frame(stitcher, &clip_job_id))
            .flatten();
    }

    let (final_video_url, final_status, media_validated) = finalize_stitched_or_fallback_video(
        &req,
        stitcher,
        &mut manifest,
        &local_clip_paths,
        last_thread_id.as_deref(),
    )?;

    let mut response = persist_completed_parent_job(
        &req,
        &final_video_url,
        final_status,
        media_validated,
        last_thread_id,
    );
    enrich_video_response_with_scenes(&req.allocated_job_id, &mut response);
    crate::providers::museai::webhook::dispatch_webhook_async(
        req.webhook.as_ref(),
        "video.completed",
        &req.allocated_job_id,
        response.clone(),
    );
    Ok(response)
}
