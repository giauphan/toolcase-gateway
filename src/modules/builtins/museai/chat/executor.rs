use super::media_sync::{
    await_media_artifact, cache_vm_media, handle_thread_cleanup, touch_inflight_media_job_activity,
    MediaKind, ThreadCleanupContext,
};
use super::{
    build_muse_chat_request_with_items, debug_log, explicit_video_refusal,
    extract_attachment_items, is_content_policy_refusal, is_muse_quota_or_rate_limit_text,
    is_muse_video_region_unsupported_text, summarize_muse_assistant_reason, MuseChatStream,
};
use crate::config::Config;
use crate::providers::museai::media::ArtifactWait;
use crate::providers::museai::noise::{MuseNoiseSession, NOISE_PATTERN_XX};
use crate::providers::museai::protocol::{Header, ServiceFrameKind, SERVICE_DAEMON};
use crate::providers::museai::session::{build_museai_ws_url, effective_ws_notary_token};
use crate::providers::museai::transport::MuseWebSocket;
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub fn request_museai_chat_completion(
    request_body: &[u8],
    config: &Config,
    artifact_wait: ArtifactWait,
) -> io::Result<String> {
    super::pool_dispatch::request_museai_chat_completion_with_pool(
        request_body,
        config,
        artifact_wait,
        None,
    )
}

/// Classifies an encrypted CVM `ServiceFrameKind::Reset` frame (`code`, `reason`) into a typed
/// [`io::Error`] so pooled account failover rotates cleanly instead of aborting media jobs.
pub fn classify_chat_stream_reset(code: u32, reason: &str) -> io::Error {
    let summary = summarize_muse_assistant_reason(reason);
    let message = if summary.is_empty() {
        format!("Muse chat reset code={code}")
    } else {
        format!("Muse chat reset code={code}: {summary}")
    };
    let kind = if is_muse_video_region_unsupported_text(reason) {
        io::ErrorKind::Unsupported
    } else if is_muse_quota_or_rate_limit_text(reason) {
        io::ErrorKind::WouldBlock
    } else {
        io::ErrorKind::ConnectionReset
    };
    io::Error::new(kind, message)
}

fn init_noise_session(
    config: &Config,
    base_origin: &str,
) -> io::Result<(MuseWebSocket, MuseNoiseSession)> {
    let req_id = Uuid::new_v4().to_string();
    let ws_url = build_museai_ws_url(config, &req_id)?;

    crate::runtime::logger::log_message(
        "INFO",
        "museai_chat",
        &format!("Connecting to Muse CVM WebSocket (origin: {base_origin})"),
    );

    let proxy_opt =
        (!config.museai_proxy_url.trim().is_empty()).then_some(config.museai_proxy_url.as_str());
    let mut socket =
        MuseWebSocket::connect_with_proxy(&ws_url, base_origin, &config.museai_cookie, proxy_opt)?;
    let mut session = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None)
        .map_err(|e| io::Error::other(format!("Noise initiator error: {e}")))?;

    let notary_for_handshake = effective_ws_notary_token(config);
    session
        .perform_client_handshake(&mut socket, notary_for_handshake)
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("401")
                || msg.contains("403")
                || msg.to_ascii_lowercase().contains("unauthorized")
            {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Noise handshake authentication rejected: cookie or session token expired ({e})"),
                )
            } else {
                io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    format!("Noise handshake error: {e}"),
                )
            }
        })?;

    Ok((socket, session))
}

fn drive_chat_stream(
    socket: &mut MuseWebSocket,
    session: &mut MuseNoiseSession,
    mut stream: MuseChatStream,
    config: &Config,
    headers: &[Header],
    initial_stream_id: u64,
) -> io::Result<(String, String, u64)> {
    let mut active_stream_id: u64 = initial_stream_id;
    for _ in 0..10_000 {
        let frame = socket.read_encrypted_service_frame(session)?;
        if frame.stream_id != active_stream_id {
            if frame.stream_id < active_stream_id {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Unexpected Muse response stream: got {}, expected {}",
                    frame.stream_id, active_stream_id
                ),
            ));
        }
        let (bytes, ended) = match frame.kind {
            ServiceFrameKind::Response {
                status,
                body,
                end_body,
                ..
            } => {
                debug_log(&format!("Chat response HTTP status={status}"));
                if !(200..300).contains(&status) {
                    let body_snippet =
                        summarize_muse_assistant_reason(&String::from_utf8_lossy(&body));
                    if status == 403 && is_muse_video_region_unsupported_text(&body_snippet) {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!("Muse video region blocked (HTTP 403): {body_snippet}"),
                        ));
                    }
                    if status == 401 || status == 403 {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("Muse chat stream authentication failed (HTTP {status}): cookie or session token expired"),
                        ));
                    }
                    if status == 412 {
                        let suffix = if body_snippet.is_empty() {
                            String::new()
                        } else {
                            format!(": {body_snippet}")
                        };
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!("Muse chat returned HTTP 412 (account token quota exhausted){suffix}"),
                        ));
                    }
                    if status == 429 {
                        let suffix = if body_snippet.is_empty() {
                            String::new()
                        } else {
                            format!(": {body_snippet}")
                        };
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!("Muse chat returned HTTP 429 (account rate limit or quota exceeded){suffix}"),
                        ));
                    }
                    return Err(io::Error::other(format!(
                        "Muse chat returned HTTP {status}"
                    )));
                }
                (body, end_body)
            }
            ServiceFrameKind::BodyChunk { data, end_body } => (data, end_body),
            ServiceFrameKind::Reset { code, reason } => {
                return Err(classify_chat_stream_reset(code, &reason));
            }
        };
        stream.push(&bytes, ended)?;
        if ended && active_stream_id == initial_stream_id && !stream.completed {
            let session_id = stream.session_id.clone().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Muse chat acknowledgement missing",
                )
            })?;
            if std::env::var("MUSE_LIVE_TEST").ok().as_deref() == Some("1") {
                crate::test_helpers::save_live_owned_session(&session_id)?;
            }

            attach_scoped_approval_handler(&mut stream, config, &session_id);

            let subscription = serde_json::json!({
                "session_id": session_id,
                "after_stream_seq": 0,
                "after_chat_event_seq": 0,
                "capabilities": ["chat_cancel", "delta_stream"]
            });
            active_stream_id += 1;
            socket.send_encrypted_service_request(
                session,
                SERVICE_DAEMON,
                active_stream_id,
                "POST",
                "/chat/subscribe",
                headers,
                subscription.to_string().as_bytes(),
            )?;
            continue;
        }
        if stream.completed || ended {
            break;
        }
    }
    let (thread_id, full_assistant_text) = stream.finish()?;
    Ok((thread_id, full_assistant_text, active_stream_id))
}

pub(super) fn attach_scoped_approval_handler(
    stream: &mut MuseChatStream,
    config: &Config,
    session_id: &str,
) {
    if config.muse_approval.mode == crate::config::MuseApprovalMode::ScopedAuto {
        let mut coordinator =
            crate::providers::museai::approval::ApprovalCoordinator::new(config, session_id);
        stream.approval_handler = Some(Box::new(move |_sid, record| {
            match coordinator.handle_approval_snapshot(record) {
                Ok(crate::providers::museai::approval::CoordinateResult::Approved { .. }) => {
                    Ok(true)
                }
                Ok(crate::providers::museai::approval::CoordinateResult::ManualRequired {
                    reason,
                    ..
                }) => Err(io::Error::other(reason)),
                Err(e) => Err(e),
            }
        }));
    }
}

fn verify_media_artifact_or_failover_error(
    artifact_wait: ArtifactWait,
    video_url: Option<&str>,
    image_url: Option<&str>,
    full_assistant_text: &str,
    is_pooled_account: bool,
) -> io::Result<()> {
    let (missing, kind_label, cap_refusal) = match artifact_wait {
        ArtifactWait::Video => (
            video_url.is_none(),
            "video",
            explicit_video_refusal(full_assistant_text),
        ),
        ArtifactWait::Image => (
            image_url.is_none(),
            "image",
            crate::providers::museai::image::explicit_image_refusal(full_assistant_text),
        ),
        ArtifactWait::None => return Ok(()),
    };
    if !missing {
        return Ok(());
    }

    let reason = summarize_muse_assistant_reason(full_assistant_text);
    if artifact_wait == ArtifactWait::Video
        && is_muse_video_region_unsupported_text(full_assistant_text)
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Muse video region blocked: {reason}"),
        ));
    }

    if is_muse_quota_or_rate_limit_text(full_assistant_text) {
        let detail = if reason.is_empty() {
            format!("Muse account quota or rate limit reached during {kind_label} generation")
        } else {
            format!(
                "Muse account quota or rate limit reached during {kind_label} generation: {reason}"
            )
        };
        return Err(io::Error::new(io::ErrorKind::WouldBlock, detail));
    }

    if is_pooled_account && !is_content_policy_refusal(full_assistant_text) {
        let detail = if cap_refusal && !reason.is_empty() {
            format!("Muse {kind_label} generation unavailable on this account: {reason}")
        } else if !reason.is_empty() {
            format!(
                "Muse {kind_label} generation completed without a supported public HTTPS artifact ({reason})"
            )
        } else {
            format!(
                "Muse {kind_label} generation completed without a supported public HTTPS artifact"
            )
        };
        return Err(io::Error::new(io::ErrorKind::Unsupported, detail));
    }

    Ok(())
}

pub(super) fn execute_museai_chat_attempt(
    request_body: &[u8],
    prompt: &str,
    existing_thread_id: Option<String>,
    job_id_hint: Option<&str>,
    config: &Config,
    artifact_wait: ArtifactWait,
    account_id: Option<&str>,
) -> io::Result<String> {
    touch_inflight_media_job_activity(job_id_hint, artifact_wait);

    let base_url = if config.museai_base_url.is_empty() {
        "https://muse.ai"
    } else {
        config.museai_base_url.as_str()
    };
    let base_origin = base_url.trim_end_matches('/');

    let (mut socket, mut session) = init_noise_session(config, base_origin)?;

    let raw_att_items = extract_attachment_items(request_body);
    let mut next_stream_id = 1;

    let proxy_opt =
        (!config.museai_proxy_url.trim().is_empty()).then_some(config.museai_proxy_url.as_str());
    let attempt_nonce = uuid::Uuid::new_v4().simple().to_string();
    let hint_prefix: String = job_id_hint
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("turn")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(55)
        .collect();
    let safe_prefix = if hint_prefix.is_empty() {
        "turn"
    } else {
        hint_prefix.as_str()
    };
    let attempt_scope = format!("{safe_prefix}-{}", &attempt_nonce[..8]);
    let prepared_items = if let Some(ref items) = raw_att_items {
        crate::providers::museai::video::upload_attachments_to_vm_workspace_scoped(
            &mut socket,
            &mut session,
            items,
            &mut next_stream_id,
            proxy_opt,
            Some(&attempt_scope),
        )
    } else {
        Vec::new()
    };

    let stream_id = next_stream_id;
    let headers = crate::providers::museai::protocol::standard_hatch_headers("text/event-stream");

    let chat_payload = build_muse_chat_request_with_items(
        prompt,
        existing_thread_id.as_deref(),
        if prepared_items.is_empty() {
            None
        } else {
            Some(&prepared_items)
        },
    );
    let payload_bytes = serde_json::to_vec(&chat_payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    crate::runtime::logger::log_message(
        "INFO",
        "museai_chat",
        "Sending encrypted POST /chat/stream over Noise XX session",
    );

    socket.send_encrypted_service_request(
        &mut session,
        SERVICE_DAEMON,
        stream_id,
        "POST",
        "/chat/stream",
        &headers,
        &payload_bytes,
    )?;

    let stream = MuseChatStream::with_expected_turn(existing_thread_id, Some(prompt.to_string()));
    let (thread_id, mut full_assistant_text, mut active_stream_id) = drive_chat_stream(
        &mut socket,
        &mut session,
        stream,
        config,
        &headers,
        stream_id,
    )?;

    let mut video_url = {
        let extracted =
            crate::providers::museai::video::extract_url_from_text(&full_assistant_text);
        (!extracted.is_empty()).then_some(extracted)
    };
    let mut image_url = {
        let extracted =
            crate::providers::museai::image::extract_image_url_from_text(&full_assistant_text);
        (!extracted.is_empty()).then_some(extracted)
    };

    let hit_quota = is_muse_quota_or_rate_limit_text(&full_assistant_text)
        || is_muse_video_region_unsupported_text(&full_assistant_text);
    match artifact_wait {
        ArtifactWait::Video
            if video_url.is_none()
                && !hit_quota
                && !explicit_video_refusal(&full_assistant_text) =>
        {
            if let Some(artifact) = await_media_artifact(
                &mut socket,
                &mut session,
                config,
                &headers,
                &mut active_stream_id,
                &thread_id,
                MediaKind::Video,
                &full_assistant_text,
                job_id_hint,
            )? {
                video_url = Some(artifact);
            }
        }
        ArtifactWait::Image
            if image_url.is_none()
                && !hit_quota
                && !crate::providers::museai::image::explicit_image_refusal(
                    &full_assistant_text,
                ) =>
        {
            if let Some(artifact) = await_media_artifact(
                &mut socket,
                &mut session,
                config,
                &headers,
                &mut active_stream_id,
                &thread_id,
                MediaKind::Image,
                &full_assistant_text,
                job_id_hint,
            )? {
                image_url = Some(artifact);
            }
        }
        _ => {}
    }

    socket.set_deadline(Instant::now() + Duration::from_secs(180));
    let mut next_action_stream_id = active_stream_id.max(2) + 1;

    for (raw_url, is_image) in [(&video_url, false), (&image_url, true)] {
        if let Some(ref url) = raw_url {
            let kind = if is_image { "image" } else { "video" };
            crate::runtime::logger::log_message(
                "INFO",
                "museai_chat",
                &format!("Resolved {kind} artifact URL: {url}"),
            );
            cache_vm_media(
                &mut socket,
                &mut session,
                url,
                next_action_stream_id,
                job_id_hint,
                is_image,
            )?;
            next_action_stream_id += 2;
        }
    }

    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    handle_thread_cleanup(
        &mut socket,
        &mut session,
        &ThreadCleanupContext {
            config,
            thread_id: &thread_id,
            base_origin,
            stream_id: next_action_stream_id,
            headers: &headers,
            account_id,
        },
    );

    verify_media_artifact_or_failover_error(
        artifact_wait,
        video_url.as_deref(),
        image_url.as_deref(),
        &full_assistant_text,
        account_id.is_some(),
    )?;

    if let Some(url) = &video_url {
        if !full_assistant_text.contains(url.as_str()) {
            full_assistant_text.push_str(&format!("\nVideo URL: {url}\n"));
        }
    }
    if let Some(url) = &image_url {
        if !full_assistant_text.contains(url.as_str()) {
            full_assistant_text.push_str(&format!("\nImage URL: {url}\n"));
        }
    }

    let completion_response = serde_json::json!({
        "id": format!("chatcmpl-{}", Uuid::new_v4()),
        "object": "chat.completion",
        "created": created,
        "model": "muse",
        "thread_id": thread_id,
        "session_id": thread_id,
        "reply_thread_id": thread_id,
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": full_assistant_text
                },
                "finish_reason": "stop"
            }
        ],
        "usage": {
            "prompt_tokens": prompt.len() / 4 + 1,
            "completion_tokens": full_assistant_text.len() / 4 + 1,
            "total_tokens": (prompt.len() + full_assistant_text.len()) / 4 + 2
        }
    });

    serde_json::to_string(&completion_response)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
