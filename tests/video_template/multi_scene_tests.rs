//! Unit and integration tests for 1-minute (up to 60s) multi-scene Muse video generation,
//! last-frame visual continuity, and FFmpeg MP4 stitching.

use super::common::*;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use toolcase_gateway::museai::video::{
    create_video_with_completion, extract_last_frame_png, parse_and_validate_video_request,
    probe_video_duration_secs, split_duration_into_clips, stitch_video_clips, video_media_path,
};

fn generate_synthetic_mp4(dest: &Path, color: &str, duration_secs: &str) {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).expect("create media parent dir");
    }
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:s=160x120:d={duration_secs}:r=15"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(dest)
        .status()
        .expect("ffmpeg must be available to generate test MP4 fixture");
    assert!(status.success(), "ffmpeg failed to create synthetic MP4");
}

#[test]
fn test_split_duration_into_clips_respects_10s_muse_limit() {
    assert_eq!(split_duration_into_clips(60), vec![10, 10, 10, 10, 10, 10]);
    assert_eq!(split_duration_into_clips(30), vec![10, 10, 10]);
    assert_eq!(split_duration_into_clips(25), vec![10, 10, 5]);
    assert_eq!(split_duration_into_clips(15), vec![10, 5]);
    assert_eq!(split_duration_into_clips(10), vec![10]);
}

#[test]
fn test_multi_scene_request_validation_rejects_invalid_inputs() {
    // Empty scenes array
    let err = parse_and_validate_video_request(br#"{"prompt":"fox baker","scenes":[]}"#)
        .expect_err("empty scenes must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    // More than 6 scenes (exceeds 60s / 6-scene cap)
    let seven_scenes: Vec<_> = (1..=7)
        .map(|i| serde_json::json!({"prompt": format!("scene {i}"), "duration": 5}))
        .collect();
    let payload = serde_json::json!({"scenes": seven_scenes});
    let err = parse_and_validate_video_request(&serde_json::to_vec(&payload).unwrap())
        .expect_err("more than 6 scenes must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    // Individual scene > 10s
    let over_10s = serde_json::json!({
        "scenes": [
            {"prompt": "scene 1", "duration": 15},
            {"prompt": "scene 2", "duration": 10}
        ]
    });
    let err = parse_and_validate_video_request(&serde_json::to_vec(&over_10s).unwrap())
        .expect_err("scene duration > 10s must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("10 seconds"));

    // Scene with SSRF attachment
    let ssrf_scene = serde_json::json!({
        "scenes": [
            {"prompt": "scene 1", "duration": 10},
            {"prompt": "scene 2", "duration": 10, "image": "http://127.0.0.1/secret.png"}
        ]
    });
    let err = parse_and_validate_video_request(&serde_json::to_vec(&ssrf_scene).unwrap())
        .expect_err("scene with loopback SSRF attachment must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn test_ffmpeg_extract_last_frame_and_stitch_6_clips_end_to_end() {
    let tmp_dir = std::env::temp_dir().join(format!("muse-stitch-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let colors = ["red", "green", "blue", "yellow", "cyan", "magenta"];
    let mut clips = Vec::new();
    for (idx, color) in colors.iter().enumerate() {
        let clip_path = tmp_dir.join(format!("clip_{idx}.mp4"));
        generate_synthetic_mp4(&clip_path, color, "1");
        clips.push(clip_path);
    }

    let png_bytes = extract_last_frame_png(&clips[0]).expect("extract last frame PNG");
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let out_path = tmp_dir.join("stitched_60s_sim.mp4");
    stitch_video_clips(&clips, &out_path).expect("stitch 6 clips into 1 MP4");
    assert!(out_path.is_file());

    let dur = probe_video_duration_secs(&out_path).expect("probe stitched duration");
    assert!(
        (5.0..=7.5).contains(&dur),
        "expected ~6.0s stitched duration, got {dur}s"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_create_video_1min_explicit_6_scenes_with_continuity_and_stitching() {
    let job_id = format!("video-1min-{}", uuid::Uuid::new_v4());
    let scenes: Vec<_> = (1..=6)
        .map(|i| {
            serde_json::json!({
                "title": format!("Turn {i}: Beat {i}"),
                "prompt": format!("Fox baker scene beat {i} in sunlit bakery"),
                "duration": 10
            })
        })
        .collect();

    let req_payload = serde_json::json!({
        "id": job_id,
        "model": "muse-video",
        "aspect_ratio": "9:16",
        "continuity": true,
        "scenes": scenes
    });

    let seen_requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_requests);
    let colors = ["red", "green", "blue", "yellow", "cyan", "magenta"];

    let result = toolcase_gateway::museai::video::create_video_with_completion(
        &serde_json::to_vec(&req_payload).unwrap(),
        &test_config(),
        move |req_bytes, _cfg, _wait| {
            let val: serde_json::Value = serde_json::from_slice(req_bytes).unwrap();
            let clip_id = val["job_id"].as_str().unwrap().to_string();
            let mut guard = seen_clone.lock().unwrap();
            let idx = guard.len();
            guard.push(val);
            drop(guard);

            let clip_path = video_media_path(&clip_id);
            generate_synthetic_mp4(&clip_path, colors[idx % colors.len()], "1");

            Ok(serde_json::json!({
                "thread_id": format!("thread-scene-{}", idx + 1),
                "choices": [{
                    "message": {
                        "content": format!("Ready: sandbox:///workspace/out/{clip_id}.mp4")
                    }
                }]
            })
            .to_string())
        },
    )
    .expect("6-scene 1-minute video generation must succeed");

    assert_eq!(result["id"], job_id);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["requested_duration"], 60);
    assert_eq!(result["total_scenes"], 6);
    assert_eq!(result["completed_scenes"], 6);
    assert_eq!(result["continuity"], true);
    assert_eq!(result["stitched"], true);
    assert_eq!(result["media_validated"], true);
    assert_eq!(
        result["video_url"],
        format!("/muse-ai/v1/videos/{job_id}/content")
    );
    assert!(result["actual_duration_secs"].as_f64().unwrap_or(0.0) >= 5.0);

    // Verify scenes 2..6 received continuity last-frame attachments from previous scene
    // AND every scene prompt explicitly carries the requested aspect ratio.
    let recorded = seen_requests.lock().unwrap();
    assert_eq!(recorded.len(), 6);
    assert!(recorded[0].get("attachment_items").is_none());
    assert!(recorded[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("vertical portrait aspect ratio 9:16"));
    for (idx, req_val) in recorded.iter().enumerate().skip(1) {
        let items = req_val["attachment_items"]
            .as_array()
            .expect("follow-up scene must carry continuity frame attachment");
        assert_eq!(items.len(), 1);
        let frame_job_id = items[0]["internal_job_id"].as_str().unwrap();
        assert!(
            frame_job_id.starts_with("img-cont-"),
            "scene {} expected continuity frame id, got {frame_job_id}",
            idx + 1
        );
        let msg = req_val["messages"][0]["content"].as_str().unwrap();
        assert!(msg.contains("Continue seamlessly from the attached final frame"));
        assert!(msg.contains("vertical portrait aspect ratio 9:16"));
    }

    // Verify stitched output MP4 matches requested 9:16 aspect ratio (720x1280) even from 4:3 inputs
    let stitched_probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(video_media_path(&job_id))
        .output()
        .expect("ffprobe must run");
    assert_eq!(
        String::from_utf8_lossy(&stitched_probe.stdout).trim(),
        "720,1280"
    );

    // Verify GET status route exposes all 6 scenes and stitched status
    let (get_status, get_body) = request_route_json(
        "GET",
        &format!("/muse-ai/v1/videos/{job_id}"),
        "",
        test_config(),
    );
    assert_eq!(get_status, 200);
    assert_eq!(get_body["status"], "completed");
    assert_eq!(get_body["stitched"], true);
    assert_eq!(get_body["total_scenes"], 6);
    assert_eq!(get_body["scenes"].as_array().unwrap().len(), 6);

    // Verify GET content route streams the stitched MP4
    let (content_status, content_headers, content_bytes) = request_route_raw(
        "GET",
        &format!("/muse-ai/v1/videos/{job_id}/content"),
        &[],
        &[],
        test_config(),
    );
    assert_eq!(content_status, 200);
    assert_eq!(
        toolcase_gateway::http::header_value(&content_headers, "content-type"),
        Some("video/mp4")
    );
    assert!(content_bytes.len() > 1000, "stitched MP4 must be non-empty");
}

#[test]
fn test_create_video_duration_60_auto_expands_into_6_scenes() {
    let job_id = format!("video-auto60-{}", uuid::Uuid::new_v4());
    let req_payload = serde_json::json!({
        "id": job_id,
        "prompt": "A tiny robot exploring a glowing neon ramen shop at midnight",
        "model": "muse-video",
        "aspect_ratio": "16:9",
        "duration": 60
    });

    let call_count = Arc::new(AtomicUsize::new(0));
    let call_clone = Arc::clone(&call_count);

    let result = create_video_with_completion(
        &serde_json::to_vec(&req_payload).unwrap(),
        &test_config(),
        move |req_bytes, _cfg, _wait| {
            let val: serde_json::Value = serde_json::from_slice(req_bytes).unwrap();
            let clip_id = val["job_id"].as_str().unwrap().to_string();
            let n = call_clone.fetch_add(1, Ordering::SeqCst);
            let clip_path = video_media_path(&clip_id);
            generate_synthetic_mp4(&clip_path, if n % 2 == 0 { "blue" } else { "green" }, "1");
            Ok(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": format!("Done: sandbox:///workspace/{clip_id}.mp4")
                    }
                }]
            })
            .to_string())
        },
    )
    .expect("auto-expanded 60s video must succeed");

    assert_eq!(call_count.load(Ordering::SeqCst), 6);
    assert_eq!(result["auto_expanded"], true);
    assert_eq!(result["total_scenes"], 6);
    assert_eq!(result["completed_scenes"], 6);
    assert_eq!(result["stitched"], true);
    assert_eq!(result["status"], "completed");
}

#[test]
fn test_multi_scene_failure_mid_sequence_marks_parent_failed() {
    let job_id = format!("video-failmid-{}", uuid::Uuid::new_v4());
    let req_payload = serde_json::json!({
        "id": job_id,
        "model": "muse-video",
        "aspect_ratio": "9:16",
        "scenes": [
            {"prompt": "scene one", "duration": 10},
            {"prompt": "scene two", "duration": 10},
            {"prompt": "scene three", "duration": 10}
        ]
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);

    let err = create_video_with_completion(
        &serde_json::to_vec(&req_payload).unwrap(),
        &test_config(),
        move |_req, _cfg, _wait| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(serde_json::json!({
                    "choices": [{"message": {"content": "https://muse.ai/files/clip1.mp4"}}]
                })
                .to_string())
            } else {
                Err(std::io::Error::other("upstream timeout on scene 2"))
            }
        },
    )
    .expect_err("mid-sequence failure must propagate error");
    assert!(err.to_string().contains("upstream timeout on scene 2"));

    let (status, body) = request_route_json(
        "GET",
        &format!("/muse-ai/v1/videos/{job_id}"),
        "",
        test_config(),
    );
    assert_eq!(status, 200);
    assert_eq!(body["status"], "failed");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Scene 2/3 failed"));
    let scenes = body["scenes"].as_array().unwrap();
    assert_eq!(scenes[0]["status"], "artifact_reported");
    assert_eq!(scenes[1]["status"], "failed");
    assert_eq!(scenes[2]["status"], "pending");
}

#[test]
fn test_multi_scene_remote_only_urls_gracefully_reports_artifacts() {
    let job_id = format!("video-remote-{}", uuid::Uuid::new_v4());
    let req_payload = serde_json::json!({
        "id": job_id,
        "model": "muse-video",
        "aspect_ratio": "16:9",
        "scenes": [
            {"prompt": "scene one", "duration": 10},
            {"prompt": "scene two", "duration": 10}
        ]
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);

    let result = create_video_with_completion(
        &serde_json::to_vec(&req_payload).unwrap(),
        &test_config(),
        move |_req, _cfg, _wait| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(serde_json::json!({
                "choices": [{"message": {"content": format!("https://muse.ai/files/scene_{n}.mp4")}}]
            })
            .to_string())
        },
    )
    .expect("remote-only multi-scene must report artifacts");

    assert_eq!(result["status"], "artifact_reported");
    assert_eq!(result["stitched"], false);
    assert_eq!(result["total_scenes"], 2);
    assert_eq!(result["completed_scenes"], 2);
    let scenes = result["scenes"].as_array().unwrap();
    assert_eq!(scenes[0]["video_url"], "https://muse.ai/files/scene_1.mp4");
    assert_eq!(scenes[1]["video_url"], "https://muse.ai/files/scene_2.mp4");
}

#[test]
fn test_video_template_html_supports_1min_multi_scene_studio_controls() {
    let html = include_str!("../../assets/video-template.html");
    assert!(html.contains("<option value=\"60\">60s (1 min"));
    assert!(html.contains("id=\"btn-preset-1min\""));
    assert!(html.contains("id=\"gen-mode\""));
    assert!(html.contains("id=\"continuity-toggle\""));
    assert!(html.contains("id=\"scene-progress\""));
    assert!(html.contains("function collectPopulatedScenes()"));
    assert!(html.contains("function renderSceneProgress(d)"));
    assert!(html.contains("body.scenes = multiScenes;"));
}

#[test]
fn test_tg_bot_muse_video_and_image_api_contract_with_negative_prompt() {
    // 1. Video request matching tg-bot MuseGenGatewayClient.generate_video payload
    let vid_payload = serde_json::json!({
        "prompt": "A fox baker kneading dough at sunrise",
        "aspect_ratio": "9:16",
        "duration": 60,
        "async": true,
        "model": "muse-video",
        "image_url": "https://cdn.example.com/ref1.png",
        "image_urls": ["https://cdn.example.com/ref1.png"],
        "negative_prompt": "blurry, watermark, low quality"
    });
    let parsed_vid = parse_and_validate_video_request(&serde_json::to_vec(&vid_payload).unwrap())
        .expect("tg-bot video payload must validate cleanly");
    assert_eq!(parsed_vid.duration, 60);
    assert_eq!(
        parsed_vid.negative_prompt.as_deref(),
        Some("blurry, watermark, low quality")
    );
    let plan = parsed_vid
        .multi_scene
        .as_ref()
        .expect("60s tg-bot video must auto-expand into 6x10s scenes");
    assert_eq!(plan.scenes.len(), 6);
    assert!(plan.scenes.iter().all(|s| s.duration == 10));
    assert_eq!(plan.scenes[0].attachment_urls.len(), 1);

    // 2. Image request matching tg-bot MuseGenGatewayClient.generate_image payload
    let img_payload = serde_json::json!({
        "prompt": "Warm studio product shot of artisan bread",
        "aspect_ratio": "1:1",
        "async": true,
        "model": "muse-image",
        "image_url": "https://cdn.example.com/ref1.png",
        "image_urls": ["https://cdn.example.com/ref1.png"],
        "negative_prompt": "text overlay, distorted hands"
    });
    let parsed_img = toolcase_gateway::museai::image::parse_and_validate_image_request(
        &serde_json::to_vec(&img_payload).unwrap(),
    )
    .expect("tg-bot image payload must validate cleanly");
    let img_req_json: serde_json::Value = serde_json::from_slice(&parsed_img.request_json).unwrap();
    let img_prompt = img_req_json["messages"][0]["content"].as_str().unwrap();
    assert!(img_prompt.contains("Avoid: text overlay, distorted hands."));
}
