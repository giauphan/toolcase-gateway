//! Shared media artifact kernel for the Muse image and video pipelines.
//!
//! Image and video both deal with the same artifact sources (public CDNs, the
//! Muse file store, the CVM workspace, and `sandbox://` links). Keeping those
//! rules here stops the two bounded contexts from depending on each other.

pub mod contract;
pub mod http_stream;
pub mod index;
pub mod types;
pub mod url;

pub use contract::{
    is_valid_image_output_url, is_valid_video_output_url, sanitize_api_error, validate_prompt_text,
    MAX_PROMPT_CHARS, MAX_VIDEO_DURATION_SECS,
};
pub use http_stream::stream_media_file;
pub use index::{
    normalize_submission_key, scan_dir_submission_keys, scan_dir_submission_keys_checked,
    scan_dir_submission_keys_with_status, submission_status_priority, ScanSeedResult,
    SubmissionKeyIndex,
};
pub use types::ArtifactWait;
pub use url::{
    clean_url_path, extract_candidate_urls, extract_vm_media_path, is_google_drive_file_path,
    is_google_drive_host, is_trusted_media_cdn_host, is_vm_media_host, is_vm_media_url,
    trim_trailing_punct, url_authority,
};
