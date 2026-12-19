#[path = "muse/common.rs"]
mod common;

#[path = "muse/chat_stream_tests.rs"]
mod chat_stream_tests;

#[path = "muse/chat_stream_edge_tests.rs"]
mod chat_stream_edge_tests;

#[path = "muse/video_tests.rs"]
mod video_tests;

#[path = "muse/video_polling_tests.rs"]
mod video_polling_tests;

#[path = "muse/threads_tests.rs"]
mod threads_tests;

#[path = "muse/lifecycle_tests.rs"]
mod lifecycle_tests;

#[path = "muse/approval_protocol_tests.rs"]
mod approval_protocol_tests;

#[path = "muse/approval_policy_tests.rs"]
mod approval_policy_tests;

#[path = "muse/approval_coordinator_tests.rs"]
mod approval_coordinator_tests;

#[path = "muse/approval_integration_tests.rs"]
mod approval_integration_tests;

#[path = "muse/chat_continuation_tests.rs"]
mod chat_continuation_tests;

#[path = "muse/chat_continuation_recovery_tests.rs"]
mod chat_continuation_recovery_tests;

#[path = "muse/image_tests.rs"]
mod image_tests;

#[path = "muse/cookie_auth_tests.rs"]
mod cookie_auth_tests;

#[path = "muse/account_pool_and_queue_tests.rs"]
mod account_pool_and_queue_tests;

#[path = "muse/job_queue_burst_tests.rs"]
mod job_queue_burst_tests;

#[path = "muse/pool_safety_regressions.rs"]
mod pool_safety_regressions;

#[path = "muse/coderabbit_major_regressions.rs"]
mod coderabbit_major_regressions;

#[path = "muse/index_and_recovery_regressions.rs"]
mod index_and_recovery_regressions;

#[path = "muse/streaming_and_worker_tests.rs"]
mod streaming_and_worker_tests;
