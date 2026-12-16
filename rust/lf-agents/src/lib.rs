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
    pub mock_poll_seconds: f64,
    pub kill_grace_seconds: f64,
    pub devin_base_url: Option<String>,
}

impl AgentsServiceConfig {
    /// Production defaults backed by `~/.localflow/agents`, `~/.localflow/hot_phrases.json`,
    /// OS keyring (`CoreSecretStore`), and `lf_core::config::load_config`.
    pub fn production(config_reader: ConfigReader) -> Self {
        Self {
            agents_dir: agents_dir(),
            hot_phrases_path: lf_core::hotphrases::hot_phrases_path(),
            dictionary_path: None,
            config_reader,
            secrets: Arc::new(CoreSecretStore),
            server_port: Arc::new(AtomicU16::new(0)),
            supervise: true,
            inline_start: false,
            recover: true,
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
            mock_poll_seconds: config.mock_poll_seconds,
            kill_grace_seconds: config.kill_grace_seconds,
            devin_base_url: config.devin_base_url,
        });
        Arc::new(Self {
            manager,
            server_port,
        })
    }

    pub fn production(config_reader: ConfigReader) -> Arc<Self> {
        Self::new(AgentsServiceConfig::production(config_reader))
    }

    pub fn production_with_port(config_reader: ConfigReader, port: u16) -> Arc<Self> {
        let cfg = AgentsServiceConfig::production(config_reader);
        cfg.server_port.store(port, Ordering::Release);
        Self::new(cfg)
    }

    /// Record the actual bound server port (used to reject SSRF targeting own server).
    pub fn set_server_port(&self, port: u16) {
        self.server_port.store(port, Ordering::Release);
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
        config_reader: Arc<dyn Fn() -> Config + Send + Sync>,
        play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<HotCommandInterceptor> {
        Arc::new(HotCommandInterceptor::over_http(
            agents_dir().join("hot_commands.json"),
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
