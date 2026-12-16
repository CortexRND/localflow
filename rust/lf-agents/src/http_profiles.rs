//! HTTP agent profile validation, origin binding, JSON path selection, and safe
//! template substitution. Port of `localflow/agents/providers/http.py` helpers.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::LazyLock;

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{Map, Value};
use url::{ParseError, Url};

use crate::models::{is_valid_state, AgentError};
use crate::store::HttpProfileStore;

pub const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];
pub const OPERATIONS: &[&str] = &["start", "status", "message", "cancel"];
pub const MAX_BODY_CHARS: usize = 16_384;
pub const MAX_PROFILES: usize = 32;

const PROFILE_FIELDS: &[&str] = &[
    "label", "base_url", "enabled", "headers", "start", "status", "message", "cancel",
];
const CREATE_IGNORED_FIELDS: &[&str] = &["id", "created_at", "updated_at", "secret_set"];

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{(prompt|title|session_id|external_id|repo|message|secret)\}")
        .expect("valid regex")
});
static SELECTOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+(\.[A-Za-z0-9_-]+)*$").expect("valid regex"));
static SENSITIVE_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(key|token|secret)").expect("valid regex"));
static HEADER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{1,64}$").expect("valid regex"));

/// Matches Python's `urllib.parse.quote(val, safe="")` (unreserved RFC 3986 chars stay unescaped).
const PATH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub fn secret_name(profile_id: &str) -> String {
    format!("agent_http_{profile_id}_token")
}

pub fn is_loopback_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    if host == "localhost" {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => v6
            .to_ipv4_mapped()
            .map_or(v6.is_loopback(), |v4| v4.is_loopback()),
        Err(_) => false,
    }
}

pub fn origin(base_url: &str) -> Result<String, AgentError> {
    let parsed = parse_url(base_url)?;
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    let port = parsed.port_or_known_default().unwrap_or_else(|| {
        if parsed.scheme() == "https" {
            443
        } else {
            80
        }
    });
    Ok(format!("{}://{}:{}", parsed.scheme(), host, port))
}

fn parse_url(raw: &str) -> Result<Url, AgentError> {
    match Url::parse(raw) {
        Ok(u) => Ok(u),
        Err(ParseError::InvalidPort) => {
            Err(AgentError::Validation("invalid port in base_url".into()))
        }
        Err(_) => Err(AgentError::Validation(
            "base_url must be an https:// URL".into(),
        )),
    }
}

pub fn targets_own_server(raw: &str, own_port: Option<u16>) -> bool {
    let Some(own_port) = own_port else {
        return false;
    };
    if !is_loopback_url(raw) {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    let port = parsed.port_or_known_default().unwrap_or_else(|| {
        if parsed.scheme() == "https" {
            443
        } else {
            80
        }
    });
    port == own_port
}

pub fn secret_bound(profile: &Map<String, Value>) -> bool {
    let Some(bound) = profile.get("secret_origin") else {
        return true;
    };
    let Some(bound) = bound.as_str() else {
        return true;
    };
    let base = profile
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    origin(base).is_ok_and(|o| o == bound)
}

pub fn bind_secret(store: &HttpProfileStore, profile_id: &str) -> Result<(), AgentError> {
    store.mutate(|entries| {
        for entry in entries.iter_mut() {
            if entry.get("id").and_then(Value::as_str) == Some(profile_id) {
                if let Some(base) = entry.get("base_url").and_then(Value::as_str) {
                    if let Ok(orig) = origin(base) {
                        entry.insert("secret_origin".into(), Value::String(orig));
                        entry.insert("secret_source".into(), Value::String("keyring".into()));
                    }
                }
            }
        }
        Ok(())
    })
}

pub fn needs_secret(profile: &Map<String, Value>) -> bool {
    profile
        .get("headers")
        .and_then(Value::as_object)
        .is_some_and(|headers| {
            headers
                .values()
                .filter_map(Value::as_str)
                .any(|v| v.contains("{secret}"))
        })
}

fn contains_secret_placeholder(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains("{secret}"),
        Value::Array(items) => items.iter().any(contains_secret_placeholder),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains("{secret}") || contains_secret_placeholder(v)),
        _ => false,
    }
}

fn op_allowed_fields(name: &str) -> &'static [&'static str] {
    match name {
        "start" => &["method", "path", "body", "id_path", "url_path"],
        "status" => &[
            "method",
            "path",
            "state_path",
            "state_map",
            "result_path",
            "poll_seconds",
        ],
        "message" | "cancel" => &["method", "path", "body"],
        _ => &[],
    }
}

fn check_op(name: &str, op: &Value) -> Result<Map<String, Value>, AgentError> {
    let Some(obj) = op.as_object() else {
        return Err(AgentError::Validation(format!("{name} must be an object")));
    };
    let allowed = op_allowed_fields(name);
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(AgentError::Validation(format!(
            "unknown {name} field(s): {}",
            unknown.join(", ")
        )));
    }
    let default_method = if name == "status" { "GET" } else { "POST" };
    let method = match obj.get("method") {
        None => default_method.to_string(),
        Some(Value::String(s)) if METHODS.contains(&s.as_str()) => s.clone(),
        _ => {
            return Err(AgentError::Validation(format!(
                "{name}.method must be one of {}",
                METHODS.join(", ")
            )))
        }
    };
    let path = match obj.get("path") {
        Some(Value::String(s)) if s.starts_with('/') && s.chars().count() <= 512 => s.clone(),
        _ => {
            return Err(AgentError::Validation(format!(
                "{name}.path must start with /"
            )))
        }
    };
    if path.contains("{secret}") {
        return Err(AgentError::Validation(
            "{secret} is only allowed in header values".into(),
        ));
    }
    let mut cleaned = Map::new();
    cleaned.insert("method".into(), Value::String(method));
    cleaned.insert("path".into(), Value::String(path));

    if let Some(body) = obj.get("body") {
        let encoded = serde_json::to_string(body)
            .map_err(|_| AgentError::Validation(format!("{name}.body must be JSON")))?;
        if encoded.len() > MAX_BODY_CHARS {
            return Err(AgentError::Validation(format!("{name}.body is too large")));
        }
        if contains_secret_placeholder(body) {
            return Err(AgentError::Validation(
                "{secret} is only allowed in header values".into(),
            ));
        }
        cleaned.insert("body".into(), body.clone());
    }

    for selector in ["id_path", "url_path", "state_path", "result_path"] {
        if let Some(val) = obj.get(selector) {
            let Some(s) = val.as_str() else {
                return Err(AgentError::Validation(format!(
                    "{name}.{selector} must be a dotted key path"
                )));
            };
            if !s.is_empty() && !SELECTOR_RE.is_match(s) {
                return Err(AgentError::Validation(format!(
                    "{name}.{selector} must be a dotted key path"
                )));
            }
            cleaned.insert(selector.into(), Value::String(s.to_string()));
        }
    }

    if name == "start" && !cleaned.contains_key("id_path") {
        cleaned.insert("id_path".into(), Value::String("id".into()));
    }

    if name == "status" {
        let state_path = cleaned
            .get("state_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if state_path.is_empty() {
            return Err(AgentError::Validation(
                "status.state_path is required".into(),
            ));
        }
        let Some(state_map) = obj.get("state_map").and_then(Value::as_object) else {
            return Err(AgentError::Validation(
                "status.state_map is required".into(),
            ));
        };
        if state_map.is_empty() {
            return Err(AgentError::Validation(
                "status.state_map is required".into(),
            ));
        }
        let mut clean_map = Map::new();
        for (k, v) in state_map {
            let Some(s) = v.as_str() else {
                return Err(AgentError::Validation(
                    "status.state_map values must be session states".into(),
                ));
            };
            if !is_valid_state(s) {
                return Err(AgentError::Validation(
                    "status.state_map values must be session states".into(),
                ));
            }
            clean_map.insert(k.clone(), Value::String(s.to_string()));
        }
        cleaned.insert("state_map".into(), Value::Object(clean_map));

        if let Some(poll_val) = obj.get("poll_seconds") {
            if poll_val.is_boolean() || !poll_val.is_i64() {
                return Err(AgentError::Validation(
                    "status.poll_seconds must be 2 to 300".into(),
                ));
            }
            let poll = poll_val.as_i64().unwrap_or(0);
            if !(2..=300).contains(&poll) {
                return Err(AgentError::Validation(
                    "status.poll_seconds must be 2 to 300".into(),
                ));
            }
            cleaned.insert("poll_seconds".into(), Value::from(poll));
        }
    }

    Ok(cleaned)
}

pub fn validate_profile(
    body: &Map<String, Value>,
    current: Option<&Map<String, Value>>,
    own_port: Option<u16>,
) -> Result<Map<String, Value>, AgentError> {
    let mut unknown: Vec<&str> = body
        .keys()
        .map(String::as_str)
        .filter(|k| {
            !PROFILE_FIELDS.contains(k) && !(current.is_none() && CREATE_IGNORED_FIELDS.contains(k))
        })
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(AgentError::Validation(format!(
            "unknown field(s): {}",
            unknown.join(", ")
        )));
    }

    let mut merged = Map::new();
    if let Some(cur) = current {
        for (k, v) in cur {
            if PROFILE_FIELDS.contains(&k.as_str()) {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in body {
        if PROFILE_FIELDS.contains(&k.as_str()) {
            merged.insert(k.clone(), v.clone());
        }
    }

    let label = match merged.get("label") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 80 => {
            s.trim().to_string()
        }
        _ => {
            return Err(AgentError::Validation(
                "label must be 1 to 80 characters".into(),
            ))
        }
    };

    let base_raw = match merged.get("base_url") {
        Some(Value::String(s)) => s.as_str(),
        _ => return Err(AgentError::Validation("base_url is required".into())),
    };
    let parsed = parse_url(base_raw)?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(AgentError::Validation(
            "base_url must be an https:// URL".into(),
        ));
    }
    if parsed.scheme() == "http" && !is_loopback_url(base_raw) {
        return Err(AgentError::Validation(
            "base_url must be https:// (http:// only on a loopback host)".into(),
        ));
    }
    if parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(AgentError::Validation(
            "base_url must not carry credentials, a query or a fragment".into(),
        ));
    }
    if targets_own_server(base_raw, own_port) {
        return Err(AgentError::Validation(
            "base_url must not target the LocalFlow server itself".into(),
        ));
    }

    let enabled = match merged.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(AgentError::Validation("enabled must be a boolean".into())),
    };

    let headers = match merged.get("headers") {
        None => Map::new(),
        Some(Value::Object(map)) if map.len() <= 32 => {
            let mut out = Map::new();
            for (name, val) in map {
                let Some(value) = val.as_str() else {
                    return Err(AgentError::Validation(
                        "headers must map names to string values".into(),
                    ));
                };
                if !HEADER_NAME_RE.is_match(name) || value.chars().count() > 1024 {
                    return Err(AgentError::Validation(
                        "headers must map names to string values".into(),
                    ));
                }
                if value.contains('\n') || value.contains('\r') {
                    return Err(AgentError::Validation(
                        "header values must be one line".into(),
                    ));
                }
                let lower = name.to_lowercase();
                let sensitive = matches!(
                    lower.as_str(),
                    "authorization" | "cookie" | "proxy-authorization"
                ) || SENSITIVE_HEADER_RE.is_match(name);
                if sensitive && !value.contains("{secret}") {
                    return Err(AgentError::Validation(format!(
                        "header {name} must use {{secret}}; never store a literal credential in a profile"
                    )));
                }
                out.insert(name.clone(), Value::String(value.to_string()));
            }
            out
        }
        _ => return Err(AgentError::Validation("headers must be an object".into())),
    };

    if !merged.contains_key("start") || merged.get("start").is_some_and(Value::is_null) {
        return Err(AgentError::Validation("start is required".into()));
    }

    let mut profile = Map::new();
    profile.insert("label".into(), Value::String(label));
    profile.insert(
        "base_url".into(),
        Value::String(base_raw.trim_end_matches('/').to_string()),
    );
    profile.insert("enabled".into(), Value::Bool(enabled));
    profile.insert("headers".into(), Value::Object(headers));

    for op_name in OPERATIONS {
        if let Some(op_val) = merged.get(*op_name) {
            if !op_val.is_null() {
                let cleaned = check_op(op_name, op_val)?;
                profile.insert((*op_name).into(), Value::Object(cleaned));
            }
        }
    }

    Ok(profile)
}

pub fn select<'a>(mut data: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(data);
    }
    for part in path.split('.') {
        match data {
            Value::Object(map) => {
                data = map.get(part)?;
            }
            Value::Array(items) => {
                let idx: usize = part.parse().ok()?;
                data = items.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(data)
}

pub fn substitute(value: &Value, values: &HashMap<&str, &str>) -> Value {
    match value {
        Value::String(s) => Value::String(
            PLACEHOLDER_RE
                .replace_all(s, |caps: &regex::Captures<'_>| {
                    let key = &caps[1];
                    values
                        .get(key)
                        .copied()
                        .unwrap_or_else(|| caps.get(0).map_or("", |m| m.as_str()))
                        .to_string()
                })
                .into_owned(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute(v, values)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute(v, values)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

pub fn encode_path_segment(raw: &str) -> String {
    utf8_percent_encode(raw, PATH_ENCODE_SET).to_string()
}

pub fn substitute_path(path: &str, values: &HashMap<&str, &str>) -> String {
    PLACEHOLDER_RE
        .replace_all(path, |caps: &regex::Captures<'_>| {
            let key = &caps[1];
            if key == "secret" {
                return String::new();
            }
            let raw = values.get(key).copied().unwrap_or("");
            encode_path_segment(raw)
        })
        .into_owned()
}
