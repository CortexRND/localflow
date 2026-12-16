//! Provider-neutral interface and shared HTTP helpers for agent providers.
//! Port of `localflow/agents/providers/base.py`.

pub mod claude;
pub mod devin;
pub mod http;
pub mod mock;

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lf_core::config::Config;
use serde_json::{Map, Value};

use crate::http_profiles::{is_loopback_url, secret_bound, secret_name as http_secret_name};
use crate::models::{AgentSession, ProviderCapabilities, ProviderError, Readiness, SessionError};
use crate::redact::Redactor;
use crate::secrets::SecretStore;
use crate::store::HttpProfileStore;

pub const BUILTIN_PROVIDERS: &[&str] = &["claude", "devin", "http", "mock"];
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const HTTP_TIMEOUT_SECONDS: u64 = 30;
pub const MAX_RETRY_AFTER_SECONDS: f64 = 3600.0;

/// Compute the per-session event log byte cap from `agent_max_output_kb`,
/// safely clamping negative or zero values and preventing arithmetic overflow.
pub fn max_output_bytes(config: &Config) -> usize {
    let kb = config
        .field_i64("agent_max_output_kb")
        .unwrap_or(512)
        .max(1);
    usize::try_from(kb)
        .unwrap_or(usize::MAX)
        .saturating_mul(1024)
}

pub trait EventSink: Send + Sync {
    fn output(&self, stream: &str, text: &str);
    fn external(&self, external_id: &str, url: &str);
    fn state(&self, to: &str, data: Map<String, Value>) -> bool;
    fn usage(&self, cost_usd: Option<f64>, duration_ms: Option<i64>, turns: Option<i64>);
    fn finish(&self, state: &str, result_text: &str, error: Option<SessionError>) -> bool;
    fn current_state(&self) -> String;
    fn note(&self, internal: Map<String, Value>);
}

pub struct NullSink;

impl EventSink for NullSink {
    fn output(&self, _stream: &str, _text: &str) {}
    fn external(&self, _external_id: &str, _url: &str) {}
    fn state(&self, _to: &str, _data: Map<String, Value>) -> bool {
        false
    }
    fn usage(&self, _cost_usd: Option<f64>, _duration_ms: Option<i64>, _turns: Option<i64>) {}
    fn finish(&self, _state: &str, _result_text: &str, _error: Option<SessionError>) -> bool {
        false
    }
    fn current_state(&self) -> String {
        "cancelled".to_string()
    }
    fn note(&self, _internal: Map<String, Value>) {}
}

pub struct ProviderContext {
    pub secrets: Arc<dyn SecretStore>,
    pub redactor: Arc<Redactor>,
    pub profiles: Arc<HttpProfileStore>,
    pub server_port: Arc<AtomicU16>,
    pub mock_poll_seconds: f64,
    pub kill_grace_seconds: f64,
    pub devin_base_url: Option<String>,
}

impl ProviderContext {
    pub fn get_secret(&self, name: &str) -> String {
        let value = self.secrets.get_secret(name);
        if !value.is_empty() {
            self.redactor.add(name, &value);
        }
        value
    }

    pub fn get_keyring_secret(&self, name: &str) -> String {
        let value = self.secrets.get_keyring_secret(name);
        if !value.is_empty() {
            self.redactor.add(name, &value);
        }
        value
    }

    /// Resolve the secret for an HTTP agent profile, respecting both origin
    /// binding (`secret_origin`) and `secret_source == "keyring"`.
    pub fn resolve_profile_secret(&self, profile: &Map<String, Value>) -> String {
        let Some(id) = profile.get("id").and_then(Value::as_str) else {
            return String::new();
        };
        if id.is_empty() || !secret_bound(profile) {
            return String::new();
        }
        let name = http_secret_name(id);
        if profile.get("secret_source").and_then(Value::as_str) == Some("keyring") {
            return self.get_keyring_secret(&name);
        }
        self.get_secret(&name)
    }

    pub fn own_port(&self, config: &Config) -> Option<u16> {
        let bound = self.server_port.load(Ordering::Acquire);
        if bound != 0 {
            return Some(bound);
        }
        config
            .field_i64("server_port")
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p != 0)
    }
}

pub trait AgentProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn label(&self) -> String;
    fn capabilities(&self, config: &Config) -> ProviderCapabilities;
    fn secret_names(&self) -> Vec<String>;
    fn required_secrets(&self, config: &Config) -> Vec<String>;
    fn readiness(&self, config: &Config, deep: bool) -> Readiness;
    fn pinned(&self, config: &Config) -> Arc<dyn AgentProvider>;

    fn start(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError>;

    fn poll(
        &self,
        _config: &Config,
        _session: &AgentSession,
        _sink: Arc<dyn EventSink>,
    ) -> Result<Option<f64>, ProviderError> {
        Ok(None)
    }

    fn send_message(
        &self,
        _config: &Config,
        _session: &AgentSession,
        _text: &str,
        _sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::new(
            "internal",
            format!("{} does not accept messages", self.label()),
        ))
    }

    fn stop(&self, _session: &AgentSession) {}

    fn forget_session(&self, _session_id: &str) {}

    fn cancel(
        &self,
        _config: &Config,
        _session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        sink.finish("cancelled", "", None);
        Ok(())
    }

    fn close(&self) {}
}

pub fn is_builtin(provider_id: &str) -> bool {
    BUILTIN_PROVIDERS.contains(&provider_id)
}

/// Pure-Rust `which` lookup on `PATH`.
pub fn which_binary(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    if candidate.is_absolute() || name.contains(std::path::MAIN_SEPARATOR) {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(name);
        if is_executable_file(&full) {
            return Some(full);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with_ext = dir.join(format!("{name}.{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn status_error(status: u16, retry_after: Option<&str>) -> ProviderError {
    if status == 401 || status == 403 {
        return ProviderError::new(
            "auth_failed",
            format!("the service rejected the credentials (HTTP {status})"),
        );
    }
    if status == 429 {
        let delay = retry_after
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.min(MAX_RETRY_AFTER_SECONDS));
        return ProviderError::retryable(
            "rate_limited",
            "the service is rate limiting requests (HTTP 429)",
            delay,
        );
    }
    if status >= 500 {
        return ProviderError::retryable(
            "upstream_error",
            format!("the service failed (HTTP {status})"),
            None,
        );
    }
    ProviderError::new(
        "upstream_error",
        format!("the service refused the request (HTTP {status})"),
    )
}

pub struct HttpResponseData {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: HashMap<String, String>,
}

/// Blocking HTTP request with no redirects, bounded time/size, `Via: 1.1 localflow-agent`,
/// and `no_proxy` on loopback URLs.
pub fn http_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    json_body: Option<&Value>,
) -> Result<HttpResponseData, ProviderError> {
    let trust_env = !is_loopback_url(url);
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECONDS))
        .redirect(reqwest::redirect::Policy::none());
    if !trust_env {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(|_| {
        ProviderError::retryable("network_error", "could not build HTTP client", None)
    })?;

    let req_method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| ProviderError::new("internal", format!("invalid HTTP method {method}")))?;
    let mut req = client.request(req_method, url);
    for (k, v) in headers {
        if !k.eq_ignore_ascii_case("via") {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    req = req.header("Via", "1.1 localflow-agent");
    if let Some(body) = json_body {
        req = req.json(body);
    }

    let response = req.send().map_err(|err| {
        let kind = if err.is_timeout() {
            "Timeout"
        } else if err.is_connect() {
            "ConnectError"
        } else {
            "RequestError"
        };
        ProviderError::retryable(
            "network_error",
            format!("could not reach the service ({kind})"),
            None,
        )
    })?;

    let status = response.status().as_u16();
    let mut resp_headers = HashMap::new();
    for (k, v) in response.headers() {
        if let Ok(val) = v.to_str() {
            resp_headers.insert(k.as_str().to_lowercase(), val.to_string());
        }
    }
    let mut body = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES as u64)
        .read_to_end(&mut body)
        .map_err(|_| {
            ProviderError::retryable(
                "network_error",
                "the service response was interrupted",
                None,
            )
        })?;

    Ok(HttpResponseData {
        status,
        body,
        headers: resp_headers,
    })
}
