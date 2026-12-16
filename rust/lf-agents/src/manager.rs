//! AgentManager: admission, concurrency, supervision, timeouts, recovery, and queries.
//! Port of `localflow/agents/manager.py`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use lf_core::config::Config;
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use crate::hotcommands::parse_repos;
use crate::http_profiles::secret_name as http_secret_name;
use crate::models::{
    collapse_whitespace, is_active, is_error_code, is_running_slot, is_terminal, is_valid_state,
    new_session_id, one_line_title, provider_allowed_options, truncate_chars, AgentError,
    AgentEvent, AgentSession, LaunchRequest, ProviderCapabilities, ProviderError, Readiness,
    SessionError, Usage, EVENT_STREAMS, MAX_PROMPT_CHARS, MAX_RESULT_CHARS, MAX_TIMEOUT_SECONDS,
    MAX_TITLE_CHARS, MIN_TIMEOUT_SECONDS, ORIGINS,
};
use crate::providers::claude::{ClaudeProvider, MODEL_RE};
use crate::providers::devin::DevinProvider;
use crate::providers::http::HttpProvider;
use crate::providers::mock::{MockProvider, SCRIPTS as MOCK_SCRIPTS};
use crate::providers::{
    is_builtin, max_output_bytes, AgentProvider, EventSink, NullSink, ProviderContext,
    BUILTIN_PROVIDERS, MAX_RETRY_AFTER_SECONDS,
};
use crate::redact::Redactor;
use crate::secrets::SecretStore;
use crate::store::{
    decode_cursor, encode_cursor, AgentSessionStore, HotCommandStore, HttpProfileStore, OwnerLock,
    SessionPatch,
};

pub const STATIC_SECRET_NAMES: &[&str] = &["agent_devin_api_key", "agent_claude_api_key"];
pub const MAX_POLL_BACKOFF: f64 = 60.0;
pub const MAX_POLL_FAILURES: usize = 5;
pub const MAX_ERROR_CHARS: usize = 500;

static SESSION_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{12}$").expect("valid regex"));

pub type ConfigReader = Arc<dyn Fn() -> anyhow::Result<Config> + Send + Sync>;

struct TrackedRun {
    deadline: Instant,
    next_poll: Option<Instant>,
    base: Option<f64>,
    interval: Option<f64>,
    failures: usize,
}

struct ManagerState {
    providers: HashMap<(String, String), (String, Arc<dyn AgentProvider>)>,
    tracked: HashMap<String, TrackedRun>,
    session_providers: HashMap<String, Arc<dyn AgentProvider>>,
    supervisor_running: bool,
    closed: bool,
}

pub struct AgentManager {
    config_reader: ConfigReader,
    pub store: Arc<AgentSessionStore>,
    pub profiles: Arc<HttpProfileStore>,
    pub hot_commands: Arc<HotCommandStore>,
    pub hot_phrases_path: PathBuf,
    pub dictionary_path: Option<PathBuf>,
    pub ctx: Arc<ProviderContext>,
    pub redactor: Arc<Redactor>,
    pub notify: Arc<Notify>,
    state: Mutex<ManagerState>,
    cond: Condvar,
    supervise: bool,
    inline_start: bool,
    recover_enabled: bool,
    require_bound: bool,
    bound: AtomicBool,
    initialized: AtomicBool,
    recovered: AtomicBool,
    owns_dir: AtomicBool,
    init_lock: Mutex<()>,
    owner_lock: Mutex<Option<OwnerLock>>,
    self_weak: Mutex<Weak<AgentManager>>,
}

fn clamp_delay_secs(secs: f64, fallback: f64, max: f64) -> f64 {
    if secs.is_finite() && secs >= 0.0 {
        secs.min(max)
    } else if fallback.is_finite() && fallback >= 0.0 {
        fallback.min(max)
    } else {
        1.0_f64.min(max)
    }
}

struct SupervisorGuard<'a> {
    manager: &'a AgentManager,
    armed: bool,
}

impl Drop for SupervisorGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.manager.state.lock().unwrap_or_else(|p| p.into_inner());
        state.supervisor_running = false;
    }
}

struct SessionSink {
    manager: Weak<AgentManager>,
    session_id: String,
}

impl SessionSink {
    fn manager(&self) -> Option<Arc<AgentManager>> {
        self.manager.upgrade()
    }
}

impl EventSink for SessionSink {
    fn output(&self, stream: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(mgr) = self.manager() else {
            return;
        };
        let Some(session) = mgr.store.get(&self.session_id) else {
            return;
        };
        if is_terminal(&session.state) {
            return;
        }
        let stream = if EVENT_STREAMS.contains(&stream) {
            stream
        } else {
            "agent"
        };
        let limit = max_output_bytes(&mgr.config());
        let _ = mgr.store.append_event(
            &self.session_id,
            "output",
            stream,
            &mgr.redactor.redact(text),
            None,
            Map::new(),
            Some(limit),
        );
        mgr.notify_waiters();
    }

    fn external(&self, external_id: &str, url: &str) {
        let Some(mgr) = self.manager() else {
            return;
        };
        let Some(session) = mgr.store.get(&self.session_id) else {
            return;
        };
        let ext_id = truncate_chars(&mgr.redactor.redact_literals(external_id), 200);
        let ext_url = if !url.is_empty() {
            truncate_chars(&mgr.redactor.redact(url), 500)
        } else {
            session.external_url.clone()
        };
        if session.external_id == ext_id && session.external_url == ext_url {
            return;
        }
        let _ = mgr.store.update(
            &self.session_id,
            SessionPatch {
                external_id: Some(ext_id),
                external_url: Some(ext_url),
                ..Default::default()
            },
        );
        mgr.notify_waiters();
    }

    fn state(&self, to: &str, data: Map<String, Value>) -> bool {
        if !is_valid_state(to) || is_terminal(to) {
            return false;
        }
        let Some(mgr) = self.manager() else {
            return false;
        };
        let mut trimmed = Map::new();
        for (k, v) in data {
            let raw = match v {
                Value::String(s) => s,
                other => other.to_string(),
            };
            let redacted = mgr.redactor.redact(&raw);
            trimmed.insert(k, Value::String(truncate_chars(&redacted, 80)));
        }
        if mgr
            .store
            .transition(&self.session_id, to, None, trimmed, SessionPatch::default())
            .is_err()
        {
            return false;
        }
        mgr.notify_waiters();
        true
    }

    fn usage(&self, cost_usd: Option<f64>, duration_ms: Option<i64>, turns: Option<i64>) {
        let Some(mgr) = self.manager() else {
            return;
        };
        let usage = Usage {
            cost_usd,
            duration_ms,
            turns,
        };
        if mgr
            .store
            .update(
                &self.session_id,
                SessionPatch {
                    usage: Some(Some(usage.clone())),
                    ..Default::default()
                },
            )
            .is_err()
        {
            return;
        }
        let mut data = Map::new();
        data.insert(
            "cost_usd".into(),
            cost_usd.map(Value::from).unwrap_or(Value::Null),
        );
        data.insert(
            "duration_ms".into(),
            duration_ms.map(Value::from).unwrap_or(Value::Null),
        );
        data.insert(
            "turns".into(),
            turns.map(Value::from).unwrap_or(Value::Null),
        );
        let limit = max_output_bytes(&mgr.config());
        let _ = mgr.store.append_event(
            &self.session_id,
            "usage",
            "system",
            "",
            None,
            data,
            Some(limit),
        );
        mgr.notify_waiters();
    }

    fn finish(&self, state: &str, result_text: &str, error: Option<SessionError>) -> bool {
        let Some(mgr) = self.manager() else {
            return false;
        };
        mgr.finish_session(&self.session_id, state, result_text, error)
    }

    fn current_state(&self) -> String {
        let Some(mgr) = self.manager() else {
            return "failed".to_string();
        };
        mgr.store
            .get(&self.session_id)
            .map(|s| s.state)
            .unwrap_or_else(|| "failed".to_string())
    }

    fn note(&self, internal: Map<String, Value>) {
        let Some(mgr) = self.manager() else {
            return;
        };
        let mut sanitized = Map::new();
        for (k, v) in internal {
            let clean = if k == "raw_status" {
                let raw = match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                Value::String(truncate_chars(&mgr.redactor.redact(&raw), 80))
            } else {
                match v {
                    Value::String(s) => Value::String(mgr.redactor.redact(&s)),
                    other => other,
                }
            };
            sanitized.insert(k, clean);
        }
        let _ = mgr.store.update(
            &self.session_id,
            SessionPatch {
                internal: Some(sanitized),
                ..Default::default()
            },
        );
    }
}

pub struct ManagerOptions {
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

impl AgentManager {
    pub fn new(opts: ManagerOptions) -> Arc<Self> {
        let store = Arc::new(AgentSessionStore::new(opts.agents_dir.clone()));
        let profiles = Arc::new(HttpProfileStore::new(
            opts.agents_dir.join("http_providers.json"),
        ));
        let hot_commands = Arc::new(HotCommandStore::new(
            opts.agents_dir.join("hot_commands.json"),
        ));
        let redactor = Arc::new(Redactor::new());
        let ctx = Arc::new(ProviderContext {
            secrets: opts.secrets,
            redactor: redactor.clone(),
            profiles: profiles.clone(),
            server_port: opts.server_port,
            mock_poll_seconds: opts.mock_poll_seconds,
            kill_grace_seconds: opts.kill_grace_seconds,
            devin_base_url: opts.devin_base_url,
        });

        let mgr = Arc::new(Self {
            config_reader: opts.config_reader,
            store,
            profiles,
            hot_commands,
            hot_phrases_path: opts.hot_phrases_path,
            dictionary_path: opts.dictionary_path,
            ctx,
            redactor,
            notify: Arc::new(Notify::new()),
            state: Mutex::new(ManagerState {
                providers: HashMap::new(),
                tracked: HashMap::new(),
                session_providers: HashMap::new(),
                supervisor_running: false,
                closed: false,
            }),
            cond: Condvar::new(),
            supervise: opts.supervise,
            inline_start: opts.inline_start,
            recover_enabled: opts.recover,
            require_bound: opts.require_bound,
            bound: AtomicBool::new(!opts.require_bound),
            initialized: AtomicBool::new(false),
            recovered: AtomicBool::new(false),
            owns_dir: AtomicBool::new(!opts.recover),
            init_lock: Mutex::new(()),
            owner_lock: Mutex::new(None),
            self_weak: Mutex::new(Weak::new()),
        });
        *mgr.self_weak.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&mgr);
        if !opts.lazy_init {
            mgr.ensure_initialized();
        }
        mgr
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// Record that the HTTP listener bound `port`. If `agents.enabled` is on,
    /// activates and recovers sessions immediately; if off, stays completely
    /// lazy (zero disk/keyring touches) until the first `/api/agents/*` access
    /// or an explicit [`Self::ensure_initialized`] call.
    pub fn mark_bound(&self, port: u16) {
        self.ctx.server_port.store(port, Ordering::Release);
        self.bound.store(true, Ordering::Release);
        if self.config().field_bool("agents_enabled").unwrap_or(false) {
            self.ensure_initialized();
        }
    }

    /// Lazily refresh the secret redactor and (once bound and holding the
    /// exclusive non-blocking owner lock) recover persisted sessions.
    pub fn ensure_initialized(&self) {
        let init_done = self.initialized.load(Ordering::Acquire);
        let rec_done = !self.recover_enabled
            || self.recovered.load(Ordering::Acquire)
            || (self.require_bound && !self.bound.load(Ordering::Acquire));
        if init_done && rec_done {
            return;
        }
        let _init = self.init_lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_closed() {
            return;
        }
        if !self.initialized.load(Ordering::Acquire) {
            self.refresh_redactor();
            if self.is_closed() {
                return;
            }
            self.initialized.store(true, Ordering::Release);
        }
        if self.is_closed() {
            return;
        }
        if self.recover_enabled
            && !self.recovered.load(Ordering::Acquire)
            && (!self.require_bound || self.bound.load(Ordering::Acquire))
        {
            let lock_path = self.store.root.join("owner.lock");
            if let Some(lock) = OwnerLock::try_acquire(&lock_path) {
                let mut slot = self.owner_lock.lock().unwrap_or_else(|p| p.into_inner());
                if self.is_closed() {
                    drop(slot);
                    drop(lock);
                    return;
                }
                *slot = Some(lock);
                self.owns_dir.store(true, Ordering::Release);
                self.recovered.store(true, Ordering::Release);
                drop(slot);
                self.recover();
            } else {
                log::warn!(
                    "another LocalFlow server owns {}; skipping agent session recovery",
                    self.store.root.display()
                );
                self.owns_dir.store(false, Ordering::Release);
                self.recovered.store(true, Ordering::Release);
            }
        }
    }

    fn arc_self(&self) -> Option<Arc<Self>> {
        self.self_weak
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .upgrade()
    }

    pub fn config(&self) -> Config {
        (self.config_reader)().unwrap_or_default()
    }

    pub fn notify_waiters(&self) {
        self.notify.notify_waiters();
    }

    pub fn secret_names(&self) -> Vec<String> {
        let mut names: Vec<String> = STATIC_SECRET_NAMES
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        for profile in self.profiles.list() {
            if let Some(id) = profile.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    names.push(http_secret_name(id));
                }
            }
        }
        names
    }

    pub fn refresh_redactor(&self) {
        let pairs: Vec<(String, String)> = self
            .secret_names()
            .into_iter()
            .map(|name| {
                let val = self.ctx.secrets.get_secret(&name);
                (name, val)
            })
            .collect();
        self.redactor.refresh(pairs);
    }

    pub fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = BUILTIN_PROVIDERS.iter().map(|s| (*s).to_string()).collect();
        ids.sort();
        ids
    }

    pub fn known_provider(&self, provider_id: &str) -> bool {
        BUILTIN_PROVIDERS.contains(&provider_id)
    }

    pub fn profile(&self, provider_id: &str, profile_id: &str) -> Option<Map<String, Value>> {
        if provider_id != "http" || profile_id.is_empty() {
            return None;
        }
        self.profiles.get(profile_id)
    }

    fn build_provider(
        &self,
        provider_id: &str,
        profile: Option<Map<String, Value>>,
    ) -> Option<Arc<dyn AgentProvider>> {
        match provider_id {
            "claude" => Some(Arc::new(ClaudeProvider::new(self.ctx.clone()))),
            "devin" => Some(Arc::new(DevinProvider::new(self.ctx.clone()))),
            "http" => Some(Arc::new(HttpProvider::new(self.ctx.clone(), profile))),
            "mock" => Some(Arc::new(MockProvider::new(self.ctx.clone()))),
            _ => None,
        }
    }

    pub fn provider_for(
        &self,
        provider_id: &str,
        profile_id: &str,
    ) -> Result<Arc<dyn AgentProvider>, AgentError> {
        let profile = self.profile(provider_id, profile_id);
        let stamp = profile
            .as_ref()
            .and_then(|p| serde_json::to_string(p).ok())
            .unwrap_or_default();
        let key = (provider_id.to_string(), profile_id.to_string());
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached_stamp, provider)) = state.providers.get(&key) {
            if *cached_stamp == stamp {
                return Ok(provider.clone());
            }
        }
        let provider = self
            .build_provider(provider_id, profile.clone())
            .ok_or_else(|| AgentError::NotFound(format!("unknown provider '{provider_id}'")))?;
        if provider_id != "http" || profile.is_some() {
            state.providers.insert(key, (stamp, provider.clone()));
        }
        Ok(provider)
    }

    pub fn evict_http_profile(&self, profile_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .providers
            .remove(&("http".to_string(), profile_id.to_string()));
    }

    fn session_provider(
        &self,
        session: &AgentSession,
    ) -> Result<Arc<dyn AgentProvider>, AgentError> {
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(p) = state.session_providers.get(&session.id) {
                return Ok(p.clone());
            }
        }
        self.provider_for(session.effective_provider(), &session.profile)
    }

    fn pin_provider(
        &self,
        session_id: &str,
        provider: Arc<dyn AgentProvider>,
        config: &Config,
    ) -> Arc<dyn AgentProvider> {
        let pinned = provider.pinned(config);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.tracked.contains_key(session_id) {
            state
                .session_providers
                .insert(session_id.to_string(), pinned.clone());
        }
        pinned
    }

    pub fn capabilities(&self, provider_id: &str, profile_id: &str) -> ProviderCapabilities {
        let config = self.config();
        let profile = self.profile(provider_id, profile_id);
        self.build_provider(provider_id, profile)
            .map(|p| p.capabilities(&config))
            .unwrap_or(ProviderCapabilities {
                kind: "cloud".to_string(),
                resume: false,
                live_message: false,
                cancel: false,
                streaming: false,
                needs_cwd: false,
                reattach: false,
                secret_names: Vec::new(),
            })
    }

    fn session_capabilities(&self, session: &AgentSession) -> ProviderCapabilities {
        let config = self.config();
        self.session_provider(session)
            .map(|p| p.capabilities(&config))
            .unwrap_or(ProviderCapabilities {
                kind: "cloud".to_string(),
                resume: false,
                live_message: false,
                cancel: false,
                streaming: false,
                needs_cwd: false,
                reattach: false,
                secret_names: Vec::new(),
            })
    }

    pub fn readiness(&self, provider_id: &str, profile_id: &str, deep: bool) -> Readiness {
        let config = self.config();
        let provider = if deep {
            self.provider_for(provider_id, profile_id).ok()
        } else {
            self.build_provider(provider_id, self.profile(provider_id, profile_id))
        };
        let Some(provider) = provider else {
            return Readiness::not_ready("disabled", "This provider could not be loaded.");
        };
        let r = provider.readiness(&config, deep);
        Readiness {
            ready: r.ready,
            code: r.code,
            detail: self.redactor.redact(&r.detail),
        }
    }

    pub fn provider_entries(&self) -> Vec<Value> {
        let mut entries = Vec::new();
        for provider_id in self.provider_ids() {
            let profiles: Vec<String> = if provider_id == "http" {
                let ids: Vec<String> = self
                    .profiles
                    .list()
                    .into_iter()
                    .filter_map(|p| {
                        p.get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    })
                    .collect();
                if ids.is_empty() {
                    vec![String::new()]
                } else {
                    ids
                }
            } else {
                vec![String::new()]
            };
            for profile_id in profiles {
                entries.push(self.provider_entry(&provider_id, &profile_id, false));
            }
        }
        entries
    }

    pub fn provider_entry(&self, provider_id: &str, profile_id: &str, deep: bool) -> Value {
        let config = self.config();
        let profile = self.profile(provider_id, profile_id);
        let provider = self.build_provider(provider_id, profile.clone());
        let label = provider
            .as_ref()
            .map(|p| p.label())
            .unwrap_or_else(|| provider_id.to_string());
        let names = provider
            .as_ref()
            .map(|p| p.secret_names())
            .unwrap_or_default();
        let required: HashSet<String> = provider
            .as_ref()
            .map(|p| p.required_secrets(&config).into_iter().collect())
            .unwrap_or_default();
        let caps = self.capabilities(provider_id, profile_id);
        let secrets: Vec<Value> = names
            .into_iter()
            .map(|name| {
                let is_set = if provider_id == "http" {
                    profile
                        .as_ref()
                        .is_some_and(|p| !self.ctx.resolve_profile_secret(p).is_empty())
                } else {
                    !self.ctx.get_secret(&name).is_empty()
                };
                let is_req = required.contains(&name);
                json!({
                    "name": name,
                    "set": is_set,
                    "required": is_req,
                })
            })
            .collect();
        let readiness = self.readiness(provider_id, profile_id, deep);
        json!({
            "id": provider_id,
            "profile": profile_id,
            "label": label,
            "builtin": is_builtin(provider_id),
            "capabilities": caps.to_value(),
            "secrets": secrets,
            "readiness": readiness.to_value(if deep { "deep" } else { "shallow" }),
        })
    }

    // -- launch ---------------------------------------------------------------

    fn repo_paths(config: &Config) -> BTreeMap<String, PathBuf> {
        let entries = config.field_str_list("agent_repos").unwrap_or_default();
        let mut out = BTreeMap::new();
        for (alias, raw_path) in parse_repos(&entries) {
            let expanded = expand_tilde(&raw_path);
            let resolved = std::fs::canonicalize(&expanded).unwrap_or(expanded);
            out.insert(alias, resolved);
        }
        out
    }

    fn inside_repos(cwd: &str, repos: &BTreeMap<String, PathBuf>) -> Option<(String, PathBuf)> {
        let resolved = std::fs::canonicalize(cwd).ok()?;
        if !resolved.is_dir() {
            return None;
        }
        for (alias, root) in repos {
            if resolved == *root || resolved.starts_with(root) {
                return Some((alias.clone(), resolved));
            }
        }
        None
    }

    fn build_session(
        &self,
        request: &LaunchRequest,
        config: &Config,
    ) -> Result<AgentSession, AgentError> {
        if request.prompt.trim().is_empty() {
            return Err(AgentError::Validation("prompt is empty".into()));
        }
        if request.prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(AgentError::PromptTooLong(format!(
                "prompt is too long (max {MAX_PROMPT_CHARS} characters)"
            )));
        }
        if !request.id.is_empty() && !SESSION_ID_RE.is_match(&request.id) {
            return Err(AgentError::Validation(
                "id must be 12 lowercase hex characters".into(),
            ));
        }
        let provider = if !request.provider.is_empty() {
            request.provider.clone()
        } else {
            config
                .field_str("agent_default_provider")
                .unwrap_or("claude")
                .to_string()
        };
        if !self.known_provider(&provider) {
            return Err(AgentError::Validation(format!(
                "unknown provider '{}'",
                truncate_chars(&provider, 40)
            )));
        }
        let sandbox = config.field_bool("agent_sandbox").unwrap_or(false);
        if provider == "mock" && !sandbox {
            return Err(AgentError::Validation(
                "the mock provider only runs in sandbox mode".into(),
            ));
        }
        let effective = if sandbox {
            "mock".to_string()
        } else {
            provider.clone()
        };
        if provider == "http" {
            if request.profile.is_empty() || self.profile("http", &request.profile).is_none() {
                return Err(AgentError::Validation(
                    "choose an existing HTTP agent profile".into(),
                ));
            }
        } else if !request.profile.is_empty() {
            return Err(AgentError::Validation(
                "profile is only used by the http provider".into(),
            ));
        }
        if !ORIGINS.contains(&request.origin.as_str()) {
            return Err(AgentError::Validation(format!(
                "origin must be one of {}",
                ORIGINS.join(", ")
            )));
        }
        if request.rule_id.chars().count() > 16 {
            return Err(AgentError::Validation("rule_id is too long".into()));
        }

        let mut allowed_opts: HashSet<&str> = HashSet::new();
        allowed_opts.extend(provider_allowed_options(&provider));
        allowed_opts.extend(provider_allowed_options(&effective));
        let mut clean_opts = Map::new();
        for (name, val) in &request.options {
            if !allowed_opts.contains(name.as_str()) {
                return Err(AgentError::Validation(format!(
                    "unknown option '{}' for provider {provider}",
                    truncate_chars(name, 40)
                )));
            }
            let Some(s) = val.as_str() else {
                return Err(AgentError::Validation(format!(
                    "option {name} must be a short string"
                )));
            };
            if s.chars().count() > 80 {
                return Err(AgentError::Validation(format!(
                    "option {name} must be a short string"
                )));
            }
            if name == "model" && !MODEL_RE.is_match(s) {
                return Err(AgentError::Validation(
                    "model contains unsupported characters".into(),
                ));
            }
            if name == "script" && !MOCK_SCRIPTS.contains(&s) {
                return Err(AgentError::Validation(format!(
                    "script must be one of {}",
                    MOCK_SCRIPTS.join(", ")
                )));
            }
            clean_opts.insert(name.clone(), Value::String(s.to_string()));
        }

        let caps = self.capabilities(&provider, &request.profile);
        let effective_caps = self.capabilities(&effective, &request.profile);
        let repos = Self::repo_paths(config);
        let mut repo = request.repo.clone();
        let mut cwd = request.cwd.clone();
        let mut parent: Option<AgentSession> = None;
        let mut internal = Map::new();
        internal.insert("effective_provider".into(), Value::String(effective));
        internal.insert("options".into(), Value::Object(clean_opts));

        if !request.resume_of.is_empty() {
            if !effective_caps.resume {
                return Err(AgentError::Unsupported(
                    "this provider cannot resume a session".into(),
                ));
            }
            let Some(p) = self.store.get(&request.resume_of) else {
                return Err(AgentError::Validation(
                    "resume_of must name a finished session of the same provider".into(),
                ));
            };
            if !is_terminal(&p.state)
                || p.provider != provider
                || p.profile != request.profile
                || p.external_id.is_empty()
            {
                return Err(AgentError::Validation(
                    "resume_of must name a finished session of the same provider".into(),
                ));
            }
            internal.insert(
                "resume_external_id".into(),
                Value::String(p.external_id.clone()),
            );
            if repo.is_empty() && cwd.is_empty() {
                repo = p.repo.clone();
                cwd = p.cwd.clone();
                if !cwd.is_empty() && Self::inside_repos(&cwd, &repos).is_some() {
                    repo.clear();
                } else if !repo.is_empty() && repos.contains_key(&repo) {
                    cwd.clear();
                }
            }
            parent = Some(p);
        }

        if !repo.is_empty() && !cwd.is_empty() {
            return Err(AgentError::Validation(
                "give either repo or cwd, not both".into(),
            ));
        }

        if !cwd.is_empty() {
            if !Path::new(&cwd).is_absolute() {
                return Err(AgentError::Validation(
                    "cwd must be an absolute path".into(),
                ));
            }
            let resolved = std::fs::canonicalize(&cwd)
                .map_err(|_| AgentError::Validation("cwd cannot be resolved".into()))?;
            let matched = repos
                .iter()
                .find(|(_, root)| resolved == **root || resolved.starts_with(root))
                .map(|(alias, _)| alias.clone());
            let Some(alias) = matched else {
                return Err(AgentError::Validation(
                    "cwd must be inside a configured repo (agents.repos)".into(),
                ));
            };
            repo = alias;
            cwd = resolved.to_string_lossy().into_owned();
        } else if !repo.is_empty() {
            let Some(root) = repos.get(&repo) else {
                return Err(AgentError::Validation(format!(
                    "unknown repo '{}'",
                    truncate_chars(&repo, 40)
                )));
            };
            cwd = root.to_string_lossy().into_owned();
        } else {
            let default_repo = config.field_str("agent_default_repo").unwrap_or_default();
            if !default_repo.is_empty() {
                if let Some(root) = repos.get(default_repo) {
                    repo = default_repo.to_string();
                    cwd = root.to_string_lossy().into_owned();
                }
            }
        }

        if caps.needs_cwd {
            if cwd.is_empty() {
                return Err(AgentError::Validation(
                    "choose a repo for this provider (agents.repos)".into(),
                ));
            }
            if !Path::new(&cwd).is_dir() {
                return Err(AgentError::Validation(
                    "the repo folder does not exist".into(),
                ));
            }
        }

        let title = if !request.title.is_empty() {
            request.title.clone()
        } else {
            one_line_title(&request.prompt, 80)
        };
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(AgentError::Validation(format!(
                "title is too long (max {MAX_TITLE_CHARS} characters)"
            )));
        }

        let timeout = request
            .timeout_seconds
            .unwrap_or_else(|| config.field_i64("agent_timeout_seconds").unwrap_or(1800));
        if !(MIN_TIMEOUT_SECONDS..=MAX_TIMEOUT_SECONDS).contains(&timeout) {
            return Err(AgentError::Validation(format!(
                "timeout_seconds must be {MIN_TIMEOUT_SECONDS} to {MAX_TIMEOUT_SECONDS}"
            )));
        }

        internal.insert("digest".into(), Value::String(request.digest()));
        let session_id = if !request.id.is_empty() {
            request.id.clone()
        } else {
            new_session_id()
        };
        let parent_id = parent.as_ref().map(|p| p.id.clone()).unwrap_or_default();
        let root_id = parent
            .as_ref()
            .map(|p| {
                if !p.root_id.is_empty() {
                    p.root_id.clone()
                } else {
                    p.id.clone()
                }
            })
            .unwrap_or_else(|| session_id.clone());

        Ok(AgentSession {
            id: session_id,
            provider,
            profile: request.profile.clone(),
            state: "queued".to_string(),
            origin: request.origin.clone(),
            rule_id: request.rule_id.clone(),
            title: self.redactor.redact(&collapse_whitespace(&title)),
            prompt: self.redactor.redact(&request.prompt),
            repo,
            cwd,
            parent_id,
            root_id,
            external_id: String::new(),
            external_url: String::new(),
            sandbox,
            created_at: String::new(),
            started_at: None,
            updated_at: String::new(),
            finished_at: None,
            timeout_seconds: timeout,
            last_seq: 0,
            revision: 0,
            result_text: String::new(),
            result_truncated: false,
            error: None,
            usage: None,
            cancel_requested: false,
            internal,
            extra: Map::new(),
        })
    }

    pub fn launch(&self, body: &Value) -> Result<(AgentSession, bool), AgentError> {
        self.ensure_initialized();
        let config = self.config();
        if !config.field_bool("agents_enabled").unwrap_or(false) {
            return Err(AgentError::AgentsDisabled);
        }
        let request = LaunchRequest::from_value(body)?;
        let created = {
            let _guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !request.id.is_empty() {
                if let Some(existing) = self.store.get(&request.id) {
                    let stored_digest = existing
                        .internal
                        .get("digest")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if stored_digest == request.digest() {
                        return Ok((existing, false));
                    }
                    return Err(AgentError::IdConflict(
                        "a session with this id exists with a different request".into(),
                    ));
                }
            }
            let session = self.build_session(&request, &config)?;
            let readiness = self.readiness(session.effective_provider(), &session.profile, false);
            if !readiness.ready {
                return Err(AgentError::ProviderNotReady(readiness));
            }
            let max_concurrent =
                config.field_i64("agent_max_concurrent").unwrap_or(2).max(1) as usize;
            let max_queued = config.field_i64("agent_max_queued").unwrap_or(8).max(0) as usize;
            let active_count = self
                .store
                .list()
                .iter()
                .filter(|s| s.state == "queued" || is_running_slot(&s.state))
                .count();
            if active_count >= max_concurrent + max_queued {
                return Err(AgentError::QueueFull);
            }
            self.store.create(session)?
        };
        log::info!(
            "agent session {} queued (provider {}, origin {}, prompt {} chars)",
            created.id,
            created.provider,
            created.origin,
            created.prompt.chars().count()
        );
        self.notify_waiters();
        self.admit();
        Ok((created, true))
    }

    // -- admission and start --------------------------------------------------

    pub fn admit(&self) {
        let mut to_start: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.closed {
                return;
            }
            let config = self.config();
            let max_concurrent =
                config.field_i64("agent_max_concurrent").unwrap_or(2).max(1) as usize;
            let sessions = self.store.list();
            let mut running = sessions
                .iter()
                .filter(|s| is_running_slot(&s.state))
                .count();
            for session in sessions.into_iter().filter(|s| s.state == "queued") {
                if running >= max_concurrent {
                    break;
                }
                let readiness =
                    self.readiness(session.effective_provider(), &session.profile, false);
                let fail_error = if !readiness.ready {
                    Some(SessionError {
                        code: "provider_not_ready".to_string(),
                        message: readiness.detail,
                    })
                } else if self
                    .capabilities(&session.provider, &session.profile)
                    .needs_cwd
                    && !Path::new(&session.cwd).is_dir()
                {
                    Some(SessionError {
                        code: "spawn_failed".to_string(),
                        message: "the repo folder does not exist".to_string(),
                    })
                } else {
                    None
                };
                if let Some(err) = fail_error {
                    let mut ev = Map::new();
                    ev.insert("code".into(), Value::String(err.code.clone()));
                    if self
                        .store
                        .transition(
                            &session.id,
                            "failed",
                            Some(&["queued"]),
                            ev,
                            SessionPatch {
                                error: Some(Some(err)),
                                ..Default::default()
                            },
                        )
                        .is_ok()
                    {
                        failed.push(session.id);
                    }
                    continue;
                }
                if self
                    .store
                    .transition(
                        &session.id,
                        "starting",
                        Some(&["queued"]),
                        Map::new(),
                        SessionPatch::default(),
                    )
                    .is_err()
                {
                    continue;
                }
                running += 1;
                let deadline =
                    Instant::now() + Duration::from_secs(session.timeout_seconds.max(1) as u64);
                state.tracked.insert(
                    session.id.clone(),
                    TrackedRun {
                        deadline,
                        next_poll: None,
                        base: None,
                        interval: None,
                        failures: 0,
                    },
                );
                to_start.push(session.id);
            }
            if !to_start.is_empty() {
                self.ensure_supervisor_locked(&mut state);
            }
        }
        if !to_start.is_empty() || !failed.is_empty() {
            self.notify_waiters();
        }
        for session_id in to_start {
            if self.inline_start {
                self.start_session(&session_id);
            } else if let Some(mgr) = self.arc_self() {
                let sid = session_id.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("lf-agents-start-{sid}"))
                    .spawn(move || mgr.start_session(&sid));
            }
        }
    }

    fn start_session(&self, session_id: &str) {
        let Some(session) = self.store.get(session_id) else {
            return;
        };
        if session.state != "starting" {
            return;
        }
        let Some(weak) = self.arc_self().map(|m| Arc::downgrade(&m)) else {
            return;
        };
        let sink: Arc<dyn EventSink> = Arc::new(SessionSink {
            manager: weak,
            session_id: session_id.to_string(),
        });
        let config = self.config();
        let provider = match self.provider_for(session.effective_provider(), &session.profile) {
            Ok(p) => self.pin_provider(session_id, p, &config),
            Err(err) => {
                self.finish_session(
                    session_id,
                    "failed",
                    "",
                    Some(SessionError {
                        code: "spawn_failed".to_string(),
                        message: err.detail(),
                    }),
                );
                return;
            }
        };
        if let Err(exc) = provider.start(&config, &session, sink) {
            let code = if exc.code == "internal" {
                "spawn_failed".to_string()
            } else {
                exc.code
            };
            self.finish_session(
                session_id,
                "failed",
                "",
                Some(SessionError {
                    code,
                    message: exc.message,
                }),
            );
            return;
        }
        let Some(mut current) = self.store.get(session_id) else {
            return;
        };
        if current.state == "starting" {
            match self.store.transition(
                session_id,
                "running",
                Some(&["starting"]),
                Map::new(),
                SessionPatch::default(),
            ) {
                Ok(updated) => {
                    log::info!("agent session {session_id} running");
                    current = updated;
                }
                Err(_) => {
                    if let Some(latest) = self.store.get(session_id) {
                        current = latest;
                    }
                }
            }
        }
        if matches!(
            current.state.as_str(),
            "cancelling" | "cancelled" | "timed_out"
        ) {
            self.stop_quietly(provider.as_ref(), &current, &config);
        }
        let caps = self.capabilities(current.effective_provider(), &current.profile);
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tracked) = state.tracked.get_mut(session_id) {
                if caps.kind == "cloud" && is_active(&current.state) {
                    let base = clamp_delay_secs(
                        if current.effective_provider() == "mock" {
                            self.ctx.mock_poll_seconds
                        } else {
                            config.field_i64("agent_poll_seconds").unwrap_or(10) as f64
                        },
                        1.0,
                        MAX_POLL_BACKOFF,
                    );
                    tracked.base = Some(base);
                    tracked.interval = Some(base);
                    tracked.next_poll = Some(Instant::now() + Duration::from_secs_f64(base));
                    self.cond.notify_all();
                }
            }
        }
        self.notify_waiters();
    }

    fn stop_quietly(&self, provider: &dyn AgentProvider, session: &AgentSession, config: &Config) {
        if provider.id() == "claude" {
            provider.stop(session);
        } else if provider.capabilities(config).cancel {
            if let Err(err) = provider.cancel(config, session, Arc::new(NullSink)) {
                log::warn!(
                    "agent session {}: stopping the provider failed ({})",
                    session.id,
                    err.code
                );
            }
        }
    }

    // -- terminal -------------------------------------------------------------

    pub fn finish_session(
        &self,
        session_id: &str,
        target_state: &str,
        result_text: &str,
        error: Option<SessionError>,
    ) -> bool {
        if !is_terminal(target_state) {
            return false;
        }
        let Some(session) = self.store.get(session_id) else {
            return false;
        };
        if is_terminal(&session.state) {
            return false;
        }
        let mut patch = SessionPatch::default();
        if !result_text.is_empty() {
            let redacted = self.redactor.redact(result_text);
            let truncated = redacted.chars().count() > MAX_RESULT_CHARS;
            patch.result_text = Some(truncate_chars(&redacted, MAX_RESULT_CHARS));
            patch.result_truncated = Some(truncated);
        }
        let mut event_data = Map::new();
        let mut logged_code = None;
        if let Some(err) = error {
            let code = if is_error_code(&err.code) {
                err.code
            } else {
                "internal".to_string()
            };
            let msg_src = if err.message.is_empty() {
                code.as_str()
            } else {
                err.message.as_str()
            };
            let message = truncate_chars(&self.redactor.redact(msg_src), MAX_ERROR_CHARS);
            let mut err_ev = Map::new();
            err_ev.insert("code".into(), Value::String(code.clone()));
            let limit = max_output_bytes(&self.config());
            if self
                .store
                .append_event(
                    session_id,
                    "error",
                    "system",
                    &message,
                    None,
                    err_ev,
                    Some(limit),
                )
                .is_err()
            {
                return false;
            }
            event_data.insert("code".into(), Value::String(code.clone()));
            logged_code = Some(code.clone());
            patch.error = Some(Some(SessionError { code, message }));
        }
        if session.state == "starting" && matches!(target_state, "completed" | "timed_out") {
            let _ = self.store.transition(
                session_id,
                "running",
                Some(&["starting"]),
                Map::new(),
                SessionPatch::default(),
            );
        }
        if self
            .store
            .transition(session_id, target_state, None, event_data, patch)
            .is_err()
        {
            return false;
        }
        if let Some(code) = logged_code {
            log::info!(
                "agent session {session_id} {target_state} (provider {}, {code})",
                session.provider
            );
        } else {
            log::info!(
                "agent session {session_id} {target_state} (provider {})",
                session.provider
            );
        }
        self.on_terminal(session_id);
        true
    }

    fn on_terminal(&self, session_id: &str) {
        let (removed, provider) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.tracked.remove(session_id);
            let provider = state.session_providers.remove(session_id);
            self.cond.notify_all();
            let max_sessions = self
                .config()
                .field_i64("agent_max_sessions")
                .unwrap_or(200)
                .max(1) as usize;
            (self.store.prune(max_sessions), provider)
        };
        if let Some(p) = provider {
            p.forget_session(session_id);
        }
        if !removed.is_empty() {
            log::info!("pruned {} old agent session(s)", removed.len());
        }
        self.notify_waiters();
        self.admit();
    }

    // -- operations -----------------------------------------------------------

    pub fn cancel(&self, session_id: &str) -> Result<AgentSession, AgentError> {
        for _ in 0..3 {
            let session = self.store.require(session_id)?;
            if matches!(session.state.as_str(), "cancelling" | "cancelled") {
                return Ok(session);
            }
            if is_terminal(&session.state) {
                return Err(AgentError::session_conflict(
                    session_id,
                    session.state,
                    &["queued", "starting", "running", "waiting_input"],
                ));
            }
            if matches!(session.state.as_str(), "queued" | "starting") {
                let expect = [session.state.as_str()];
                if self
                    .store
                    .transition(
                        session_id,
                        "cancelled",
                        Some(&expect),
                        Map::new(),
                        SessionPatch {
                            cancel_requested: Some(true),
                            ..Default::default()
                        },
                    )
                    .is_err()
                {
                    continue;
                }
                log::info!("agent session {session_id} cancelled");
                self.on_terminal(session_id);
                return self.store.require(session_id);
            }
            if self
                .store
                .transition(
                    session_id,
                    "cancelling",
                    Some(&["running", "waiting_input"]),
                    Map::new(),
                    SessionPatch {
                        cancel_requested: Some(true),
                        ..Default::default()
                    },
                )
                .is_err()
            {
                continue;
            }
            self.notify_waiters();
            let current = self.store.require(session_id)?;
            let weak = self
                .arc_self()
                .map(|m| Arc::downgrade(&m))
                .unwrap_or_default();
            let sink: Arc<dyn EventSink> = Arc::new(SessionSink {
                manager: weak,
                session_id: session_id.to_string(),
            });
            if !self.session_capabilities(&current).cancel {
                sink.output(
                    "system",
                    "the remote run was not stopped: the provider has no cancel operation",
                );
                self.finish_session(session_id, "cancelled", "", None);
                return self.store.require(session_id);
            }
            let config = self.config();
            match self
                .session_provider(&current)
                .map_err(|e| ProviderError::new("cancel_failed", e.detail()))
                .and_then(|p| p.cancel(&config, &current, sink))
            {
                Ok(()) => {}
                Err(exc) => {
                    self.finish_session(
                        session_id,
                        "failed",
                        "",
                        Some(SessionError {
                            code: "cancel_failed".to_string(),
                            message: exc.message,
                        }),
                    );
                }
            }
            return self.store.require(session_id);
        }
        let current = self.store.require(session_id)?;
        Err(AgentError::session_conflict(
            session_id,
            current.state,
            &["running"],
        ))
    }

    pub fn send_message(
        &self,
        session_id: &str,
        text: Option<&str>,
    ) -> Result<(AgentSession, AgentEvent), AgentError> {
        let config = self.config();
        if !config.field_bool("agents_enabled").unwrap_or(false) {
            return Err(AgentError::AgentsDisabled);
        }
        let Some(text) = text else {
            return Err(AgentError::Validation(
                "text must be a non-empty string".into(),
            ));
        };
        if text.trim().is_empty() {
            return Err(AgentError::Validation(
                "text must be a non-empty string".into(),
            ));
        }
        if text.chars().count() > MAX_PROMPT_CHARS {
            return Err(AgentError::PromptTooLong(format!(
                "message is too long (max {MAX_PROMPT_CHARS} characters)"
            )));
        }
        let session = self.store.require(session_id)?;
        if !self.session_capabilities(&session).live_message {
            return Err(AgentError::Unsupported(
                "this provider does not accept follow-up messages".into(),
            ));
        }
        if !matches!(session.state.as_str(), "running" | "waiting_input") {
            return Err(AgentError::session_conflict(
                session_id,
                session.state,
                &["running", "waiting_input"],
            ));
        }
        let weak = self
            .arc_self()
            .map(|m| Arc::downgrade(&m))
            .unwrap_or_default();
        let sink: Arc<dyn EventSink> = Arc::new(SessionSink {
            manager: weak,
            session_id: session_id.to_string(),
        });
        let provider = self.session_provider(&session)?;
        if let Err(exc) = provider.send_message(&config, &session, text, sink) {
            return Err(AgentError::Upstream {
                code: exc.code,
                message: self.redactor.redact(&exc.message),
            });
        }
        let event = self
            .store
            .append_event(
                session_id,
                "message",
                "user",
                &self.redactor.redact(text),
                None,
                Map::new(),
                None,
            )?
            .ok_or_else(|| AgentError::Internal("could not record message event".into()))?;
        if session.state == "waiting_input" {
            let _ = self.store.transition(
                session_id,
                "running",
                Some(&["waiting_input"]),
                Map::new(),
                SessionPatch::default(),
            );
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tracked) = state.tracked.get_mut(session_id) {
                if let Some(base) = tracked.base {
                    tracked.interval = Some(base);
                    tracked.next_poll = Some(Instant::now());
                    self.cond.notify_all();
                }
            }
        }
        self.notify_waiters();
        Ok((self.store.require(session_id)?, event))
    }

    pub fn delete(&self, session_id: &str) -> Result<(), AgentError> {
        if !self.store.delete(session_id, true)? {
            return Err(AgentError::NotFound(format!(
                "no agent session {session_id}"
            )));
        }
        self.notify_waiters();
        Ok(())
    }

    // -- supervisor -----------------------------------------------------------

    fn ensure_supervisor_locked(&self, state: &mut ManagerState) {
        if !self.supervise || state.closed {
            return;
        }
        if state.supervisor_running {
            self.cond.notify_all();
            return;
        }
        let Some(mgr) = self.arc_self() else {
            return;
        };
        state.supervisor_running = true;
        if let Err(err) = std::thread::Builder::new()
            .name("lf-agents-supervisor".to_string())
            .spawn(move || mgr.supervise_loop())
        {
            state.supervisor_running = false;
            log::error!("could not spawn agent supervisor thread: {err}");
        }
    }

    fn due_locked(state: &ManagerState, now: Instant) -> Vec<(bool, String)> {
        let mut due = Vec::new();
        for (sid, tracked) in &state.tracked {
            if tracked.deadline <= now {
                due.push((true, sid.clone()));
            } else if tracked.next_poll.is_some_and(|t| t <= now) {
                due.push((false, sid.clone()));
            }
        }
        due
    }

    fn next_wake_locked(state: &ManagerState) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for tracked in state.tracked.values() {
            earliest = Some(match earliest {
                Some(cur) => cur.min(tracked.deadline),
                None => tracked.deadline,
            });
            if let Some(poll) = tracked.next_poll {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(poll),
                    None => poll,
                });
            }
        }
        earliest
    }

    fn supervise_loop(&self) {
        let mut guard = SupervisorGuard {
            manager: self,
            armed: true,
        };
        loop {
            let due = {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.closed || state.tracked.is_empty() {
                    state.supervisor_running = false;
                    guard.armed = false;
                    return;
                }
                let now = Instant::now();
                let due = Self::due_locked(&state, now);
                if due.is_empty() {
                    if let Some(wake) = Self::next_wake_locked(&state) {
                        let wait = wake.saturating_duration_since(now);
                        drop(self.cond.wait_timeout(state, wait));
                    } else {
                        drop(self.cond.wait(state));
                    }
                    continue;
                }
                due
            };
            self.run_due(due);
        }
    }

    /// Drive any due expirations or polls immediately (for deterministic tests).
    pub fn tick(&self) -> usize {
        let due = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            Self::due_locked(&state, Instant::now())
        };
        let n = due.len();
        self.run_due(due);
        n
    }

    /// Force-poll every tracked active cloud session immediately (for tests).
    pub fn poll_all_now(&self) -> usize {
        let ids: Vec<String> = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state
                .tracked
                .iter()
                .filter(|(_, t)| t.next_poll.is_some())
                .map(|(id, _)| id.clone())
                .collect()
        };
        let n = ids.len();
        for sid in ids {
            self.poll_session(&sid);
        }
        n
    }

    fn run_due(&self, due: Vec<(bool, String)>) {
        for (is_expire, session_id) in due {
            if is_expire {
                self.expire_session(&session_id);
            } else {
                self.poll_session(&session_id);
            }
        }
    }

    fn forget(&self, session_id: &str) {
        let provider = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.tracked.remove(session_id);
            state.session_providers.remove(session_id)
        };
        if let Some(p) = provider {
            p.forget_session(session_id);
        }
    }

    fn expire_session(&self, session_id: &str) {
        let Some(session) = self.store.get(session_id) else {
            self.forget(session_id);
            return;
        };
        if !is_active(&session.state) {
            self.forget(session_id);
            return;
        }
        if session.state == "cancelling" {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tracked) = state.tracked.get_mut(session_id) {
                tracked.deadline = Instant::now() + Duration::from_secs_f64(MAX_POLL_BACKOFF);
            }
            return;
        }
        let provider = self.session_provider(&session).ok();
        let ended = self.finish_session(
            session_id,
            "timed_out",
            "",
            Some(SessionError {
                code: "timeout".to_string(),
                message: format!("no result within {} s", session.timeout_seconds),
            }),
        );
        if ended {
            if let Some(provider) = provider {
                let latest = self.store.get(session_id).unwrap_or(session);
                self.stop_quietly(provider.as_ref(), &latest, &self.config());
            }
        }
    }

    fn poll_session(&self, session_id: &str) {
        let Some(session) = self.store.get(session_id) else {
            self.forget(session_id);
            return;
        };
        if is_terminal(&session.state) {
            self.forget(session_id);
            return;
        }
        let (prev_failures, prev_interval) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(tracked) = state.tracked.get_mut(session_id) else {
                return;
            };
            tracked.next_poll = None;
            (tracked.failures, tracked.interval)
        };
        if !matches!(session.state.as_str(), "running" | "waiting_input") {
            return;
        }
        let before = (session.state.clone(), session.last_seq);
        let weak = self
            .arc_self()
            .map(|m| Arc::downgrade(&m))
            .unwrap_or_default();
        let sink: Arc<dyn EventSink> = Arc::new(SessionSink {
            manager: weak,
            session_id: session_id.to_string(),
        });
        let config = self.config();
        let mut retry_after: Option<f64> = None;
        let mut returned: Option<f64> = None;
        let mut failures = prev_failures;

        let poll_res = self
            .session_provider(&session)
            .map_err(|e| ProviderError::new("internal", e.detail()))
            .and_then(|p| p.poll(&config, &session, sink));

        match poll_res {
            Ok(interval) => {
                returned = interval;
                failures = 0;
            }
            Err(exc) => {
                if exc.code == "rate_limited" {
                    retry_after = Some(
                        exc.retry_after
                            .unwrap_or_else(|| prev_interval.unwrap_or(1.0) * 2.0),
                    );
                } else if exc.retryable {
                    failures += 1;
                    if failures >= MAX_POLL_FAILURES {
                        self.finish_session(
                            session_id,
                            "failed",
                            "",
                            Some(SessionError {
                                code: "upstream_error".to_string(),
                                message: format!("{} ({failures} attempts)", exc.message),
                            }),
                        );
                        return;
                    }
                } else {
                    self.finish_session(
                        session_id,
                        "failed",
                        "",
                        Some(SessionError {
                            code: exc.code,
                            message: exc.message,
                        }),
                    );
                    return;
                }
            }
        }

        let Some(after) = self.store.get(session_id) else {
            return;
        };
        if is_terminal(&after.state) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tracked) = state.tracked.get_mut(session_id) {
            tracked.failures = failures;
            let base = clamp_delay_secs(
                returned.or(tracked.base).unwrap_or(1.0),
                1.0,
                MAX_POLL_BACKOFF,
            );
            tracked.base = Some(base);
            let interval = if let Some(ra) = retry_after {
                clamp_delay_secs(ra, base, MAX_RETRY_AFTER_SECONDS)
            } else if (after.state, after.last_seq) == before {
                clamp_delay_secs(
                    tracked.interval.unwrap_or(base).max(base) * 1.5,
                    base,
                    MAX_POLL_BACKOFF,
                )
            } else {
                base
            };
            tracked.interval = Some(interval);
            tracked.next_poll = Some(Instant::now() + Duration::from_secs_f64(interval));
            self.cond.notify_all();
        }
    }

    pub fn supervisor_alive(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .supervisor_running
    }

    // -- recovery / shutdown --------------------------------------------------

    fn recover(&self) {
        let now_wall = chrono::Utc::now().timestamp() as f64;
        let config = self.config();
        let mut reattached = 0usize;
        for session in self.store.list() {
            if !is_active(&session.state) {
                continue;
            }
            let caps = self.capabilities(session.effective_provider(), &session.profile);
            if matches!(session.state.as_str(), "queued" | "starting" | "cancelling")
                || !caps.reattach
            {
                let mut ev = Map::new();
                ev.insert("code".into(), Value::String("interrupted".into()));
                let _ = self.store.transition(
                    &session.id,
                    "failed",
                    None,
                    ev,
                    SessionPatch {
                        error: Some(Some(SessionError {
                            code: "interrupted".to_string(),
                            message: "LocalFlow restarted while this session was active"
                                .to_string(),
                        })),
                        ..Default::default()
                    },
                );
                continue;
            }
            let started = session
                .started_at
                .as_deref()
                .and_then(parse_utc_ts)
                .unwrap_or(now_wall);
            let remaining = clamp_delay_secs(
                session.timeout_seconds as f64 - (now_wall - started),
                0.0,
                MAX_TIMEOUT_SECONDS as f64,
            );
            let base = clamp_delay_secs(
                if session.effective_provider() == "mock" {
                    self.ctx.mock_poll_seconds
                } else {
                    config.field_i64("agent_poll_seconds").unwrap_or(10) as f64
                },
                1.0,
                MAX_POLL_BACKOFF,
            );
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.tracked.insert(
                    session.id.clone(),
                    TrackedRun {
                        deadline: Instant::now() + Duration::from_secs_f64(remaining),
                        next_poll: Some(Instant::now()),
                        base: Some(base),
                        interval: Some(base),
                        failures: 0,
                    },
                );
            }
            if let Ok(p) = self.provider_for(session.effective_provider(), &session.profile) {
                self.pin_provider(&session.id, p, &config);
            }
            reattached += 1;
        }
        if reattached > 0 {
            log::info!("re-attached {reattached} agent session(s)");
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.ensure_supervisor_locked(&mut state);
        }
        self.admit();
    }

    pub fn shutdown(&self) {
        let (was_closed, providers) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let was_closed = state.closed;
            state.closed = true;
            self.cond.notify_all();
            let providers: Vec<Arc<dyn AgentProvider>> =
                state.providers.values().map(|(_, p)| p.clone()).collect();
            (was_closed, providers)
        };
        if !was_closed && self.initialized.load(Ordering::Acquire) {
            if self.owns_dir.load(Ordering::Acquire) {
                for session in self.store.list() {
                    if is_active(&session.state)
                        && !self
                            .capabilities(session.effective_provider(), &session.profile)
                            .reattach
                    {
                        let mut ev = Map::new();
                        ev.insert("code".into(), Value::String("interrupted".into()));
                        let _ = self.store.transition(
                            &session.id,
                            "failed",
                            None,
                            ev,
                            SessionPatch {
                                error: Some(Some(SessionError {
                                    code: "interrupted".to_string(),
                                    message: "LocalFlow stopped".to_string(),
                                })),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            for provider in providers {
                provider.close();
            }
        }
        self.owner_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        self.notify_waiters();
    }

    // -- queries --------------------------------------------------------------

    pub fn status(&self) -> Value {
        let config = self.config();
        let entries = config.field_str_list("agent_repos").unwrap_or_default();
        let repos: Vec<Value> = parse_repos(&entries)
            .into_iter()
            .map(|(alias, path)| {
                let exists = expand_tilde(&path).is_dir();
                json!({
                    "alias": alias,
                    "path": path,
                    "exists": exists,
                })
            })
            .collect();
        json!({
            "api_version": crate::models::API_VERSION,
            "enabled": config.field_bool("agents_enabled").unwrap_or(false),
            "hot_commands": config.field_bool("agent_hot_commands").unwrap_or(false),
            "sandbox": config.field_bool("agent_sandbox").unwrap_or(false),
            "allow_remote": config.field_bool("agent_allow_remote").unwrap_or(false),
            "default_provider": config.field_str("agent_default_provider").unwrap_or("claude"),
            "default_repo": config.field_str("agent_default_repo").unwrap_or(""),
            "repos": repos,
            "limits": {
                "max_concurrent": config.field_i64("agent_max_concurrent").unwrap_or(2),
                "max_queued": config.field_i64("agent_max_queued").unwrap_or(8),
                "max_prompt_chars": MAX_PROMPT_CHARS,
                "max_wait_seconds": 25,
            },
            "counts": self.store.counts(),
            "revision": self.store.revision(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_sessions(
        &self,
        states: Option<&HashSet<String>>,
        provider: &str,
        origin: &str,
        root_id: &str,
        q: &str,
        limit: usize,
        before: &str,
    ) -> Result<(Vec<AgentSession>, Option<String>), AgentError> {
        let mut sessions = self.store.list();
        if let Some(states) = states {
            sessions.retain(|s| states.contains(&s.state));
        }
        if !provider.is_empty() {
            sessions.retain(|s| s.provider == provider);
        }
        if !origin.is_empty() {
            sessions.retain(|s| s.origin == origin);
        }
        if !root_id.is_empty() {
            sessions.retain(|s| s.root_id == root_id);
        }
        if !q.is_empty() {
            let needle = caseless::default_case_fold_str(q);
            sessions.retain(|s| caseless::default_case_fold_str(&s.title).contains(&needle));
        }
        sessions.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        if !before.is_empty() {
            let cursor = decode_cursor(before)?;
            sessions.retain(|s| {
                (s.created_at.as_str(), s.id.as_str()) < (cursor.0.as_str(), cursor.1.as_str())
            });
        }
        let has_more = sessions.len() > limit;
        let page: Vec<AgentSession> = sessions.into_iter().take(limit).collect();
        let next_cursor = if has_more {
            page.last().map(|s| encode_cursor(&s.created_at, &s.id))
        } else {
            None
        };
        Ok((page, next_cursor))
    }
}

fn parse_utc_ts(value: &str) -> Option<f64> {
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|dt| dt.and_utc().timestamp() as f64)
}

fn expand_tilde(path: &str) -> PathBuf {
    lf_core::home::expand_user(Path::new(path)).unwrap_or_else(|_| PathBuf::from(path))
}
