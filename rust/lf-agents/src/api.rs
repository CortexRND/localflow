//! Axum router implementing all 21 `/api/agents/*` (`agents-api v1`) endpoints.
//! Port of `localflow/agents/api.py`.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use lf_core::config::Config;
use lf_core::dictionary::{apply_replacements, DictionaryStore};
use lf_core::formatting::apply_spoken_formatting;
use lf_core::hotphrases::HotPhraseStore;
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;

use crate::hotcommands::{self, config_repos, HotCommandResult};
use crate::http_profiles::{
    bind_secret, origin, secret_bound, secret_name as http_secret_name, validate_profile,
    MAX_PROFILES,
};
use crate::manager::AgentManager;
use crate::models::{
    is_active, is_terminal, is_valid_state, new_short_id, truncate_chars, utc_now, AgentError,
    ACTIVE_STATES, MAX_PROMPT_CHARS, TERMINAL_STATES,
};

pub const MAX_BODY_BYTES: usize = 256 * 1024;
pub const MAX_WAIT_SECONDS: f64 = 25.0;
pub const MAX_WAITERS: usize = 16;

static SECRET_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^agent_[a-z0-9_]{1,60}$").expect("valid regex"));

#[derive(Clone)]
pub struct ApiState {
    pub manager: Arc<AgentManager>,
    pub waiters: Arc<Semaphore>,
}

impl ApiState {
    pub fn new(manager: Arc<AgentManager>) -> Self {
        Self {
            manager,
            waiters: Arc::new(Semaphore::new(MAX_WAITERS)),
        }
    }
}

pub fn build_router(manager: Arc<AgentManager>) -> Router {
    let state = ApiState::new(manager);
    Router::new()
        .route("/status", get(agents_status))
        .route("/providers", get(agents_providers))
        .route(
            "/providers/{provider_id}/check",
            post(agents_provider_check),
        )
        .route(
            "/providers/{provider_id}/secret",
            put(agents_provider_secret),
        )
        .route(
            "/http-profiles",
            get(agents_http_profiles).post(agents_http_profile_add),
        )
        .route(
            "/http-profiles/{profile_id}",
            put(agents_http_profile_update).delete(agents_http_profile_delete),
        )
        .route("/sessions", get(agents_sessions).post(agents_launch))
        .route(
            "/sessions/{session_id}",
            get(agents_session).delete(agents_delete),
        )
        .route("/sessions/{session_id}/cancel", post(agents_cancel))
        .route("/sessions/{session_id}/messages", post(agents_message))
        .route("/sessions/{session_id}/events", get(agents_events))
        .route("/changes", get(agents_changes))
        .route("/hot-commands", get(agents_rules).post(agents_rule_add))
        .route("/hot-commands/test", post(agents_rule_test))
        .route(
            "/hot-commands/{rule_id}",
            put(agents_rule_update).delete(agents_rule_delete),
        )
        .fallback(not_found_fallback)
        .with_state(state)
}

async fn not_found_fallback(State(state): State<ApiState>) -> Response {
    error_response(&state.manager, AgentError::NotFound("Not Found".into()))
}

fn error_response(manager: &AgentManager, err: AgentError) -> Response {
    let status = err.status();
    let is_queue_full = matches!(err, AgentError::QueueFull);
    let body = err.to_envelope(|text| manager.redactor.redact(text));
    let mut response = (status, Json(body)).into_response();
    if is_queue_full {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    }
    response
}

fn json_ok(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn request_is_local(req: &Request) -> bool {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    lf_server::local::is_local(peer, req.headers())
}

fn require_local(manager: &AgentManager, is_local: bool) -> Result<(), AgentError> {
    if manager
        .config()
        .field_bool("agent_allow_remote")
        .unwrap_or(false)
    {
        return Ok(());
    }
    if !is_local {
        return Err(AgentError::LocalOnly);
    }
    Ok(())
}

fn require_strictly_local(is_local: bool) -> Result<(), AgentError> {
    if !is_local {
        return Err(AgentError::LocalOnly);
    }
    Ok(())
}

fn require_enabled(manager: &AgentManager) -> Result<(), AgentError> {
    if !manager
        .config()
        .field_bool("agents_enabled")
        .unwrap_or(false)
    {
        return Err(AgentError::AgentsDisabled);
    }
    Ok(())
}

async fn read_json_object(body: Body, optional: bool) -> Result<Map<String, Value>, AgentError> {
    let bytes = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| AgentError::Validation("request body is too large".into()))?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        if optional {
            return Ok(Map::new());
        }
        return Err(AgentError::Validation("expected a JSON object".into()));
    }
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|_| AgentError::Validation("invalid JSON".into()))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(AgentError::Validation("expected a JSON object".into())),
    }
}

fn query_params(req: &Request) -> HashMap<String, String> {
    url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn int_param(
    params: &HashMap<String, String>,
    name: &str,
    default: i64,
    low: i64,
    high: i64,
) -> Result<i64, AgentError> {
    let Some(raw) = params.get(name) else {
        return Ok(default);
    };
    if raw.is_empty() {
        return Ok(default);
    }
    let value: i64 = raw
        .parse()
        .map_err(|_| AgentError::Validation(format!("{name} must be an integer")))?;
    if !(low..=high).contains(&value) {
        return Err(AgentError::Validation(format!(
            "{name} must be {low} to {high}"
        )));
    }
    Ok(value)
}

fn wait_param(params: &HashMap<String, String>) -> Result<f64, AgentError> {
    let Some(raw) = params.get("wait") else {
        return Ok(0.0);
    };
    if raw.is_empty() {
        return Ok(0.0);
    }
    let value: f64 = raw
        .parse()
        .map_err(|_| AgentError::Validation("wait must be a number".into()))?;
    if !value.is_finite() || !(0.0..=MAX_WAIT_SECONDS).contains(&value) {
        return Err(AgentError::Validation(format!(
            "wait must be 0 to {}",
            MAX_WAIT_SECONDS as u64
        )));
    }
    Ok(value)
}

/// Race-free async long-poll bounded by `MAX_WAITERS` concurrent waiters.
pub async fn hold<F>(
    notify: &tokio::sync::Notify,
    waiters: &Arc<Semaphore>,
    mut ready: F,
    seconds: f64,
) -> bool
where
    F: FnMut() -> bool,
{
    let Ok(_permit) = waiters.clone().try_acquire_owned() else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if ready() {
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        if tokio::time::timeout(remaining, notified).await.is_err() {
            break;
        }
    }
    true
}

fn known_entry(
    manager: &AgentManager,
    provider_id: &str,
    profile_id: &str,
) -> Result<(), AgentError> {
    if !manager.known_provider(provider_id) {
        return Err(AgentError::NotFound(format!(
            "unknown provider '{}'",
            truncate_chars(provider_id, 40)
        )));
    }
    if provider_id == "http" {
        if profile_id.is_empty() || manager.profile("http", profile_id).is_none() {
            return Err(AgentError::NotFound("unknown HTTP agent profile".into()));
        }
    } else if !profile_id.is_empty() {
        return Err(AgentError::Validation(
            "profile is only used by the http provider".into(),
        ));
    }
    Ok(())
}

// -- status, providers, secrets -----------------------------------------------

async fn agents_status(State(state): State<ApiState>) -> Response {
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || mgr.status()).await {
        Ok(val) => json_ok(StatusCode::OK, val),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_providers(State(state): State<ApiState>) -> Response {
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || json!({ "providers": mgr.provider_entries() })).await
    {
        Ok(val) => json_ok(StatusCode::OK, val),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_provider_check(
    State(state): State<ApiState>,
    Path(provider_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), true).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    if body.keys().any(|k| k != "profile") {
        return error_response(
            &state.manager,
            AgentError::Validation("body may only contain a profile string".into()),
        );
    }
    let profile_id = match body.get("profile") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return error_response(
                &state.manager,
                AgentError::Validation("body may only contain a profile string".into()),
            )
        }
    };
    if let Err(err) = known_entry(&state.manager, &provider_id, &profile_id) {
        return error_response(&state.manager, err);
    }
    let mgr = state.manager.clone();
    let check_task =
        tokio::task::spawn_blocking(move || mgr.provider_entry(&provider_id, &profile_id, true));
    match tokio::time::timeout(Duration::from_secs(20), check_task).await {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        _ => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_provider_secret(
    State(state): State<ApiState>,
    Path(provider_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_strictly_local(is_local) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    if body
        .keys()
        .any(|k| !matches!(k.as_str(), "name" | "value" | "profile"))
    {
        return error_response(
            &state.manager,
            AgentError::Validation("unknown field(s)".into()),
        );
    }
    let Some(value) = body.get("value").and_then(Value::as_str).map(String::from) else {
        return error_response(
            &state.manager,
            AgentError::Validation("name, value and profile must be strings".into()),
        );
    };
    let name = match body.get("name") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return error_response(
                &state.manager,
                AgentError::Validation("name, value and profile must be strings".into()),
            )
        }
    };
    let profile_id = match body.get("profile") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return error_response(
                &state.manager,
                AgentError::Validation("name, value and profile must be strings".into()),
            )
        }
    };
    let mgr = state.manager.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        known_entry(&mgr, &provider_id, &profile_id)?;
        let provider = mgr.provider_for(&provider_id, &profile_id)?;
        let names = provider.secret_names();
        let target_name = if name.is_empty() {
            if names.len() != 1 {
                return Err(AgentError::Validation(
                    "name is required for this provider".into(),
                ));
            }
            names[0].clone()
        } else {
            name
        };
        if !SECRET_NAME_RE.is_match(&target_name) || !names.contains(&target_name) {
            return Err(AgentError::Validation(
                "this provider does not use that secret".into(),
            ));
        }
        if !value.is_empty() {
            mgr.ctx.secrets.set_secret(&target_name, &value)?;
            mgr.redactor.add(&target_name, &value);
            if provider_id == "http" {
                bind_secret(&mgr.profiles, &profile_id)?;
            }
        } else if let Err(err) = mgr.ctx.secrets.delete_secret(&target_name) {
            if !mgr.ctx.secrets.get_secret(&target_name).is_empty() {
                return Err(err);
            }
        }
        mgr.refresh_redactor();
        log::info!(
            "agent secret {} {}",
            target_name,
            if value.is_empty() { "cleared" } else { "set" }
        );
        Ok(mgr.provider_entry(&provider_id, &profile_id, false))
    })
    .await;
    match res {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

// -- HTTP profiles ------------------------------------------------------------

fn profile_out(manager: &AgentManager, profile: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in profile {
        if k != "secret_origin" && k != "secret_source" {
            out.insert(k.clone(), v.clone());
        }
    }
    let id = profile
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_set = secret_bound(profile) && !manager.ctx.get_secret(&http_secret_name(id)).is_empty();
    out.insert("secret_set".into(), Value::Bool(is_set));
    Value::Object(out)
}

async fn agents_http_profiles(State(state): State<ApiState>) -> Response {
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || {
        let profiles: Vec<Value> = mgr
            .profiles
            .list()
            .iter()
            .filter(|p| {
                p.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            })
            .map(|p| profile_out(&mgr, p))
            .collect();
        json!({ "profiles": profiles })
    })
    .await
    {
        Ok(val) => json_ok(StatusCode::OK, val),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_http_profile_add(State(state): State<ApiState>, req: Request) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_strictly_local(is_local) {
        return error_response(&state.manager, err);
    }
    let mut body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    for key in ["id", "created_at", "updated_at", "secret_set"] {
        body.remove(key);
    }
    let mgr = state.manager.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        let config = mgr.config();
        let own_port = mgr.ctx.own_port(&config);
        let validated = validate_profile(&body, None, own_port)?;
        let base_url = validated
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let orig = origin(base_url)?;
        let now = utc_now();
        let mut entry = Map::new();
        entry.insert("id".into(), Value::String(new_short_id()));
        for (k, v) in validated {
            entry.insert(k, v);
        }
        entry.insert("created_at".into(), Value::String(now.clone()));
        entry.insert("updated_at".into(), Value::String(now));
        entry.insert("secret_origin".into(), Value::String(orig));
        mgr.profiles.mutate(|profiles| {
            if profiles.len() >= MAX_PROFILES {
                return Err(AgentError::Validation(format!(
                    "at most {MAX_PROFILES} HTTP agent profiles"
                )));
            }
            profiles.push(entry.clone());
            Ok(())
        })?;
        mgr.refresh_redactor();
        Ok(profile_out(&mgr, &entry))
    })
    .await;
    match res {
        Ok(Ok(val)) => json_ok(StatusCode::CREATED, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_http_profile_update(
    State(state): State<ApiState>,
    Path(profile_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_strictly_local(is_local) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    let mgr = state.manager.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        let config = mgr.config();
        let own_port = mgr.ctx.own_port(&config);
        let (result, origin_changed) = mgr.profiles.mutate(|profiles| {
            let Some(pos) = profiles
                .iter()
                .position(|p| p.get("id").and_then(Value::as_str) == Some(profile_id.as_str()))
            else {
                return Err(AgentError::NotFound("unknown HTTP agent profile".into()));
            };
            let current = profiles[pos].clone();
            let updated = validate_profile(&body, Some(&current), own_port)?;
            let old_base = current
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let new_base = updated
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let old_origin = origin(old_base)?;
            let new_origin = origin(new_base)?;
            let origin_changed = new_origin != old_origin;
            let entry = &mut profiles[pos];
            if !entry.contains_key("secret_origin") {
                entry.insert("secret_origin".into(), Value::String(old_origin));
            }
            for op in ["status", "message", "cancel"] {
                entry.remove(op);
            }
            for (k, v) in updated {
                entry.insert(k, v);
            }
            entry.insert("updated_at".into(), Value::String(utc_now()));
            Ok((entry.clone(), origin_changed))
        })?;
        if origin_changed {
            let _ = mgr
                .ctx
                .secrets
                .delete_secret(&http_secret_name(&profile_id));
            log::info!(
                "HTTP agent profile {profile_id} moved to a new origin; its token was removed"
            );
        }
        mgr.refresh_redactor();
        Ok(profile_out(&mgr, &result))
    })
    .await;
    match res {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_http_profile_delete(
    State(state): State<ApiState>,
    Path(profile_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_strictly_local(is_local) {
        return error_response(&state.manager, err);
    }
    let mgr = state.manager.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        if let Some(active) = mgr
            .store
            .list()
            .into_iter()
            .find(|s| s.provider == "http" && s.profile == profile_id && is_active(&s.state))
        {
            return Err(AgentError::session_conflict(
                active.id,
                active.state,
                TERMINAL_STATES,
            ));
        }
        mgr.profiles.mutate(|profiles| {
            let before = profiles.len();
            profiles.retain(|p| p.get("id").and_then(Value::as_str) != Some(profile_id.as_str()));
            if profiles.len() == before {
                return Err(AgentError::NotFound("unknown HTTP agent profile".into()));
            }
            Ok(())
        })?;
        let _ = mgr
            .ctx
            .secrets
            .delete_secret(&http_secret_name(&profile_id));
        mgr.refresh_redactor();
        Ok(json!({ "deleted": true }))
    })
    .await;
    match res {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

// -- sessions -----------------------------------------------------------------

async fn agents_launch(State(state): State<ApiState>, req: Request) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    if let Err(err) = require_enabled(&state.manager) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => Value::Object(b),
        Err(err) => return error_response(&state.manager, err),
    };
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || mgr.launch(&body)).await {
        Ok(Ok((session, created))) => json_ok(
            if created {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            json!({ "session": session.to_api() }),
        ),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

fn parse_state_filter(raw: &str) -> Result<Option<HashSet<String>>, AgentError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let mut out = HashSet::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if part == "active" {
            out.extend(ACTIVE_STATES.iter().map(|s| (*s).to_string()));
        } else if part == "terminal" {
            out.extend(TERMINAL_STATES.iter().map(|s| (*s).to_string()));
        } else if is_valid_state(part) {
            out.insert(part.to_string());
        } else {
            return Err(AgentError::Validation(format!(
                "unknown state '{}'",
                truncate_chars(part, 40)
            )));
        }
    }
    Ok(Some(out))
}

async fn agents_sessions(State(state): State<ApiState>, req: Request) -> Response {
    let params = query_params(&req);
    let allowed = [
        "state", "provider", "origin", "root_id", "q", "limit", "before", "token",
    ];
    let mut unknown: Vec<&str> = params
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return error_response(
            &state.manager,
            AgentError::Validation(format!("unknown parameter(s): {}", unknown.join(", "))),
        );
    }
    let states = match parse_state_filter(params.get("state").map(String::as_str).unwrap_or("")) {
        Ok(s) => s,
        Err(err) => return error_response(&state.manager, err),
    };
    let limit = match int_param(&params, "limit", 50, 1, 200) {
        Ok(l) => l as usize,
        Err(err) => return error_response(&state.manager, err),
    };
    let origin = params.get("origin").cloned().unwrap_or_default();
    if !origin.is_empty() && !matches!(origin.as_str(), "api" | "cli" | "hot_command") {
        return error_response(
            &state.manager,
            AgentError::Validation("origin must be api, cli or hot_command".into()),
        );
    }
    let provider = params.get("provider").cloned().unwrap_or_default();
    let root_id = params.get("root_id").cloned().unwrap_or_default();
    let q = truncate_chars(params.get("q").map(String::as_str).unwrap_or(""), 200);
    let before = params.get("before").cloned().unwrap_or_default();

    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        let (page, cursor) = mgr.list_sessions(
            states.as_ref(),
            &provider,
            &origin,
            &root_id,
            &q,
            limit,
            &before,
        )?;
        Ok(json!({
            "sessions": page.iter().map(|s| s.to_summary()).collect::<Vec<_>>(),
            "next_cursor": cursor,
            "revision": mgr.store.revision(),
            "counts": mgr.store.counts(),
        }))
    })
    .await
    {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_session(State(state): State<ApiState>, Path(session_id): Path<String>) -> Response {
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || mgr.store.require(&session_id)).await {
        Ok(Ok(session)) => json_ok(StatusCode::OK, json!({ "session": session.to_api() })),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_cancel(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), true).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    if !body.is_empty() {
        return error_response(
            &state.manager,
            AgentError::Validation("cancel takes no body fields".into()),
        );
    }
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || mgr.cancel(&session_id)).await {
        Ok(Ok(session)) => json_ok(StatusCode::OK, json!({ "session": session.to_api() })),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_message(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    if let Err(err) = require_enabled(&state.manager) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    if body.keys().any(|k| k != "text") {
        return error_response(
            &state.manager,
            AgentError::Validation("body may only contain text".into()),
        );
    }
    let text = body.get("text").and_then(Value::as_str).map(String::from);
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || mgr.send_message(&session_id, text.as_deref())).await
    {
        Ok(Ok((session, event))) => json_ok(
            StatusCode::ACCEPTED,
            json!({ "session": session.to_api(), "event": event.to_value() }),
        ),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_delete(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || mgr.delete(&session_id)).await {
        Ok(Ok(())) => json_ok(StatusCode::OK, json!({ "deleted": true })),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_events(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let params = query_params(&req);
    let after = match int_param(&params, "after", 0, 0, i64::MAX / 2) {
        Ok(v) => v as u64,
        Err(err) => return error_response(&state.manager, err),
    };
    let limit = match int_param(&params, "limit", 200, 1, 500) {
        Ok(v) => v as usize,
        Err(err) => return error_response(&state.manager, err),
    };
    let wait = match wait_param(&params) {
        Ok(v) => v,
        Err(err) => return error_response(&state.manager, err),
    };
    let session = match state.manager.store.require(&session_id) {
        Ok(s) => s,
        Err(err) => return error_response(&state.manager, err),
    };
    let mut waited = false;
    if wait > 0.0 && session.last_seq <= after && !is_terminal(&session.state) {
        let store = state.manager.store.clone();
        let sid = session_id.clone();
        waited = hold(
            &state.manager.notify,
            &state.waiters,
            move || match store.get(&sid) {
                None => true,
                Some(cur) => cur.last_seq > after || is_terminal(&cur.state),
            },
            wait,
        )
        .await;
    }
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        let current = mgr.store.require(&session_id)?;
        let mut events = mgr.store.events(&session_id, after, limit + 1);
        let has_more = events.len() > limit;
        events.truncate(limit);
        let next_after = events.last().map(|e| e.seq).unwrap_or(after);
        Ok(json!({
            "events": events.iter().map(|e| e.to_value()).collect::<Vec<_>>(),
            "next_after": next_after,
            "last_seq": current.last_seq,
            "has_more": has_more,
            "state": current.state,
            "terminal": is_terminal(&current.state),
            "waited": waited,
        }))
    })
    .await
    {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_changes(State(state): State<ApiState>, req: Request) -> Response {
    let params = query_params(&req);
    let since = match int_param(&params, "since", 0, 0, i64::MAX / 2) {
        Ok(v) => v as u64,
        Err(err) => return error_response(&state.manager, err),
    };
    let wait = match wait_param(&params) {
        Ok(v) => v,
        Err(err) => return error_response(&state.manager, err),
    };
    let mut waited = false;
    if wait > 0.0 && state.manager.store.revision() <= since {
        let store = state.manager.store.clone();
        waited = hold(
            &state.manager.notify,
            &state.waiters,
            move || store.revision() != since,
            wait,
        )
        .await;
    }
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || {
        let changes = mgr.store.changes(since);
        json!({
            "revision": changes.revision,
            "sessions": changes.sessions.iter().map(|s| s.to_summary()).collect::<Vec<_>>(),
            "deleted": changes.deleted,
            "reset": changes.reset,
            "counts": mgr.store.counts(),
            "waited": waited,
        })
    })
    .await
    {
        Ok(val) => json_ok(StatusCode::OK, val),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

// -- hot commands -------------------------------------------------------------

fn enabled_hot_phrase_triggers(manager: &AgentManager) -> Vec<String> {
    let store = HotPhraseStore::new(&manager.hot_phrases_path);
    store
        .enabled()
        .unwrap_or_default()
        .into_iter()
        .map(|(trigger, _)| trigger)
        .collect()
}

pub fn prompt_transform_for(
    config: &Config,
    dictionary_path: Option<&std::path::Path>,
) -> impl Fn(&str) -> String {
    let store = DictionaryStore::new(dictionary_path.map(std::path::Path::to_path_buf));
    let pairs = store.replacements();
    let spoken = config.field_bool("spoken_punctuation").unwrap_or(true);
    move |text: &str| {
        let replaced = apply_replacements(text, &pairs);
        if spoken {
            apply_spoken_formatting(&replaced)
        } else {
            replaced
        }
    }
}

async fn agents_rules(State(state): State<ApiState>) -> Response {
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || {
        let rules: Vec<Value> = mgr
            .hot_commands
            .list()
            .into_iter()
            .map(Value::Object)
            .collect();
        json!({ "rules": rules })
    })
    .await
    {
        Ok(val) => json_ok(StatusCode::OK, val),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_rule_add(State(state): State<ApiState>, req: Request) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        let config = mgr.config();
        let phrases = enabled_hot_phrase_triggers(&mgr);
        let known = |id: &str| mgr.known_provider(id);
        let rule = hotcommands::add_rule(&mgr.hot_commands, &body, &config, &known, &phrases)?;
        Ok(Value::Object(rule))
    })
    .await
    {
        Ok(Ok(val)) => json_ok(StatusCode::CREATED, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_rule_update(
    State(state): State<ApiState>,
    Path(rule_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || -> Result<Value, AgentError> {
        let config = mgr.config();
        let phrases = enabled_hot_phrase_triggers(&mgr);
        let known = |id: &str| mgr.known_provider(id);
        let rule = hotcommands::update_rule(
            &mgr.hot_commands,
            &rule_id,
            &body,
            &config,
            &known,
            &phrases,
        )?;
        Ok(Value::Object(rule))
    })
    .await
    {
        Ok(Ok(val)) => json_ok(StatusCode::OK, val),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_rule_delete(
    State(state): State<ApiState>,
    Path(rule_id): Path<String>,
    req: Request,
) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || hotcommands::delete_rule(&mgr.hot_commands, &rule_id))
        .await
    {
        Ok(Ok(())) => json_ok(StatusCode::OK, json!({ "deleted": true })),
        Ok(Err(err)) => error_response(&state.manager, err),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}

async fn agents_rule_test(State(state): State<ApiState>, req: Request) -> Response {
    let is_local = request_is_local(&req);
    if let Err(err) = require_local(&state.manager, is_local) {
        return error_response(&state.manager, err);
    }
    if let Err(err) = require_enabled(&state.manager) {
        return error_response(&state.manager, err);
    }
    let body = match read_json_object(req.into_body(), false).await {
        Ok(b) => b,
        Err(err) => return error_response(&state.manager, err),
    };
    if body.keys().any(|k| k != "text") {
        return error_response(
            &state.manager,
            AgentError::Validation(
                "body must be {\"text\": \"…\"} (at most 20000 characters)".into(),
            ),
        );
    }
    let Some(text) = body.get("text").and_then(Value::as_str).map(String::from) else {
        return error_response(
            &state.manager,
            AgentError::Validation(
                "body must be {\"text\": \"…\"} (at most 20000 characters)".into(),
            ),
        );
    };
    if text.chars().count() > MAX_PROMPT_CHARS {
        return error_response(
            &state.manager,
            AgentError::Validation(
                "body must be {\"text\": \"…\"} (at most 20000 characters)".into(),
            ),
        );
    }
    let mgr = state.manager.clone();
    match tokio::task::spawn_blocking(move || {
        let config = mgr.config();
        if !config.field_bool("agent_hot_commands").unwrap_or(false) {
            return HotCommandResult::unmatched("feature_off").to_value();
        }
        let repos = config_repos(&config);
        let default_repo = config.field_str("agent_default_repo").unwrap_or_default();
        let rules = mgr.hot_commands.list();
        let compiled = hotcommands::compile_rules(&rules, &repos, default_repo);
        let transform = prompt_transform_for(&config, mgr.dictionary_path.as_deref());
        let known = |id: &str| mgr.known_provider(id);
        let mut result = hotcommands::evaluate(&text, &compiled, Some(&transform), Some(&known));
        result.prompt = mgr.redactor.redact(&result.prompt);
        result.to_value()
    })
    .await
    {
        Ok(val) => json_ok(StatusCode::OK, val),
        Err(_) => error_response(
            &state.manager,
            AgentError::Internal("internal error".into()),
        ),
    }
}
