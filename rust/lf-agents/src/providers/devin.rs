//! Devin sessions through the Devin REST API (cloud, polled).
//! Port of `localflow/agents/providers/devin.py`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lf_core::config::Config;
use serde_json::{json, Map, Value};

use crate::http_profiles::encode_path_segment;
use crate::models::{AgentSession, ProviderCapabilities, ProviderError, Readiness, SessionError};
use crate::providers::{
    http_request, status_error, AgentProvider, EventSink, HttpResponseData, ProviderContext,
};

pub const DEFAULT_BASE_URL: &str = "https://api.devin.ai";
pub const SECRET_NAME: &str = "agent_devin_api_key";

fn map_status(raw: &str) -> Option<&'static str> {
    match raw {
        "working" => Some("running"),
        "blocked" => Some("waiting_input"),
        "finished" => Some("completed"),
        "expired" => Some("timed_out"),
        _ => None,
    }
}

fn parse_json(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub struct DevinProvider {
    ctx: Arc<ProviderContext>,
    seen: Arc<Mutex<HashMap<String, usize>>>,
}

impl DevinProvider {
    pub fn new(ctx: Arc<ProviderContext>) -> Self {
        Self {
            ctx,
            seen: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn base_url(&self) -> String {
        if let Some(ref custom) = self.ctx.devin_base_url {
            if !custom.is_empty() {
                return custom.trim_end_matches('/').to_string();
            }
        }
        if let Ok(env_url) = std::env::var("LOCALFLOW_DEVIN_BASE_URL") {
            if !env_url.is_empty() {
                return env_url.trim_end_matches('/').to_string();
            }
        }
        DEFAULT_BASE_URL.to_string()
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        session_id: &str,
        body: Option<&Value>,
    ) -> Result<HttpResponseData, ProviderError> {
        let key = self.ctx.get_secret(SECRET_NAME);
        if key.is_empty() {
            return Err(ProviderError::new("auth_failed", "Add a Devin API key."));
        }
        let encoded_id = encode_path_segment(session_id);
        let url = format!("{}{}", self.base_url(), path.replace("{id}", &encoded_id));
        let headers = vec![("Authorization".to_string(), format!("Bearer {key}"))];
        http_request(method, &url, &headers, body)
    }

    fn format_prompt(session: &AgentSession) -> String {
        if !session.repo.is_empty() {
            format!("Repository: {}\n\n{}", session.repo, session.prompt)
        } else {
            session.prompt.clone()
        }
    }

    fn last_agent_text(messages: &[Value]) -> String {
        for msg in messages.iter().rev() {
            let Some(obj) = msg.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) == Some("user_message") {
                continue;
            }
            if let Some(text) = obj.get("message").and_then(Value::as_str) {
                if !text.is_empty() {
                    return text.to_string();
                }
            }
        }
        String::new()
    }
}

impl AgentProvider for DevinProvider {
    fn id(&self) -> &'static str {
        "devin"
    }

    fn label(&self) -> String {
        "Devin".to_string()
    }

    fn capabilities(&self, _config: &Config) -> ProviderCapabilities {
        ProviderCapabilities {
            kind: "cloud".to_string(),
            resume: false,
            live_message: true,
            cancel: true,
            streaming: false,
            needs_cwd: false,
            reattach: true,
            secret_names: vec![SECRET_NAME.to_string()],
        }
    }

    fn secret_names(&self) -> Vec<String> {
        vec![SECRET_NAME.to_string()]
    }

    fn required_secrets(&self, _config: &Config) -> Vec<String> {
        vec![SECRET_NAME.to_string()]
    }

    fn readiness(&self, _config: &Config, deep: bool) -> Readiness {
        if self.ctx.get_secret(SECRET_NAME).is_empty() {
            return Readiness::not_ready("missing_secret", "Add a Devin API key.");
        }
        if !deep {
            return Readiness::ok();
        }
        match self.call("GET", "/v1/sessions?limit=1", "", None) {
            Err(_) => Readiness::not_ready("unreachable", "Could not reach the Devin API."),
            Ok(resp) if resp.status == 401 || resp.status == 403 => {
                Readiness::not_ready("auth_failed", "Devin rejected the API key.")
            }
            Ok(resp) if resp.status >= 400 => Readiness::not_ready(
                "unreachable",
                format!("The Devin API answered HTTP {}.", resp.status),
            ),
            Ok(_) => Readiness::ok(),
        }
    }

    fn pinned(&self, _config: &Config) -> Arc<dyn AgentProvider> {
        Arc::new(Self {
            ctx: self.ctx.clone(),
            seen: self.seen.clone(),
        })
    }

    fn start(
        &self,
        _config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        let payload = json!({
            "prompt": Self::format_prompt(session),
            "title": session.title,
            "idempotent": true,
        });
        let resp = self.call("POST", "/v1/sessions", "", Some(&payload))?;
        if resp.status >= 300 {
            return Err(status_error(
                resp.status,
                resp.headers.get("retry-after").map(String::as_str),
            ));
        }
        let data = parse_json(&resp.body);
        let external = data
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if external.is_empty() {
            return Err(ProviderError::new(
                "bad_output",
                "Devin did not return a session id",
            ));
        }
        let url = data.get("url").and_then(Value::as_str).unwrap_or_default();
        sink.external(external, url);
        Ok(())
    }

    fn poll(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<Option<f64>, ProviderError> {
        let resp = self.call("GET", "/v1/sessions/{id}", &session.external_id, None)?;
        if resp.status >= 300 {
            return Err(status_error(
                resp.status,
                resp.headers.get("retry-after").map(String::as_str),
            ));
        }
        let data = parse_json(&resp.body);
        let messages = data
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let seen = {
            let map = self.seen.lock().unwrap_or_else(|p| p.into_inner());
            map.get(&session.id).copied().unwrap_or_else(|| {
                session
                    .internal
                    .get("devin_seen")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize
            })
        };
        let mut last_text = String::new();
        for msg in messages.iter().skip(seen) {
            let Some(obj) = msg.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) == Some("user_message") {
                continue;
            }
            let text = obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            sink.output("agent", text);
            last_text = text.to_string();
        }
        if messages.len() != seen {
            let mut note = Map::new();
            note.insert("devin_seen".into(), Value::from(messages.len() as u64));
            sink.note(note);
        }
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session.id.clone(), messages.len());

        let poll_interval = config.field_i64("agent_poll_seconds").unwrap_or(10) as f64;
        let raw = data
            .get("status_enum")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(mapped) = map_status(raw) else {
            if !raw.is_empty()
                && session.internal.get("raw_status").and_then(Value::as_str) != Some(raw)
            {
                let mut note = Map::new();
                note.insert("raw_status".into(), Value::String(raw.to_string()));
                sink.note(note);
            }
            return Ok(Some(poll_interval));
        };
        if mapped == "completed" {
            let mut result = if !last_text.is_empty() {
                last_text
            } else {
                Self::last_agent_text(&messages)
            };
            if result.is_empty() {
                if let Some(structured) = data.get("structured_output") {
                    if !structured.is_null() {
                        result = serde_json::to_string(structured).unwrap_or_default();
                    }
                }
            }
            sink.finish("completed", &result, None);
            self.forget_session(&session.id);
            return Ok(None);
        }
        if mapped == "timed_out" {
            sink.finish(
                "timed_out",
                "",
                Some(SessionError {
                    code: "timeout".to_string(),
                    message: "the Devin session expired".to_string(),
                }),
            );
            self.forget_session(&session.id);
            return Ok(None);
        }
        if mapped != sink.current_state() {
            let mut ev = Map::new();
            ev.insert("raw_status".into(), Value::String(raw.to_string()));
            sink.state(mapped, ev);
        }
        Ok(Some(poll_interval))
    }

    fn send_message(
        &self,
        _config: &Config,
        session: &AgentSession,
        text: &str,
        _sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        let payload = json!({ "message": text });
        let resp = self.call(
            "POST",
            "/v1/sessions/{id}/message",
            &session.external_id,
            Some(&payload),
        )?;
        if resp.status >= 300 {
            return Err(status_error(
                resp.status,
                resp.headers.get("retry-after").map(String::as_str),
            ));
        }
        Ok(())
    }

    fn cancel(
        &self,
        _config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        if session.external_id.is_empty() {
            self.forget_session(&session.id);
            sink.finish("cancelled", "", None);
            return Ok(());
        }
        let resp = self.call("DELETE", "/v1/sessions/{id}", &session.external_id, None)?;
        if resp.status < 300 || resp.status == 404 {
            self.forget_session(&session.id);
            sink.finish("cancelled", "", None);
            return Ok(());
        }
        Err(ProviderError::new(
            "cancel_failed",
            format!("Devin did not stop the session (HTTP {})", resp.status),
        ))
    }

    fn forget_session(&self, session_id: &str) {
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session_id);
    }

    fn close(&self) {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}
