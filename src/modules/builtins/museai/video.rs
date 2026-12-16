//! Muse AI Video Generation module facade.
//!
//! Exposes domain capabilities for video request parsing, pipeline execution,
//! artifact extraction, media validation, HTTP handlers, and job lifecycle responses.

mod attachment;
pub mod ffmpeg;
mod handlers;
pub mod inline_script;
pub mod media;
pub mod multi_scene;
pub(crate) mod multipart;
mod pipeline;
mod request;
mod response;
pub mod scenes;
mod url;

pub use attachment::*;
pub use ffmpeg::*;
pub use handlers::*;
pub use inline_script::*;
pub use media::*;
pub use multi_scene::*;
pub use pipeline::*;
pub use request::*;
pub use response::*;
pub use scenes::*;
pub use url::*;

pub use multipart::parse_multipart_form;
