//! Muse AI Video Generation module facade.

mod attachment;
pub mod ffmpeg;
mod handlers;
pub mod inline_script;
pub mod media;
pub mod multi_scene;
mod multi_scene_persist;
pub(crate) mod multipart;
mod pipeline;
mod request;
mod response;
pub mod scenes;
mod url;
mod video2_fallback;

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
