//! Post-probe automatic I2V continuation fallback for Muse Video 2 single-clip requests.
//!
//! When a `11..=30s` single-clip request runs on a pooled account that has not yet received
//! Meta's gradual Muse Video 2 rollout (returning e.g. a `10s` MP4 instead of `30s`), this
//! helper extracts the final frame of Clip 1, renders seamless I2V continuation clip(s), and
//! stitches them atomically into `local_path` so the caller always receives the full duration.

use super::attachment::VideoAttachment;
use super::ffmpeg::{
    extract_last_frame_png, probe_video_duration_secs, stitch_video_clips_with_aspect,
};
use super::media::{has_video_media, video_media_path};
use super::multi_scene::try_cache_remote_clip;
use super::request::{build_attachment_item, ValidatedVideoRequest};
use super::scenes::{split_duration_into_clips, MAX_SINGLE_CLIP_SECS};
use super::url::{build_video_prompt_with_attachments, extract_url_from_text, is_vm_media_url};
use crate::config::Config;
use crate::providers::museai::media::ArtifactWait;
use crate::providers::museai::memory::{compile_scene_prompt_with_memory, VideoMemoryRecord};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Extends `local_path` via I2V continuation if an `11..=30s` single-clip returned a shorter MP4.
pub(super) fn maybe_extend_short_single_clip<F>(
    req: &ValidatedVideoRequest,
    local_path: &Path,
    base_mem: Option<&VideoMemoryRecord>,
    config: &Config,
    request_completion: &F,
) where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    if req.duration <= MAX_SINGLE_CLIP_SECS || !local_path.is_file() {
        return;
    }
    let Some(actual_secs) = probe_video_duration_secs(local_path) else {
        return;
    };
    if actual_secs + 3.0 >= req.duration as f64 {
        return;
    }

    let covered = (actual_secs.round().max(1.0) as u64).min(req.duration);
    let deficit = req.duration.saturating_sub(covered);
    if deficit == 0 {
        return;
    }

    let chunks = split_duration_into_clips(deficit);
    let total_parts = chunks.len() + 1;
    let first_part_path = local_path.with_file_name(format!("{}-part1.mp4", req.allocated_job_id));
    if fs::copy(local_path, &first_part_path).is_err() {
        return;
    }

    let mut all_paths: Vec<PathBuf> = vec![first_part_path.clone()];
    let mut temp_frame_ids: Vec<String> = Vec::new();
    let mut temp_clip_ids: Vec<String> = Vec::new();
    let mut prev_clip_path = first_part_path.clone();

    for (offset, clip_dur) in chunks.into_iter().enumerate() {
        let part_num = offset + 2;
        let Ok(png_bytes) = extract_last_frame_png(&prev_clip_path) else {
            break;
        };
        let frame_id = format!("img-cont-{}-p{}", req.allocated_job_id, part_num);
        if crate::providers::museai::image::save_image_media(&frame_id, &png_bytes, "png").is_err()
        {
            break;
        }
        temp_frame_ids.push(frame_id.clone());

        let att = VideoAttachment::InternalImage {
            job_id: frame_id.clone(),
            path: format!("/muse-ai/v1/images/{frame_id}/content"),
        };
        let compiled =
            compile_scene_prompt_with_memory(&req.prompt, part_num, total_parts, true, base_mem);
        let mut full_prompt = build_video_prompt_with_attachments(
            &req.upstream_model,
            &compiled,
            &req.aspect_ratio,
            clip_dur,
            &[att.as_reference().to_string()],
        );
        if let Some(ref neg) = req.negative_prompt {
            full_prompt.push_str(&format!(" Avoid: {neg}."));
        }

        let cont_job_id = format!("{}-v2cont-{}", req.allocated_job_id, part_num);
        let payload = serde_json::json!({
            "model": "muse",
            "job_id": cont_job_id,
            "duration": clip_dur,
            "scene_index": part_num,
            "attachment_items": [build_attachment_item(0, &att)],
            "messages": [{"role": "user", "content": full_prompt}]
        });
        let Ok(payload_bytes) = serde_json::to_vec(&payload) else {
            break;
        };
        let Ok(resp_str) = request_completion(&payload_bytes, config, ArtifactWait::Video) else {
            break;
        };
        let Ok(resp_json) = serde_json::from_str::<serde_json::Value>(&resp_str) else {
            break;
        };
        let content = resp_json
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        let raw_url = extract_url_from_text(content);
        if raw_url.is_empty() {
            break;
        }
        let is_vm = is_vm_media_url(&raw_url);
        let have_local = if is_vm {
            has_video_media(&cont_job_id)
        } else {
            has_video_media(&cont_job_id) || try_cache_remote_clip(&raw_url, &cont_job_id, config)
        };
        if !have_local {
            break;
        }
        let cont_path = video_media_path(&cont_job_id);
        temp_clip_ids.push(cont_job_id);
        prev_clip_path = cont_path.clone();
        all_paths.push(cont_path);
    }

    if all_paths.len() > 1 {
        let _ = stitch_video_clips_with_aspect(&all_paths, local_path, Some(&req.aspect_ratio));
    }

    let _ = fs::remove_file(&first_part_path);
    for cid in temp_clip_ids {
        let _ = fs::remove_file(video_media_path(&cid));
    }
    for fid in temp_frame_ids {
        if let Some((img_path, _)) = crate::providers::museai::image::find_image_media(&fid) {
            let _ = fs::remove_file(img_path);
        }
    }
}
