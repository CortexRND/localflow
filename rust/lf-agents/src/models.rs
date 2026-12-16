//! Provider-neutral data model, state machine, and error vocabulary
//! matching `docs/contracts/agents-api.v1.schema.json` and `localflow/agents/models.py`.

use std::collections::{BTreeMap, HashMap};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const API_VERSION: u32 = 1;
pub const MAX_PROMPT_CHARS: usize = 20_000;
pub const MAX_TITLE_CHARS: usize = 120;
pub const MAX_RESULT_CHARS: usize = 16 * 1024;
pub const MAX_EVENT_TEXT: usize = 8 * 1024;
pub const RESULT_PREVIEW_CHARS: usize = 200;
pub const MIN_TIMEOUT_SECONDS: i64 = 10;
pub const MAX_TIMEOUT_SECONDS: i64 = 86_400;

pub const ACTIVE_STATES: &[&str] = &[
    "queued",
    "starting",
    "running",
    "waiting_input",
    "cancelling",
];
pub const TERMINAL_STATES: &[&str] = &["completed", "failed", "cancelled", "timed_out"];
pub const STATES: &[&str] = &[
    "queued",
    "starting",
    "running",
    "waiting_input",
    "cancelling",
    "completed",
    "failed",
    "cancelled",
    "timed_out",
];
/// States that hold a concurrency slot.
pub const RUNNING_STATES: &[&str] = &["starting", "running", "waiting_input", "cancelling"];

pub const ERROR_CODES: &[&str] = &[
    "provider_not_ready",
    "spawn_failed",
    "exit_nonzero",
    "bad_output",
    "auth_failed",
    "rate_limited",
    "upstream_error",
    "network_error",
    "timeout",
    "interrupted",
    "cancel_failed",
    "internal",
];

pub const ORIGINS: &[&str] = &["api", "cli", "hot_command"];
pub const EVENT_STREAMS: &[&str] = &["agent", "stderr", "user", "system"];

pub fn is_valid_state(state: &str) -> bool {
    STATES.contains(&state)
}

pub fn is_active(state: &str) -> bool {
    ACTIVE_STATES.contains(&state)
}

pub fn is_terminal(state: &str) -> bool {
    TERMINAL_STATES.contains(&state)
}

pub fn is_running_slot(state: &str) -> bool {
    RUNNING_STATES.contains(&state)
}

pub fn is_error_code(code: &str) -> bool {
    ERROR_CODES.contains(&code)
}

/// Allowed state transitions (same table as Python `models.TRANSITIONS`).
pub fn transition_allowed(from: &str, to: &str) -> bool {
    match from {
        "queued" => matches!(to, "starting" | "cancelled" | "failed"),
        "starting" => matches!(to, "running" | "failed" | "cancelled" | "cancelling"),
        "running" => matches!(
            to,
            "waiting_input" | "completed" | "failed" | "timed_out" | "cancelling" | "cancelled"
        ),
        "waiting_input" => matches!(
            to,
            "running" | "completed" | "failed" | "timed_out" | "cancelling" | "cancelled"
        ),
        "cancelling" => matches!(to, "cancelled" | "failed"),
        _ => false,
    }
}

/// States that may transition into `to`, sorted alphabetically.
pub fn allowed_predecessors(to: &str) -> Vec<String> {
    let mut out: Vec<String> = STATES
        .iter()
        .copied()
        .filter(|from| transition_allowed(from, to))
        .map(String::from)
        .collect();
    out.sort();
    out
}

pub fn provider_allowed_options(provider: &str) -> &'static [&'static str] {
    match provider {
        "claude" => &["model"],
        "mock" => &["script"],
        _ => &[],
    }
}

pub fn utc_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn new_session_id() -> String {
    let mut bytes = [0u8; 6];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn new_short_id() -> String {
    let mut bytes = [0u8; 4];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

pub fn one_line_title(prompt: &str, limit: usize) -> String {
    truncate_chars(&collapse_whitespace(prompt), limit)
}

// -- errors -------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ProviderError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after: Option<f64>,
}

impl ProviderError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: if is_error_code(code) {
                code.to_string()
            } else {
                "internal".to_string()
            },
            message: message.into(),
            retryable: false,
            retry_after: None,
        }
    }

    pub fn retryable(code: &str, message: impl Into<String>, retry_after: Option<f64>) -> Self {
        Self {
            code: if is_error_code(code) {
                code.to_string()
            } else {
                "internal".to_string()
            },
            message: message.into(),
            retryable: true,
            retry_after,
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProviderError {}

#[derive(Debug, Clone)]
pub enum AgentError {
    Validation(String),
    PromptTooLong(String),
    LocalOnly,
    NotFound(String),
    AgentsDisabled,
    SessionConflict {
        session_id: String,
        current: String,
        expected: Vec<String>,
    },
    IdConflict(String),
    HotCommandConflict(String),
    ProviderNotReady(Readiness),
    Unsupported(String),
    QueueFull,
    SecretsUnavailable(String),
    Upstream {
        code: String,
        message: String,
    },
    Internal(String),
}

impl AgentError {
    pub fn session_conflict(
        session_id: impl Into<String>,
        current: impl Into<String>,
        expected: &[&str],
    ) -> Self {
        Self::SessionConflict {
            session_id: session_id.into(),
            current: current.into(),
            expected: expected.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::Validation(_) => StatusCode::BAD_REQUEST,
            Self::PromptTooLong(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::LocalOnly => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::AgentsDisabled
            | Self::SessionConflict { .. }
            | Self::IdConflict(_)
            | Self::HotCommandConflict(_)
            | Self::ProviderNotReady(_)
            | Self::Unsupported(_) => StatusCode::CONFLICT,
            Self::QueueFull => StatusCode::TOO_MANY_REQUESTS,
            Self::Upstream { .. } => StatusCode::BAD_GATEWAY,
            Self::SecretsUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> &str {
        match self {
            Self::Validation(_) => "validation",
            Self::PromptTooLong(_) => "prompt_too_long",
            Self::LocalOnly => "local_only",
            Self::NotFound(_) => "not_found",
            Self::AgentsDisabled => "agents_disabled",
            Self::SessionConflict { .. } => "session_conflict",
            Self::IdConflict(_) => "id_conflict",
            Self::HotCommandConflict(_) => "rule_conflict",
            Self::ProviderNotReady(_) => "provider_not_ready",
            Self::Unsupported(_) => "unsupported",
            Self::QueueFull => "queue_full",
            Self::SecretsUnavailable(_) => "secrets_unavailable",
            Self::Upstream { code, .. } => code.as_str(),
            Self::Internal(_) => "internal",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Validation(d)
            | Self::PromptTooLong(d)
            | Self::NotFound(d)
            | Self::IdConflict(d)
            | Self::HotCommandConflict(d)
            | Self::Unsupported(d)
            | Self::SecretsUnavailable(d)
            | Self::Internal(d) => d.clone(),
            Self::LocalOnly => {
                "This change is only allowed from this computer (agents.allow_remote is off)."
                    .to_string()
            }
            Self::AgentsDisabled => {
                "Agents are turned off; enable them in settings (agents.enabled).".to_string()
            }
            Self::SessionConflict {
                session_id,
                current,
                expected,
            } => {
                let exp = if expected.is_empty() {
                    "none".to_string()
                } else {
                    expected.join(", ")
                };
                format!(
                    "cannot change session {session_id} in state '{current}'; expected one of {exp}"
                )
            }
            Self::ProviderNotReady(r) => {
                if r.detail.is_empty() {
                    "the provider is not ready".to_string()
                } else {
                    r.detail.clone()
                }
            }
            Self::QueueFull => "Too many sessions are waiting; try again shortly.".to_string(),
            Self::Upstream { message, .. } => message.clone(),
        }
    }

    pub fn to_envelope(&self, redact: impl Fn(&str) -> String) -> Value {
        let mut obj = Map::new();
        obj.insert("detail".into(), Value::String(redact(&self.detail())));
        obj.insert("code".into(), Value::String(self.code().to_string()));
        match self {
            Self::SessionConflict {
                current, expected, ..
            } => {
                obj.insert("state".into(), Value::String(current.clone()));
                obj.insert(
                    "expected".into(),
                    Value::Array(expected.iter().cloned().map(Value::String).collect()),
                );
            }
            Self::ProviderNotReady(r) => {
                obj.insert("readiness".into(), r.to_value("shallow"));
            }
            _ => {}
        }
        Value::Object(obj)
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail())
    }
}

impl std::error::Error for AgentError {}

// -- data structures ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub kind: String, // "local_process" | "cloud"
    pub resume: bool,
    pub live_message: bool,
    pub cancel: bool,
    pub streaming: bool,
    pub needs_cwd: bool,
    pub reattach: bool,
    #[serde(skip)]
    pub secret_names: Vec<String>,
}

impl ProviderCapabilities {
    pub fn to_value(&self) -> Value {
        json!({
            "kind": self.kind,
            "resume": self.resume,
            "live_message": self.live_message,
            "cancel": self.cancel,
            "streaming": self.streaming,
            "needs_cwd": self.needs_cwd,
            "reattach": self.reattach,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub ready: bool,
    pub code: String,
    pub detail: String,
}

impl Readiness {
    pub fn ok() -> Self {
        Self {
            ready: true,
            code: "ok".to_string(),
            detail: "Ready.".to_string(),
        }
    }

    pub fn ok_detail(detail: impl Into<String>) -> Self {
        Self {
            ready: true,
            code: "ok".to_string(),
            detail: detail.into(),
        }
    }

    pub fn not_ready(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            ready: false,
            code: code.into(),
            detail: detail.into(),
        }
    }

    pub fn to_value(&self, checked: &str) -> Value {
        json!({
            "ready": self.ready,
            "code": self.code,
            "detail": self.detail,
            "checked": checked,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<i64>,
    pub turns: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub active: usize,
    pub queued: usize,
    pub terminal: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default = "default_queued")]
    pub state: String,
    #[serde(default = "default_origin")]
    pub origin: String,
    #[serde(default)]
    pub rule_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub parent_id: String,
    #[serde(default)]
    pub root_id: String,
    #[serde(default)]
    pub external_id: String,
    #[serde(default)]
    pub external_url: String,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: i64,
    #[serde(default)]
    pub last_seq: u64,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub result_text: String,
    #[serde(default)]
    pub result_truncated: bool,
    #[serde(default)]
    pub error: Option<SessionError>,
    #[serde(default)]
    pub usage: Option<Usage>,
    #[serde(default)]
    pub cancel_requested: bool,
    #[serde(default)]
    pub internal: Map<String, Value>,
}

fn default_queued() -> String {
    "queued".to_string()
}

fn default_origin() -> String {
    "api".to_string()
}

fn default_timeout() -> i64 {
    1800
}

impl AgentSession {
    pub fn effective_provider(&self) -> &str {
        self.internal
            .get("effective_provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.provider)
    }

    pub fn options(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Some(obj) = self.internal.get("options").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    map.insert(k.clone(), s.to_string());
                }
            }
        }
        map
    }

    pub fn to_api(&self) -> Value {
        json!({
            "id": self.id,
            "provider": self.provider,
            "profile": self.profile,
            "state": self.state,
            "origin": self.origin,
            "rule_id": self.rule_id,
            "title": self.title,
            "prompt": self.prompt,
            "repo": self.repo,
            "cwd": self.cwd,
            "parent_id": self.parent_id,
            "root_id": self.root_id,
            "external_id": self.external_id,
            "external_url": self.external_url,
            "sandbox": self.sandbox,
            "created_at": self.created_at,
            "started_at": self.started_at,
            "updated_at": self.updated_at,
            "finished_at": self.finished_at,
            "timeout_seconds": self.timeout_seconds,
            "last_seq": self.last_seq,
            "revision": self.revision,
            "result_text": self.result_text,
            "result_truncated": self.result_truncated,
            "error": self.error,
            "usage": self.usage,
            "cancel_requested": self.cancel_requested,
        })
    }

    pub fn to_summary(&self) -> Value {
        let preview = truncate_chars(&self.result_text, RESULT_PREVIEW_CHARS);
        json!({
            "id": self.id,
            "provider": self.provider,
            "profile": self.profile,
            "state": self.state,
            "origin": self.origin,
            "rule_id": self.rule_id,
            "title": self.title,
            "repo": self.repo,
            "cwd": self.cwd,
            "parent_id": self.parent_id,
            "root_id": self.root_id,
            "external_id": self.external_id,
            "external_url": self.external_url,
            "sandbox": self.sandbox,
            "created_at": self.created_at,
            "started_at": self.started_at,
            "updated_at": self.updated_at,
            "finished_at": self.finished_at,
            "timeout_seconds": self.timeout_seconds,
            "last_seq": self.last_seq,
            "revision": self.revision,
            "result_preview": preview,
            "result_truncated": self.result_truncated,
            "error": self.error,
            "usage": self.usage,
            "cancel_requested": self.cancel_requested,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEvent {
    pub seq: u64,
    pub ts: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub stream: String,
    pub text: String,
    pub state: Option<String>,
    #[serde(default)]
    pub data: Map<String, Value>,
}

impl AgentEvent {
    pub fn to_value(&self) -> Value {
        json!({
            "seq": self.seq,
            "ts": self.ts,
            "type": self.event_type,
            "stream": self.stream,
            "text": self.text,
            "state": self.state,
            "data": Value::Object(self.data.clone()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub prompt: String,
    pub provider: String,
    pub id: String,
    pub profile: String,
    pub repo: String,
    pub cwd: String,
    pub resume_of: String,
    pub title: String,
    pub timeout_seconds: Option<i64>,
    pub origin: String,
    pub rule_id: String,
    pub options: BTreeMap<String, Value>,
}

impl LaunchRequest {
    const ALLOWED_FIELDS: &'static [&'static str] = &[
        "prompt",
        "provider",
        "id",
        "profile",
        "repo",
        "cwd",
        "resume_of",
        "title",
        "timeout_seconds",
        "origin",
        "rule_id",
        "options",
    ];

    pub fn from_value(body: &Value) -> Result<Self, AgentError> {
        let Some(obj) = body.as_object() else {
            return Err(AgentError::Validation("expected a JSON object".into()));
        };
        let mut unknown: Vec<&str> = obj
            .keys()
            .map(String::as_str)
            .filter(|k| !Self::ALLOWED_FIELDS.contains(k))
            .collect();
        if !unknown.is_empty() {
            unknown.sort();
            return Err(AgentError::Validation(format!(
                "unknown field(s): {}",
                unknown.join(", ")
            )));
        }
        let get_str = |key: &str, default: &str| -> Result<String, AgentError> {
            match obj.get(key) {
                None => Ok(default.to_string()),
                Some(Value::String(s)) => Ok(s.clone()),
                Some(_) => Err(AgentError::Validation(format!("{key} must be a string"))),
            }
        };
        let prompt = match obj.get("prompt") {
            None => return Err(AgentError::Validation("prompt is required".into())),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(AgentError::Validation("prompt must be a string".into())),
        };
        let timeout_seconds = match obj.get("timeout_seconds") {
            None | Some(Value::Null) => None,
            Some(v) => {
                if v.is_boolean() || !v.is_i64() {
                    return Err(AgentError::Validation(
                        "timeout_seconds must be an integer".into(),
                    ));
                }
                v.as_i64()
            }
        };
        let options = match obj.get("options") {
            None => BTreeMap::new(),
            Some(Value::Object(map)) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Some(_) => return Err(AgentError::Validation("options must be an object".into())),
        };
        Ok(Self {
            prompt,
            provider: get_str("provider", "")?,
            id: get_str("id", "")?,
            profile: get_str("profile", "")?,
            repo: get_str("repo", "")?,
            cwd: get_str("cwd", "")?,
            resume_of: get_str("resume_of", "")?,
            title: get_str("title", "")?,
            timeout_seconds,
            origin: get_str("origin", "api")?,
            rule_id: get_str("rule_id", "")?,
            options,
        })
    }

    /// Canonical SHA-256 digest of all request fields except `id`.
    pub fn digest(&self) -> String {
        fn canonicalize(v: &Value) -> Value {
            match v {
                Value::Object(map) => {
                    let mut sorted: Vec<(&String, &Value)> = map.iter().collect();
                    sorted.sort_by(|a, b| a.0.cmp(b.0));
                    let mut out = Map::new();
                    for (k, val) in sorted {
                        out.insert(k.clone(), canonicalize(val));
                    }
                    Value::Object(out)
                }
                Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
                _ => v.clone(),
            }
        }
        let mut opts = Map::new();
        for (k, v) in &self.options {
            opts.insert(k.clone(), canonicalize(v));
        }
        let mut fields: BTreeMap<&str, Value> = BTreeMap::new();
        fields.insert("cwd", Value::String(self.cwd.clone()));
        fields.insert("options", Value::Object(opts));
        fields.insert("origin", Value::String(self.origin.clone()));
        fields.insert("profile", Value::String(self.profile.clone()));
        fields.insert("prompt", Value::String(self.prompt.clone()));
        fields.insert("provider", Value::String(self.provider.clone()));
        fields.insert("repo", Value::String(self.repo.clone()));
        fields.insert("resume_of", Value::String(self.resume_of.clone()));
        fields.insert("rule_id", Value::String(self.rule_id.clone()));
        fields.insert(
            "timeout_seconds",
            self.timeout_seconds.map(Value::from).unwrap_or(Value::Null),
        );
        fields.insert("title", Value::String(self.title.clone()));
        let serialized = serde_json::to_string(&fields).unwrap_or_default();
        let hash = Sha256::digest(serialized.as_bytes());
        hash.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotCommandRule {
    pub id: String,
    pub trigger: String,
    pub provider: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default = "default_prompt_template")]
    pub prompt_template: String,
    #[serde(default = "default_min_prompt_words")]
    pub min_prompt_words: i64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_prompt_template() -> String {
    "{prompt}".to_string()
}

fn default_min_prompt_words() -> i64 {
    3
}

fn default_true() -> bool {
    true
}
