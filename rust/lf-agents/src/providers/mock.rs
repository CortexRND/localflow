//! Deterministic scripted provider for tests and `agents.sandbox` (no network).
//! Port of `localflow/agents/providers/mock.py`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lf_core::config::Config;
use serde_json::Map;

use crate::models::{AgentSession, ProviderCapabilities, ProviderError, Readiness, SessionError};
use crate::providers::{max_output_bytes, AgentProvider, EventSink, ProviderContext};

pub const SCRIPTS: &[&str] = &[
    "ok",
    "fail",
    "needs_input",
    "slow",
    "hang",
    "flood",
    "secret_echo",
    "flaky_cancel",
];
const SLOW_POLLS: usize = 5;
const PLANTED_FALLBACK: &str = "sk-ant-api03-mockplantedsecretvalue0000";

#[derive(Clone)]
struct MockRun {
    script: String,
    step: usize,
    messages: Vec<String>,
}

pub struct MockProvider {
    ctx: Arc<ProviderContext>,
    runs: Arc<Mutex<HashMap<String, MockRun>>>,
}

impl MockProvider {
    pub fn new(ctx: Arc<ProviderContext>) -> Self {
        Self {
            ctx,
            runs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn ensure_run(&self, session: &AgentSession) -> MockRun {
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        runs.entry(session.id.clone())
            .or_insert_with(|| MockRun {
                script: session
                    .options()
                    .get("script")
                    .cloned()
                    .unwrap_or_else(|| "ok".to_string()),
                step: 0,
                messages: Vec::new(),
            })
            .clone()
    }
}

impl AgentProvider for MockProvider {
    fn id(&self) -> &'static str {
        "mock"
    }

    fn label(&self) -> String {
        "Mock (sandbox)".to_string()
    }

    fn capabilities(&self, _config: &Config) -> ProviderCapabilities {
        ProviderCapabilities {
            kind: "cloud".to_string(),
            resume: true,
            live_message: true,
            cancel: true,
            streaming: true,
            needs_cwd: false,
            reattach: true,
            secret_names: Vec::new(),
        }
    }

    fn secret_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn required_secrets(&self, _config: &Config) -> Vec<String> {
        Vec::new()
    }

    fn readiness(&self, config: &Config, _deep: bool) -> Readiness {
        if !config.field_bool("agent_sandbox").unwrap_or(false) {
            return Readiness::not_ready(
                "disabled",
                "The mock provider only runs in sandbox mode.",
            );
        }
        Readiness::ok()
    }

    fn pinned(&self, _config: &Config) -> Arc<dyn AgentProvider> {
        Arc::new(Self {
            ctx: self.ctx.clone(),
            runs: self.runs.clone(),
        })
    }

    fn start(
        &self,
        _config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        let script = session
            .options()
            .get("script")
            .cloned()
            .unwrap_or_else(|| "ok".to_string());
        if !SCRIPTS.contains(&script.as_str()) {
            return Err(ProviderError::new(
                "spawn_failed",
                format!("unknown mock script '{script}'"),
            ));
        }
        self.ensure_run(session);
        sink.external(&format!("mock-{}", session.id), "");
        if let Some(resume_ext) = session
            .internal
            .get("resume_external_id")
            .and_then(|v| v.as_str())
        {
            if !resume_ext.is_empty() {
                sink.output("agent", &format!("resuming {resume_ext}"));
            }
        }
        Ok(())
    }

    fn poll(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<Option<f64>, ProviderError> {
        let (step, script, messages) = {
            let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
            let run = runs.entry(session.id.clone()).or_insert_with(|| MockRun {
                script: session
                    .options()
                    .get("script")
                    .cloned()
                    .unwrap_or_else(|| "ok".to_string()),
                step: 0,
                messages: Vec::new(),
            });
            run.step += 1;
            (run.step, run.script.clone(), run.messages.clone())
        };
        let interval = self.ctx.mock_poll_seconds;
        match script.as_str() {
            "ok" => {
                sink.output("agent", &format!("step {step}: working on it"));
                if step >= 2 {
                    self.forget_session(&session.id);
                    sink.finish("completed", &format!("done: {}", session.title), None);
                    return Ok(None);
                }
            }
            "fail" => {
                sink.output("stderr", "mock: something went wrong");
                self.forget_session(&session.id);
                sink.finish(
                    "failed",
                    "",
                    Some(SessionError {
                        code: "exit_nonzero".to_string(),
                        message: "mock run failed".to_string(),
                    }),
                );
                return Ok(None);
            }
            "needs_input" => {
                if messages.is_empty() {
                    if sink.current_state() != "waiting_input" {
                        sink.output("agent", "I need more information.");
                        sink.state("waiting_input", Map::new());
                    }
                    return Ok(Some(interval));
                }
                let message = messages.last().cloned().unwrap_or_default();
                sink.output("agent", &format!("echo: {message}"));
                self.forget_session(&session.id);
                sink.finish("completed", &format!("received: {message}"), None);
                return Ok(None);
            }
            "slow" => {
                sink.output("agent", &format!("slow step {step}"));
                if step >= SLOW_POLLS {
                    self.forget_session(&session.id);
                    sink.finish("completed", "slow run done", None);
                    return Ok(None);
                }
            }
            "hang" | "flaky_cancel" => {
                return Ok(Some(interval));
            }
            "flood" => {
                let mut flood_chunk = "x".repeat(4000);
                flood_chunk.push('\n');
                let limit = max_output_bytes(config);
                let reps = (limit.saturating_mul(2) / flood_chunk.len() / 4).max(1);
                for _ in 0..reps {
                    sink.output("agent", &flood_chunk);
                }
                if step >= 4 {
                    self.forget_session(&session.id);
                    sink.finish("completed", &flood_chunk.repeat(6), None);
                    return Ok(None);
                }
            }
            "secret_echo" => {
                let mut planted = self.ctx.get_secret("agent_devin_api_key");
                if planted.is_empty() {
                    planted = PLANTED_FALLBACK.to_string();
                }
                sink.output("agent", &format!("the key is {planted}"));
                self.forget_session(&session.id);
                sink.finish("completed", &format!("leaked {planted}"), None);
                return Ok(None);
            }
            _ => {}
        }
        Ok(Some(interval))
    }

    fn send_message(
        &self,
        _config: &Config,
        session: &AgentSession,
        text: &str,
        _sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        let run = runs.entry(session.id.clone()).or_insert_with(|| MockRun {
            script: session
                .options()
                .get("script")
                .cloned()
                .unwrap_or_else(|| "ok".to_string()),
            step: 0,
            messages: Vec::new(),
        });
        run.messages.push(text.to_string());
        Ok(())
    }

    fn cancel(
        &self,
        _config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        let script = self.ensure_run(session).script;
        if script == "flaky_cancel" {
            return Err(ProviderError::new(
                "cancel_failed",
                "the mock refused to stop",
            ));
        }
        self.forget_session(&session.id);
        sink.finish("cancelled", "", None);
        Ok(())
    }

    fn forget_session(&self, session_id: &str) {
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session_id);
    }

    fn close(&self) {
        self.runs.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}
