//! Deferred media artifact polling, VM media caching, and session cleanup over CVM Noise streams.

use super::executor::attach_scoped_approval_handler;
use super::{
    debug_log, extract_video_url_from_stream, is_muse_quota_or_rate_limit_text, MuseChatStream,
};
use crate::config::Config;
use crate::providers::museai::noise::MuseNoiseSession;
use crate::providers::museai::protocol::{Header, ServiceFrameKind, SERVICE_DAEMON};
use crate::providers::museai::transport::MuseWebSocket;
use std::io;
use std::time::Duration;

pub const MUSE_POST_COMPLETION_WAIT_SECS: u64 = 300;
pub const MUSE_POST_COMPLETION_IMAGE_WAIT_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MediaKind {
    Video,
    Image,
}

pub(super) fn await_media_artifact(
    socket: &mut MuseWebSocket,
    session: &mut MuseNoiseSession,
    config: &Config,
    thread_id: &str,
    kind: MediaKind,
) -> io::Result<Option<String>> {
    let budget_secs = match kind {
        MediaKind::Video => MUSE_POST_COMPLETION_WAIT_SECS,
        MediaKind::Image => MUSE_POST_COMPLETION_IMAGE_WAIT_SECS,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(budget_secs);
    let mut presentation_stream = MuseChatStream {
        session_id: Some(thread_id.to_string()),
        ..Default::default()
    };
    attach_scoped_approval_handler(&mut presentation_stream, config, thread_id);
    while std::time::Instant::now() < deadline {
        match socket.read_encrypted_service_frame(session) {
            Ok(frame) => {
                let (bytes, ended) = match frame.kind {
                    ServiceFrameKind::Response { body, end_body, .. } => (body, end_body),
                    ServiceFrameKind::BodyChunk { data, end_body } => (data, end_body),
                    ServiceFrameKind::Reset { .. } => break,
                };
                presentation_stream.push(&bytes, ended)?;
                let extracted = match kind {
                    MediaKind::Video => extract_video_url_from_stream(&presentation_stream),
                    MediaKind::Image => {
                        let url = crate::providers::museai::image::extract_image_url_from_text(
                            &presentation_stream.text,
                        );
                        (!url.is_empty()).then_some(url)
                    }
                };
                if let Some(extracted) = extracted {
                    debug_log("Deferred media artifact URL received");
                    return Ok(Some(extracted));
                }
                if is_muse_quota_or_rate_limit_text(&presentation_stream.text)
                    || ended
                    || presentation_stream.completed
                {
                    break;
                }
            }
            Err(e) => {
                debug_log(&format!("Deferred media URL read error: {e}"));
                break;
            }
        }
    }
    Ok(None)
}

pub(super) fn cache_vm_media(
    socket: &mut MuseWebSocket,
    session: &mut MuseNoiseSession,
    raw_url: &str,
    stream_id: u64,
    job_id_hint: Option<&str>,
    is_image: bool,
) -> io::Result<()> {
    if !crate::providers::museai::video::is_vm_media_url(raw_url) {
        return Ok(());
    }
    let Some(vm_path) = crate::providers::museai::media::extract_vm_media_path(raw_url) else {
        return Ok(());
    };
    let kind = if is_image { "image" } else { "video" };
    crate::runtime::logger::log_message(
        "INFO",
        "museai_chat",
        &format!("Streaming internal VM {kind} media over Noise to disk: {vm_path}"),
    );

    let dest_path = job_id_hint.and_then(|jid| {
        if is_image {
            let ext = crate::providers::museai::image::guess_extension(&vm_path);
            crate::providers::museai::image::media::image_media_path(jid, ext).ok()
        } else {
            crate::providers::museai::video::media::checked_video_media_path(jid).ok()
        }
    });

    if let Some(dest) = dest_path {
        let transfer = crate::providers::museai::video::fetch_vm_media_to_file_over_noise(
            socket, session, stream_id, &vm_path, &dest,
        )
        .or_else(|_| {
            crate::providers::museai::video::fetch_vm_media_to_file_over_noise(
                socket,
                session,
                stream_id + 100,
                &vm_path,
                &dest,
            )
        });
        return match transfer {
            Ok(bytes_written) => {
                crate::runtime::logger::log_message(
                    "INFO",
                    "museai_chat",
                    &format!("Streamed and cached {bytes_written} bytes of VM {kind} media"),
                );
                Ok(())
            }
            Err(e) => {
                crate::runtime::logger::log_message(
                    "ERROR",
                    "museai_chat",
                    &format!("Failed to stream VM {kind} media over Noise: {e}"),
                );
                Err(e)
            }
        };
    }

    match crate::providers::museai::video::fetch_vm_media_over_noise(
        socket, session, stream_id, &vm_path,
    ) {
        Ok(media_bytes) => {
            crate::runtime::logger::log_message(
                "INFO",
                "museai_chat",
                &format!(
                    "Fetched {} bytes of VM {kind} media (no job_id_hint)",
                    media_bytes.len()
                ),
            );
            Ok(())
        }
        Err(e) => {
            crate::runtime::logger::log_message(
                "ERROR",
                "museai_chat",
                &format!("Failed to fetch VM {kind} media over Noise: {e}"),
            );
            Err(e)
        }
    }
}

pub(super) struct ThreadCleanupContext<'a> {
    pub(super) config: &'a Config,
    pub(super) thread_id: &'a str,
    pub(super) base_origin: &'a str,
    pub(super) stream_id: u64,
    pub(super) headers: &'a [Header],
    pub(super) account_id: Option<&'a str>,
}

pub(super) fn handle_thread_cleanup(
    socket: &mut MuseWebSocket,
    session: &mut MuseNoiseSession,
    ctx: &ThreadCleanupContext<'_>,
) {
    let config = ctx.config;
    let thread_id = ctx.thread_id;
    let base_origin = ctx.base_origin;
    let stream_id = ctx.stream_id;
    let headers = ctx.headers;
    let account_id = ctx.account_id;
    if thread_id.is_empty() {
        return;
    }
    if !config.museai_auto_cleanup_threads {
        if let Some(acc_id) = account_id {
            crate::providers::museai::threads::register_thread_with_account(
                thread_id.to_string(),
                base_origin.to_string(),
                config.clone(),
                Some(acc_id.to_string()),
            );
        }
        return;
    }
    if config.museai_thread_retention_secs == 0 {
        let delete_payload = serde_json::json!({
            "method": "/api/session/delete",
            "session_id": thread_id,
            "id": thread_id,
        });
        if let Ok(bytes) = serde_json::to_vec(&delete_payload) {
            if let Err(err) = socket.send_encrypted_service_request(
                session,
                SERVICE_DAEMON,
                stream_id,
                "POST",
                "/api/session/delete",
                headers,
                &bytes,
            ) {
                debug_log(&format!("Ephemeral thread delete failed: {err}"));
            }
        }
        crate::providers::museai::unregister_thread(thread_id);
        crate::runtime::logger::log_message(
            "INFO",
            "museai_chat",
            &format!("Purged ephemeral thread {thread_id} directly on CVM connection"),
        );
    } else {
        crate::runtime::logger::log_message(
            "INFO",
            "museai_chat",
            &format!(
                "Registered thread {} with retention TTL {}s",
                thread_id, config.museai_thread_retention_secs
            ),
        );
        crate::providers::museai::threads::register_thread_with_account(
            thread_id.to_string(),
            base_origin.to_string(),
            config.clone(),
            account_id.map(str::to_string),
        );
    }
}
