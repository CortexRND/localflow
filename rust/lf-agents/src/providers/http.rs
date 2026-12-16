//! Generic config-only HTTP agent (`http_providers.json` profiles).
//! Port of `localflow/agents/providers/http.py`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lf_core::config::Config;
use serde_json::{Map, Value};

use crate::http_profiles::{
    needs_secret, origin, secret_bound, secret_name, select, substitute, substitute_path,
    targets_own_server,
};
use crate::models::{
    truncate_chars, AgentSession, ProviderCapabilities, ProviderError, Readiness, SessionError,
    MAX_RESULT_CHARS,
};
use crate::providers::{http_request, status_error, AgentProvider, EventSink, ProviderContext};

pub struct HttpProvider {
    ctx: Arc<ProviderContext>,
    profile: Option<Map<String, Value>>,
    /// `None` = unpinned; `Some(token)` = pinned secret for an active run.
    pinned_secret: Mutex<Option<String>>,
}

impl HttpProvider {
    pub fn new(ctx: Arc<ProviderContext>, profile: Option<Map<String, Value>>) -> Self {
        Self {
            ctx,
            profile,
            pinned_secret: Mutex::new(None),
        }
    }

    fn resolve_secret_for(&self, profile: &Map<String, Value>) -> String {
        let Some(id) = profile.get("id").and_then(Value::as_str) else {
            return String::new();
        };
        if id.is_empty() || !secret_bound(profile) {
            return String::new();
        }
        let name = secret_name(id);
        if profile.get("secret_source").and_then(Value::as_str) == Some("keyring") {
            return self.ctx.get_keyring_secret(&name);
        }
        self.ctx.get_secret(&name)
    }

    fn live_profile_for_pinned_origin(&self) -> Option<Map<String, Value>> {
        let pinned = self.profile.as_ref()?;
        let id = pinned.get("id").and_then(Value::as_str)?;
        if id.is_empty() {
            return None;
        }
        let live = self.ctx.profiles.get(id)?;
        if !secret_bound(&live) {
            return None;
        }
        let pinned_origin =
            origin(pinned.get("base_url").and_then(Value::as_str).unwrap_or("")).ok()?;
        let live_origin =
            origin(live.get("base_url").and_then(Value::as_str).unwrap_or("")).ok()?;
        (live_origin == pinned_origin).then_some(live)
    }

    pub fn current_secret(&self) -> String {
        let pinned_val = {
            let guard = self.pinned_secret.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        let Some(fallback) = pinned_val else {
            return self
                .profile
                .as_ref()
                .map(|p| self.resolve_secret_for(p))
                .unwrap_or_default();
        };
        if let Some(live) = self.live_profile_for_pinned_origin() {
            let fresh = self.resolve_secret_for(&live);
            if !fresh.is_empty() && self.live_profile_for_pinned_origin().is_some() {
                *self.pinned_secret.lock().unwrap_or_else(|p| p.into_inner()) = Some(fresh.clone());
                return fresh;
            }
        }
        fallback
    }

    fn send(
        &self,
        config: &Config,
        op_name: &str,
        session: &AgentSession,
        message: &str,
    ) -> Result<(u16, Vec<u8>), ProviderError> {
        let Some(profile) = self.profile.as_ref() else {
            return Err(ProviderError::new(
                "internal",
                format!("the profile has no {op_name} operation"),
            ));
        };
        let Some(op) = profile.get(op_name).and_then(Value::as_object) else {
            return Err(ProviderError::new(
                "internal",
                format!("the profile has no {op_name} operation"),
            ));
        };
        let mut values = HashMap::new();
        values.insert("prompt", session.prompt.as_str());
        values.insert("title", session.title.as_str());
        values.insert("session_id", session.id.as_str());
        values.insert("external_id", session.external_id.as_str());
        values.insert("repo", session.repo.as_str());
        values.insert("message", message);

        let path_template = op.get("path").and_then(Value::as_str).unwrap_or("/");
        let path = substitute_path(path_template, &values);
        let base_url = profile
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = format!("{base_url}{path}");
        if targets_own_server(&url, self.ctx.own_port(config)) {
            return Err(ProviderError::new(
                "internal",
                "HTTP agent profile cannot target the LocalFlow server itself",
            ));
        }

        let secret = self.current_secret();
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(map) = profile.get("headers").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(vs) = v.as_str() {
                    headers.push((k.clone(), vs.replace("{secret}", &secret)));
                }
            }
        }
        let body = op.get("body").map(|b| substitute(b, &values));
        if body.is_some()
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        let method = op.get("method").and_then(Value::as_str).unwrap_or("POST");
        let resp = http_request(method, &url, &headers, body.as_ref())?;
        if resp.status >= 300 && !(op_name == "cancel" && resp.status == 404) {
            return Err(status_error(
                resp.status,
                resp.headers.get("retry-after").map(String::as_str),
            ));
        }
        Ok((resp.status, resp.body))
    }

    fn parse_json(raw: &[u8]) -> Value {
        serde_json::from_slice::<Value>(raw).unwrap_or(Value::Null)
    }
}

impl AgentProvider for HttpProvider {
    fn id(&self) -> &'static str {
        "http"
    }

    fn label(&self) -> String {
        self.profile
            .as_ref()
            .and_then(|p| p.get("label"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("HTTP agent")
            .to_string()
    }

    fn capabilities(&self, _config: &Config) -> ProviderCapabilities {
        let has = |k: &str| {
            self.profile
                .as_ref()
                .is_some_and(|p| p.get(k).is_some_and(|v| !v.is_null()))
        };
        ProviderCapabilities {
            kind: "cloud".to_string(),
            resume: false,
            live_message: has("message"),
            cancel: has("cancel"),
            streaming: false,
            needs_cwd: false,
            reattach: has("status"),
            secret_names: self.secret_names(),
        }
    }

    fn secret_names(&self) -> Vec<String> {
        self.profile
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| vec![secret_name(id)])
            .unwrap_or_default()
    }

    fn required_secrets(&self, _config: &Config) -> Vec<String> {
        match self.profile.as_ref() {
            Some(p) if needs_secret(p) => self.secret_names(),
            _ => Vec::new(),
        }
    }

    fn readiness(&self, _config: &Config, _deep: bool) -> Readiness {
        let Some(profile) = self.profile.as_ref() else {
            return Readiness::not_ready("missing_profile", "Choose an HTTP agent profile.");
        };
        if !profile
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            return Readiness::not_ready("disabled", "This HTTP agent profile is turned off.");
        }
        if needs_secret(profile) && self.current_secret().is_empty() {
            return Readiness::not_ready("missing_secret", "Add the token for this HTTP agent.");
        }
        Readiness::ok()
    }

    fn pinned(&self, _config: &Config) -> Arc<dyn AgentProvider> {
        let snapshot = self.current_secret();
        Arc::new(Self {
            ctx: self.ctx.clone(),
            profile: self.profile.clone(),
            pinned_secret: Mutex::new(Some(snapshot)),
        })
    }

    fn start(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        let (_status, raw) = self.send(config, "start", session, "")?;
        let Some(profile) = self.profile.as_ref() else {
            return Err(ProviderError::new("internal", "missing HTTP profile"));
        };
        if !profile.get("status").is_some_and(|v| !v.is_null()) {
            let text = truncate_chars(&String::from_utf8_lossy(&raw), MAX_RESULT_CHARS);
            if !text.is_empty() {
                sink.output("agent", &text);
            }
            sink.finish("completed", &text, None);
            return Ok(());
        }
        let data = Self::parse_json(&raw);
        let id_path = profile
            .get("start")
            .and_then(|s| s.get("id_path"))
            .and_then(Value::as_str)
            .unwrap_or("id");
        let external_val = select(&data, id_path);
        let external = match external_val {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => {
                return Err(ProviderError::new(
                    "bad_output",
                    "the agent did not return a run id",
                ))
            }
        };
        let url = profile
            .get("start")
            .and_then(|s| s.get("url_path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|path| select(&data, path))
            .and_then(Value::as_str)
            .unwrap_or_default();
        sink.external(&external, url);
        Ok(())
    }

    fn poll(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<Option<f64>, ProviderError> {
        let Some(op) = self
            .profile
            .as_ref()
            .and_then(|p| p.get("status"))
            .and_then(Value::as_object)
        else {
            return Ok(None);
        };
        let (_status, raw) = self.send(config, "status", session, "")?;
        let data = Self::parse_json(&raw);
        let state_path = op
            .get("state_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let raw_state_str = select(&data, state_path).and_then(|v| match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        });
        let mapped = raw_state_str.as_deref().and_then(|raw_state| {
            op.get("state_map")
                .and_then(Value::as_object)
                .and_then(|m| m.get(raw_state))
                .and_then(Value::as_str)
        });
        let interval = op
            .get("poll_seconds")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| config.field_i64("agent_poll_seconds").unwrap_or(10))
            as f64;
        let Some(mapped) = mapped else {
            return Ok(Some(interval));
        };
        if matches!(mapped, "queued" | "starting" | "cancelling") {
            return Ok(Some(interval));
        }
        if mapped == "completed" {
            let result = op
                .get("result_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(|path| select(&data, path))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                })
                .unwrap_or_default();
            if !result.is_empty() {
                sink.output("agent", &result);
            }
            sink.finish("completed", &result, None);
            return Ok(None);
        }
        if matches!(mapped, "failed" | "cancelled" | "timed_out") {
            let err = if mapped == "cancelled" {
                None
            } else {
                let raw_label = truncate_chars(raw_state_str.as_deref().unwrap_or(""), 40);
                Some(SessionError {
                    code: if mapped == "timed_out" {
                        "timeout".to_string()
                    } else {
                        "upstream_error".to_string()
                    },
                    message: format!("the agent reported {raw_label}"),
                })
            };
            sink.finish(mapped, "", err);
            return Ok(None);
        }
        if mapped != sink.current_state() {
            let mut ev = Map::new();
            ev.insert(
                "raw_status".into(),
                Value::String(truncate_chars(raw_state_str.as_deref().unwrap_or(""), 80)),
            );
            sink.state(mapped, ev);
        }
        Ok(Some(interval))
    }

    fn send_message(
        &self,
        config: &Config,
        session: &AgentSession,
        text: &str,
        _sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        self.send(config, "message", session, text)?;
        Ok(())
    }

    fn cancel(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        self.send(config, "cancel", session, "")
            .map_err(|exc| ProviderError::new("cancel_failed", exc.message))?;
        sink.finish("cancelled", "", None);
        Ok(())
    }
}
