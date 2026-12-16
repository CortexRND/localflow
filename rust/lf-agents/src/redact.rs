//! Secret redaction for everything the launcher persists, returns, or logs.
//! Port of `localflow/agents/redact.py`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::Value;

pub const MIN_SECRET_CHARS: usize = 8;

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(r"sk-ant-[A-Za-z0-9_\-]{6,}").expect("valid regex"),
            "[redacted:anthropic_key]",
        ),
        (
            Regex::new(r"\bapk_[A-Za-z0-9_\-]{6,}").expect("valid regex"),
            "[redacted:devin_key]",
        ),
        (
            Regex::new(
                r#"(?i)\b(authorization|x-api-key|proxy-authorization)(\s*[:=]\s*)(?:bearer\s+|basic\s+|token\s+)?[^\s,;"']+"#,
            )
            .expect("valid regex"),
            "${1}${2}[redacted]",
        ),
        (
            Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{8,}").expect("valid regex"),
            "Bearer [redacted]",
        ),
    ]
});

const SCRUB_EXACT: &[&str] = &["FIREWORKS_API_KEY", "DEVIN_API_KEY"];

/// Return a child process environment stripped of every LocalFlow secret.
pub fn scrub_env(env: &HashMap<String, String>) -> HashMap<String, String> {
    env.iter()
        .filter(|(name, _)| {
            let upper = name.to_uppercase();
            !upper.starts_with("LOCALFLOW_") && !SCRUB_EXACT.contains(&upper.as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Sticky exact-value replacement of every resolved agent secret plus patterns.
///
/// Once a secret value (`>= 8` chars) is registered it is never dropped for the
/// lifetime of the `Redactor`, so rotated or deleted tokens echoed by in-flight
/// runs cannot leak.
pub struct Redactor {
    state: Mutex<RedactorState>,
}

#[derive(Default)]
struct RedactorState {
    seen: HashMap<String, String>,
    ordered: Vec<(String, String)>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RedactorState::default()),
        }
    }

    pub fn add(&self, name: &str, value: &str) {
        if value.chars().count() < MIN_SECRET_CHARS {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.seen.contains_key(value) {
            return;
        }
        state.seen.insert(value.to_string(), name.to_string());
        Self::reorder(&mut state);
    }

    pub fn refresh<I>(&self, pairs: I)
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        for (name, value) in pairs {
            if value.chars().count() >= MIN_SECRET_CHARS && state.seen.insert(value, name).is_none()
            {
                changed = true;
            }
        }
        if changed {
            Self::reorder(&mut state);
        }
    }

    fn reorder(state: &mut RedactorState) {
        // Longest first so a secret containing another is replaced whole.
        let mut items: Vec<(String, String)> = state
            .seen
            .iter()
            .map(|(v, n)| (v.clone(), n.clone()))
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        state.ordered = items;
    }

    /// Replace only exact registered secret values, never generic patterns.
    pub fn redact_literals(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let ordered = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.ordered.clone()
        };
        let mut out = text.to_string();
        for (value, name) in ordered {
            if out.contains(&value) {
                out = out.replace(&value, &format!("[redacted:{name}]"));
            }
        }
        out
    }

    /// Replace registered secret values and generic credential patterns.
    pub fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut out = self.redact_literals(text);
        for (pattern, replacement) in PATTERNS.iter() {
            out = pattern.replace_all(&out, *replacement).into_owned();
        }
        out
    }

    pub fn redact_value(&self, value: &Value) -> Value {
        match value {
            Value::String(s) => Value::String(self.redact(s)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|v| self.redact_value(v)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.redact_value(v)))
                    .collect(),
            ),
            _ => value.clone(),
        }
    }
}
