pub mod accounts;
pub mod approval;
pub mod business;
pub mod chat;
pub mod handlers;
pub mod image;
pub mod lifecycle;
pub mod media;
pub mod memory;
pub mod noise;
pub mod protocol;
pub mod queue;
pub mod session;
pub mod skill_memory_http;
pub mod skills;
pub mod threads;
pub mod transport;
pub mod video;
pub mod webhook;
pub mod ws_proxy;

pub use accounts::{
    CooldownResetScope, MuseAccount, MuseAccountPool, MuseAccountSummary, MuseVideoLedger,
    PoolCapability,
};
pub use approval::{ApprovalCoordinator, CoordinateResult, MuseSentinelClient, SentinelClient};
pub use chat::{request_museai_chat_completion, request_museai_chat_completion_with_pool};
pub use handlers::{
    handle_create_video, handle_create_video_request, handle_create_video_request_with_pool,
    handle_get_video, handle_get_video_content, handle_get_video_request,
    handle_get_video_thumbnail, handle_museai_chat_completions,
    handle_museai_chat_completions_with_pool, handle_museai_thread_cleanup,
    handle_museai_thread_cleanup_with_pool, handle_museai_threads_cleanup_run, handle_museai_v1,
    handle_update_video_prompt, is_sync_requested, write_chat_completion,
};
pub use image::{
    build_image_prompt, cleanup_expired_image_jobs, cleanup_expired_image_jobs_with_callback,
    create_image, create_image_with_completion, create_image_with_pool,
    extract_image_url_from_text, find_image_media, handle_create_image,
    handle_create_image_request, handle_create_image_request_with_pool, handle_get_image,
    handle_get_image_content, handle_get_image_request, has_image_media, image_job_response,
    list_image_jobs, load_image_job, load_image_media, normalize_image_model,
    parse_and_validate_image_request, save_image_job, save_image_media, submit_image,
    submit_image_with_completion, submit_image_with_pool, ImageJobRecord, ValidatedImageRequest,
    DEFAULT_IMAGE_ASPECT_RATIO, SUPPORTED_IMAGE_ASPECT_RATIOS, SUPPORTED_IMAGE_MODELS,
};
pub use lifecycle::{
    append_job_revision, is_submitting_stale, list_video_jobs, load_video_job,
    recover_stale_submitting_job, reserve_video_job, save_video_job, update_video_job,
    update_video_job_with_error, VideoJobRecord, VideoRevision, STALE_SUBMITTING_SECS,
};
pub use memory::{
    build_monotonic_prop_snapshot, compile_scene_prompt_with_memory, delete_video_memory,
    derive_video_memory_key, infer_bible_and_style_from_prompt, list_video_memories,
    memory_table_name, recall_video_memory, record_thread_last_leased_account, sanitize_memory_key,
    save_video_memory, take_thread_last_leased_account, VideoMemoryRecord,
};
pub use session::{bootstrap_museai_config, build_museai_ws_url};
pub use skills::{
    builtin_video_skills, ensure_account_skills_bootstrapped, list_bootstrapped_accounts,
    list_video_skills, skills_health_summary, upsert_custom_skill, AccountSkillStatus, VideoSkill,
    BUILTIN_SKILL_PACK_VERSION,
};
pub use threads::spawn_muse_thread;
pub use threads::{
    cleanup_cycle_once, cleanup_cycle_with_config, cleanup_cycle_with_ttl,
    clear_in_memory_tracked_threads, delete_cvm_session_over_noise, delete_muse_thread,
    extract_session_timestamp, gateway_owned_account_ids, gateway_owned_thread_ids,
    get_cleanup_stats, purge_remote_cvm_threads_older_than, purge_remote_cvm_threads_over_session,
    register_thread, register_thread_with_account, should_purge_remote_cvm_session,
    start_cleanup_worker, start_cleanup_worker_with_interval, start_cleanup_worker_with_store,
    unregister_thread, CleanupStats,
};
pub use transport::send_museai_request;
pub use video::build_video_prompt;

#[derive(Debug)]
pub struct MuseApprovalRequired(pub String);

impl std::fmt::Display for MuseApprovalRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for MuseApprovalRequired {}
