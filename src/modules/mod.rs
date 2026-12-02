//! Unified Gateway Modules architecture.
//! Encapsulates built-in provider modules, personal out-of-process modules,
//! and the module engine (registry, manifest, catalog, validation).

pub mod builtins;
pub mod catalog;
pub mod catalog_schemas;
pub mod manifest;
pub mod personal;
pub mod registry;
#[cfg(test)]
mod registry_tests;
#[cfg(test)]
mod tests;
pub mod ui_config;
pub mod validation;

pub use catalog::*;
pub use manifest::*;
pub use registry::*;
pub use validation::*;
