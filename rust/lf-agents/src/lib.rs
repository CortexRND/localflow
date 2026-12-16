//! Deep module for LocalFlow's headless agent launcher (`agents-api v1`) and
//! dictation voice hot-command handoff.
//!
//! Public entrypoints:
//! - [`AgentsService`] + [`router`] / [`mount`] for mounting `/api/agents/*` inside `lf-server`
//! - [`handoff::HotCommandInterceptor`] implementing `lf_runtime::pipeline::HotCommandHook`

pub mod api;
pub mod handoff;
pub mod hotcommands;
pub mod http_profiles;
pub mod manager;
pub mod models;
pub mod providers;
pub mod redact;
pub mod secrets;
pub mod store;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use axum::Router;
use lf_core::config::Config;
use lf_server::AgentsMount;

use crate::handoff::HotCommandInterceptor;
use crate::manager::{AgentManager, ConfigReader, ManagerOptions};
use crate::secrets::{CoreSecretStore, SecretStore};
use crate::store::agents_dir;

/// Environment-derived default filesystem paths used by production servers.
#[derive(Debug, Clone)]
pub struct AgentsDefaultPaths {
    pub agents_dir: PathBuf,
    pub hot_phrases_path: PathBuf,
    pub hot_commands_path: PathBuf,
    pub token_path: Option<PathBuf>,
}

/// Configuration for constructing an [`AgentsService`].
/// Every path and external dependency is explicit and injectable for tests.
pub struct AgentsServiceConfig {
    pub agents_dir: PathBuf,
    pub hot_phrases_path: PathBuf,
    pub dictionary_path: Option<PathBuf>,
    pub config_reader: ConfigReader,
    pub secrets: Arc<dyn SecretStore>,
    pub server_port: Arc<AtomicU16>,
    pub supervise: bool,
    pub inline_start: bool,
    pub recover: bool,
    pub lazy_init: bool,
    pub require_bound: bool,
    pub mock_poll_seconds: f64,
    pub kill_grace_seconds: f64,
    pub devin_base_url: Option<String>,
}

impl AgentsServiceConfig {
    /// Production defaults derived from the environment (`~/.localflow/agents`,
    /// `~/.localflow/hot_phrases.json`, OS keyring, lazy startup gated on listener bind).
    pub fn from_env_defaults(config_reader: ConfigReader) -> Self {
        let paths = AgentsService::default_paths();
        Self {
            agents_dir: paths.agents_dir,
            hot_phrases_path: paths.hot_phrases_path,
            dictionary_path: None,
            config_reader,
            secrets: Arc::new(CoreSecretStore),
            server_port: Arc::new(AtomicU16::new(0)),
            supervise: true,
            inline_start: false,
            recover: true,
            lazy_init: true,
            require_bound: true,
            mock_poll_seconds: 0.05,
            kill_grace_seconds: 5.0,
            devin_base_url: None,
        }
    }
}

/// Deep-module facade owning the agent manager, persistence, supervision,
/// redaction, and HTTP profile/rule stores.
pub struct AgentsService {
    manager: Arc<AgentManager>,
    server_port: Arc<AtomicU16>,
}

impl AgentsService {
    /// Resolve environment-backed default paths (never called by [`Self::new`]).
    pub fn default_paths() -> AgentsDefaultPaths {
        let dir = agents_dir();
        AgentsDefaultPaths {
            hot_commands_path: dir.join("hot_commands.json"),
            agents_dir: dir,
            hot_phrases_path: lf_core::hotphrases::hot_phrases_path(),
            token_path: lf_core::apitoken::try_token_path().ok(),
        }
    }

    pub fn new(config: AgentsServiceConfig) -> Arc<Self> {
        let server_port = config.server_port.clone();
        let manager = AgentManager::new(ManagerOptions {
            agents_dir: config.agents_dir,
            hot_phrases_path: config.hot_phrases_path,
            dictionary_path: config.dictionary_path,
            config_reader: config.config_reader,
            secrets: config.secrets,
            server_port: config.server_port,
            supervise: config.supervise,
            inline_start: config.inline_start,
            recover: config.recover,
            lazy_init: config.lazy_init,
            require_bound: config.require_bound,
            mock_poll_seconds: config.mock_poll_seconds,
            kill_grace_seconds: config.kill_grace_seconds,
            devin_base_url: config.devin_base_url,
        });
        Arc::new(Self {
            manager,
            server_port,
        })
    }

    /// Record the configured port prior to binding (without triggering recovery).
    pub fn set_server_port(&self, port: u16) {
        self.server_port.store(port, Ordering::Release);
    }

    /// Record the bound listener port and enable session recovery. If
    /// `agents.enabled` is true, activates immediately; otherwise stays lazy
    /// until the first `/api/agents/*` access or [`Self::activate`].
    pub fn mark_bound(&self, port: u16) {
        self.manager.mark_bound(port);
    }

    /// Explicitly initialize the secret redactor and (if bound) recover sessions.
    pub fn activate(&self) {
        self.manager.ensure_initialized();
    }

    pub fn manager(&self) -> &Arc<AgentManager> {
        &self.manager
    }

    pub fn shutdown(&self) {
        self.manager.shutdown();
    }

    /// Build a dictation hot-command interceptor backed directly by this service.
    pub fn hot_command_interceptor(
        &self,
        play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<HotCommandInterceptor> {
        Arc::new(HotCommandInterceptor::in_process(
            self.manager.clone(),
            play_sound,
        ))
    }

    /// Build a fallback hot-command interceptor that POSTs over loopback HTTP
    /// when another LocalFlow process already owns the HTTP server port.
    pub fn http_hot_command_interceptor(
        hot_commands_path: PathBuf,
        token_path: Option<PathBuf>,
        config_reader: Arc<dyn Fn() -> Config + Send + Sync>,
        play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<HotCommandInterceptor> {
        Arc::new(HotCommandInterceptor::over_http(
            hot_commands_path,
            token_path,
            config_reader,
            play_sound,
        ))
    }
}

/// Build the `/api/agents` axum [`Router`] (mounted at `/api/agents` by `lf-server`).
pub fn router(service: Arc<AgentsService>) -> Router {
    api::build_router(service.manager.clone())
}

/// Build an [`lf_server::AgentsMount`] ready to pass to `ServerState::with_agents`.
pub fn mount(service: Arc<AgentsService>) -> AgentsMount {
    let shutdown_service = service.clone();
    AgentsMount {
        router: router(service),
        shutdown: Arc::new(move || {
            shutdown_service.shutdown();
            Ok(())
        }),
    }
}
