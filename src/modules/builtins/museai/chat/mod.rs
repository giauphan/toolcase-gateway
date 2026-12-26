mod executor;
mod media_sync;
mod parser;
mod pool_dispatch;
mod prompt;
pub(crate) mod proxy_routing;
mod stream;

pub use crate::providers::museai::media::ArtifactWait;
pub use executor::{classify_chat_stream_reset, request_museai_chat_completion};
pub use media_sync::{
    await_media_artifact, await_media_artifact_with_options, process_deferred_media_frame,
    signals_async_media_in_progress, DeferredFrameOutcome, DeferredWaitOptions, MediaKind,
    MAX_DEFERRED_RESUBSCRIBES, MUSE_DEFERRED_FAST_IDLE_WAIT_SECS,
    MUSE_POST_COMPLETION_IMAGE_WAIT_SECS, MUSE_POST_COMPLETION_WAIT_SECS,
};
pub use parser::{
    classify_muse_limit_text, explicit_video_refusal, extract_video_url_from_stream,
    find_image_url_in_json, find_video_url_in_json, is_content_policy_refusal,
    is_muse_quota_or_rate_limit_json, is_muse_quota_or_rate_limit_text,
    is_muse_video_region_unsupported_text, parse_assistant_content_from_json,
    summarize_muse_assistant_reason, MuseLimitKind,
};
pub use pool_dispatch::{
    dispatch_across_pool_with_runner, is_cold_wake_gateway_error, is_retryable_account_error,
    request_museai_chat_completion_with_pool, should_mark_account_cooldown,
};
pub use prompt::{
    build_muse_chat_request, build_muse_chat_request_with_items,
    build_muse_chat_request_with_session, extract_attachment_items, extract_continuation_prompt,
    extract_thread_id, extract_thread_id_from_value, extract_user_prompt,
};
pub(crate) use proxy_routing::apply_static_media_proxy;
pub use proxy_routing::rewrite_proxy_url_for_static_media;
pub use stream::MuseChatStream;

pub(super) fn debug_log(msg: &str) {
    if std::env::var("MUSEAI_DEBUG").is_ok() {
        crate::runtime::logger::log_message("DEBUG", "museai_chat", msg);
    }
}
