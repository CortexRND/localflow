//! Portable headless page models, HTTP clients, and embedded runtime for LocalFlow.
//!
//! Consumed by `lf-desktop` (GPUI) without any platform GUI toolkit dependencies.

pub mod backends;
pub mod config_write;
#[cfg(feature = "runtime")]
pub mod embedded;
pub mod hot_phrases_editor;
pub mod hub_model;
pub mod hub_route;
pub mod hub_settings;
pub mod launch_agent;
pub mod models_layout;
pub(crate) mod pystr;
pub mod setup_backend;
pub mod setup_flow;
pub mod shutdown;
#[cfg(feature = "runtime")]
mod speech_memory;
#[cfg(feature = "runtime")]
mod speech_profile;
/// SIGTERM/SIGINT → a flag the app's event loop polls (`lf-desktop` when it
/// owns dictation).
#[cfg(unix)]
pub mod termination;
pub(crate) mod text_wrap;
pub mod tokens;
