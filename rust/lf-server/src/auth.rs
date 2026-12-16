use crate::{error, ServerState};
use axum::{
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use std::{collections::HashMap, sync::Arc};
use subtle::ConstantTimeEq;

/// Intentionally has no Debug implementation: this value is a credential.
pub(crate) struct Auth {
    pub token: String,
}

impl Auth {
    pub fn new(token: String) -> Self {
        Self { token }
    }

    pub fn load() -> anyhow::Result<Self> {
        Ok(Self::new(lf_core::apitoken::load()?))
    }
}

pub(crate) fn query_values(query: Option<&str>) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

pub(crate) fn scope_path(request: &Request) -> String {
    // ASGI scope['path'] is percent-decoded; URI/Host reconstruction is unsafe.
    percent_encoding::percent_decode_str(request.uri().path())
        .decode_utf8_lossy()
        .into_owned()
}

fn loopback_host(host: &str) -> bool {
    // urllib.parse does not normalize IPv4 shorthand or percent-decode hosts.
    // A WHATWG URL parser would turn 127.1 into 127.0.0.1 here.
    let host = host.replace(['\t', '\r', '\n'], "");
    let authority = host.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or_default();
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split_once(']').is_some_and(|(host, _)| host == "::1");
    }
    if authority.contains(['[', ']']) {
        return false;
    }
    matches!(
        authority
            .split(':')
            .next()
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "localhost" | "127.0.0.1"
    )
}

pub(crate) async fn authenticate(
    State(state): State<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = scope_path(&request);
    if matches!(path.as_str(), "/healthz" | "/favicon.ico") {
        return next.run(request).await;
    }
    let query = query_values(request.uri().query());
    let supplied = request
        .headers()
        .get("X-Localflow-Token")
        .and_then(|h| h.to_str().ok())
        .filter(|s| !s.is_empty())
        .or_else(|| query.get("token").map(String::as_str))
        .unwrap_or_default();
    let valid = {
        let auth = state.auth.lock().unwrap();
        !supplied.is_empty()
            && !auth.token.is_empty()
            && bool::from(supplied.as_bytes().ct_eq(auth.token.as_bytes()))
    };
    if !valid {
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        return if loopback_host(host) {
            error(401, "invalid API token")
        } else {
            error(403, "invalid host")
        };
    }
    if path == "/transcribe"
        && request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_default()
            > crate::MAX_UPLOAD_BYTES as u64
    {
        return error(413, "upload too large");
    }
    next.run(request).await
}
