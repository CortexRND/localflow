//! Dictation-side seam: match a live transcript against hot-command rules and
//! enqueue the launch asynchronously without ever blocking the dictation worker.
//! Port of `localflow/agents/handoff.py`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lf_core::config::Config;
use lf_core::dictionary::apply_replacements;
use lf_core::formatting::apply_spoken_formatting;
use lf_runtime::pipeline::{HotCommandHook, Vocabulary};
use serde_json::{json, Value};

use crate::hotcommands::{self, config_repos, CompiledRules, HotCommandMatch};
use crate::manager::AgentManager;
use crate::models::new_session_id;
use crate::providers::BUILTIN_PROVIDERS;
use crate::store::HotCommandStore;

pub const COOLDOWN_SECONDS: f64 = 3.0;
pub const QUEUE_SIZE: usize = 8;
pub const POST_TIMEOUT_SECONDS: u64 = 5;
pub const IDLE_SECONDS: u64 = 30;

/// How matched hot commands are delivered: directly into an in-process
/// [`AgentManager`] or over loopback HTTP when an external server owns the port.
pub enum LaunchTarget {
    InProcess(Arc<AgentManager>),
    Http {
        base_url: Arc<dyn Fn() -> String + Send + Sync>,
        token: Arc<dyn Fn() -> String + Send + Sync>,
    },
}

impl LaunchTarget {
    pub fn loopback_http(config_reader: Arc<dyn Fn() -> Config + Send + Sync>) -> Self {
        let base_url: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(move || {
            let cfg = config_reader();
            let host = cfg.field_str("server_host").unwrap_or("127.0.0.1");
            let port = u16::try_from(cfg.field_i64("server_port").unwrap_or(8756)).unwrap_or(8756);
            lf_server::server_url::base_url(host, port)
        });
        let token: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| {
            lf_core::apitoken::try_token_path()
                .ok()
                .and_then(|p| lf_core::apitoken::load_at(&p).ok())
                .unwrap_or_default()
        });
        Self::Http { base_url, token }
    }

    fn deliver(&self, payload: &Value) -> bool {
        let session_id = payload
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let prompt_len = payload
            .get("prompt")
            .and_then(Value::as_str)
            .map(|s| s.chars().count())
            .unwrap_or(0);
        match self {
            LaunchTarget::InProcess(manager) => match manager.launch(payload) {
                Ok(_) => {
                    log::info!(
                        "hot command launched session {session_id} (provider {provider}, prompt {prompt_len} chars)"
                    );
                    true
                }
                Err(err) => {
                    log::warn!(
                        "hot command not launched: {} (session {session_id}, provider {provider}, prompt {prompt_len} chars)",
                        err.code()
                    );
                    false
                }
            },
            LaunchTarget::Http { base_url, token } => {
                let url = format!("{}/api/agents/sessions", base_url().trim_end_matches('/'));
                let tok = token();
                let client = match reqwest::blocking::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(POST_TIMEOUT_SECONDS))
                    .build()
                {
                    Ok(c) => c,
                    Err(_) => return false,
                };
                for attempt in 0..2 {
                    let mut req = client.post(&url).json(payload);
                    if !tok.is_empty() {
                        req = req.header("X-Localflow-Token", &tok);
                    }
                    match req.send() {
                        Ok(resp) => {
                            let status = resp.status().as_u16();
                            if status == 200 || status == 202 {
                                log::info!(
                                    "hot command launched session {session_id} (provider {provider}, prompt {prompt_len} chars)"
                                );
                                return true;
                            }
                            let code = resp
                                .json::<Value>()
                                .ok()
                                .and_then(|v| {
                                    v.get("code").and_then(Value::as_str).map(String::from)
                                })
                                .unwrap_or_default();
                            log::warn!(
                                "hot command not launched: HTTP {status} {code} (session {session_id}, provider {provider}, prompt {prompt_len} chars)"
                            );
                            return false;
                        }
                        Err(err) => {
                            if attempt == 1 {
                                log::warn!(
                                    "hot command not launched: server unreachable ({err}; session {session_id}, provider {provider}, prompt {prompt_len} chars)"
                                );
                                return false;
                            }
                        }
                    }
                }
                false
            }
        }
    }
}

struct QueueState {
    items: VecDeque<(Value, bool)>, // (payload, sounds_enabled)
    worker_running: bool,
    in_flight: usize,
}

struct AsyncLauncher {
    target: Arc<LaunchTarget>,
    play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    idle_timeout: Duration,
}

impl AsyncLauncher {
    fn new(target: LaunchTarget, play_sound: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        Self {
            target: Arc::new(target),
            play_sound,
            queue: Arc::new((
                Mutex::new(QueueState {
                    items: VecDeque::new(),
                    worker_running: false,
                    in_flight: 0,
                }),
                Condvar::new(),
            )),
            idle_timeout: Duration::from_secs(IDLE_SECONDS),
        }
    }

    fn submit(&self, matched: &HotCommandMatch, sounds_enabled: bool) -> Option<String> {
        let session_id = new_session_id();
        let mut payload = json!({
            "id": session_id,
            "provider": matched.provider,
            "prompt": matched.prompt,
            "origin": "hot_command",
            "rule_id": matched.rule_id,
        });
        if let Some(obj) = payload.as_object_mut() {
            if !matched.profile.is_empty() {
                obj.insert("profile".into(), Value::String(matched.profile.clone()));
            }
            if !matched.repo.is_empty() {
                obj.insert("repo".into(), Value::String(matched.repo.clone()));
            }
        }
        let (lock, cond) = &*self.queue;
        let spawn = {
            let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
            if state.items.len() >= QUEUE_SIZE {
                log::warn!("hot command dropped: launch queue full (session {session_id})");
                return None;
            }
            state.items.push_back((payload, sounds_enabled));
            cond.notify_one();
            if !state.worker_running {
                state.worker_running = true;
                true
            } else {
                false
            }
        };
        if spawn {
            let queue = self.queue.clone();
            let target = self.target.clone();
            let play = self.play_sound.clone();
            let idle = self.idle_timeout;
            let _ = std::thread::Builder::new()
                .name("lf-agents-handoff".to_string())
                .spawn(move || run_launcher_worker(queue, target, play, idle));
        }
        Some(session_id)
    }

    fn join(&self, timeout: Duration) -> bool {
        let (lock, cond) = &*self.queue;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !state.items.is_empty() || state.in_flight > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = cond
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|p| p.into_inner());
            state = guard;
        }
        true
    }
}

fn run_launcher_worker(
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    target: Arc<LaunchTarget>,
    play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    idle_timeout: Duration,
) {
    let (lock, cond) = &*queue;
    loop {
        let next = {
            let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
            let mut item = state.items.pop_front();
            if item.is_none() {
                let (guard, _) = cond
                    .wait_timeout(state, idle_timeout)
                    .unwrap_or_else(|p| p.into_inner());
                state = guard;
                item = state.items.pop_front();
                if item.is_none() {
                    state.worker_running = false;
                    cond.notify_all();
                    return;
                }
            }
            state.in_flight += 1;
            item
        };
        if let Some((payload, sounds_enabled)) = next {
            let ok = target.deliver(&payload);
            if sounds_enabled {
                play_sound(if ok { "lock" } else { "error" });
            }
            let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
            state.in_flight = state.in_flight.saturating_sub(1);
            cond.notify_all();
        }
    }
}

type RulesCacheKey = (Option<(i128, u64)>, Vec<String>, String);

/// Implements [`lf_runtime::pipeline::HotCommandHook`] for live dictation jobs.
pub struct HotCommandInterceptor {
    store: HotCommandStore,
    launcher: AsyncLauncher,
    cache: Mutex<Option<(RulesCacheKey, CompiledRules)>>,
    last_launch: Mutex<Option<Instant>>,
    cooldown: Duration,
}

impl HotCommandInterceptor {
    pub fn in_process(
        manager: Arc<AgentManager>,
        play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        let store = HotCommandStore::new(manager.hot_commands.path().to_path_buf());
        Self::new(store, LaunchTarget::InProcess(manager), play_sound)
    }

    pub fn over_http(
        hot_commands_path: PathBuf,
        config_reader: Arc<dyn Fn() -> Config + Send + Sync>,
        play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        let store = HotCommandStore::new(hot_commands_path);
        Self::new(
            store,
            LaunchTarget::loopback_http(config_reader),
            play_sound,
        )
    }

    pub fn new(
        store: HotCommandStore,
        target: LaunchTarget,
        play_sound: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        Self {
            store,
            launcher: AsyncLauncher::new(target, play_sound),
            cache: Mutex::new(None),
            last_launch: Mutex::new(None),
            cooldown: Duration::from_secs_f64(COOLDOWN_SECONDS),
        }
    }

    pub fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    /// Wait until queued launches finish (for deterministic tests).
    pub fn join(&self, timeout: Duration) -> bool {
        self.launcher.join(timeout)
    }

    fn compiled_rules(&self, config: &Config) -> Option<CompiledRules> {
        let rules = self.store.list();
        if rules.is_empty() {
            return None;
        }
        let sig = self.store.signature();
        let repos_raw = config.field_str_list("agent_repos").unwrap_or_default();
        let default_repo = config
            .field_str("agent_default_repo")
            .unwrap_or_default()
            .to_string();
        let key = (sig, repos_raw, default_repo.clone());
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached_key, compiled)) = cache.as_ref() {
            if *cached_key == key {
                return Some(compiled.clone());
            }
        }
        let repos = config_repos(config);
        let compiled = hotcommands::compile_rules(&rules, &repos, &default_repo);
        *cache = Some((key, compiled.clone()));
        Some(compiled)
    }
}

impl HotCommandHook for HotCommandInterceptor {
    fn intercept(&self, raw_text: &str, config: &Config, vocab: &Vocabulary) -> bool {
        if raw_text.is_empty()
            || !config.field_bool("agents_enabled").unwrap_or(false)
            || !config.field_bool("agent_hot_commands").unwrap_or(false)
        {
            return false;
        }
        let Some(compiled) = self.compiled_rules(config) else {
            return false;
        };
        let spoken = config.field_bool("spoken_punctuation").unwrap_or(true);
        let transform = |text: &str| {
            let replaced = apply_replacements(text, &vocab.replacements);
            if spoken {
                apply_spoken_formatting(&replaced)
            } else {
                replaced
            }
        };
        let known = |id: &str| BUILTIN_PROVIDERS.contains(&id);
        let result = hotcommands::evaluate(raw_text, &compiled, Some(&transform), Some(&known));
        let Some(matched) = result.as_match() else {
            if matches!(result.reason.as_str(), "unknown_repo" | "unknown_provider") {
                log::warn!("hot command {} ignored: {}", result.rule_id, result.reason);
            }
            return false;
        };
        let now = Instant::now();
        {
            let mut last = self.last_launch.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = *last {
                if now.saturating_duration_since(prev) < self.cooldown {
                    log::info!(
                        "hot command {} ignored: repeated within {:.0} s",
                        matched.rule_id,
                        self.cooldown.as_secs_f64()
                    );
                    return false;
                }
            }
            *last = Some(now);
        }
        let sounds = config.field_bool("sounds_enabled").unwrap_or(true);
        self.launcher.submit(&matched, sounds);
        true
    }
}
