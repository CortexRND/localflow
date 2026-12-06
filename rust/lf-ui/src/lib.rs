//! Shared UI primitives and the native LocalFlow Hub shell.
//!
//! Pure state and layout helpers are portable; AppKit code is macOS-only.

pub mod ask_layout;
pub mod backends;
pub mod config_write;
pub mod desktop_launch;
#[cfg(feature = "runtime")]
pub mod embedded;
pub mod hot_phrases_editor;
pub mod hub_model;
pub mod hub_route;
pub mod hub_settings;
pub mod launch_agent;
pub mod mac;
pub mod models_layout;
pub mod pystr;
pub mod setup_backend;
pub mod setup_flow;
pub mod shutdown;
pub mod snapshot_plan;
#[cfg(feature = "runtime")]
mod speech_memory;
#[cfg(feature = "runtime")]
mod speech_profile;
/// SIGTERM/SIGINT → a flag the app's event loop polls (lf-hub, and
/// lf-desktop when it owns dictation).
#[cfg(unix)]
pub mod termination;
pub mod text_wrap;
pub mod tokens;
