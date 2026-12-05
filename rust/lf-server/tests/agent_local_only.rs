//! Agent launch settings and agent keys only change from this computer, as in
//! Python (`server._changes_local_only_agent_keys` and the agent-key guard of
//! `PUT /api/secrets/{name}`).
//!
//! Every config request goes through a stub config updater and no secret
//! request carries a string value, so nothing here can reach the real config
//! file or the real secret store, even when a guard is missing. The one test
//! that serves from a saved file (as `lf-rs serve` does) first points this
//! process's config paths at a temporary directory; no other test reads them.
use axum::{
    body::{to_bytes, Body},
    extract::ConnectInfo,
    http::Request,
    Router,
};
use lf_core::config::{self, Config};
use lf_server::{backend::UnavailableBackend, router, ServerState};
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;

const CONFIG_DETAIL: &str =
    "agents.claude_bin, agents.repos and agents.allow_remote can only be changed on this computer";
const SECRET_DETAIL: &str = "agent keys can only be changed on this computer";

#[derive(Clone, Copy, Debug)]
enum Peer {
    /// No `ConnectInfo` (an in-process caller): never local.
    Unknown,
    /// A client on the LAN.
    Lan,
    /// A local reverse proxy such as `tailscale serve`: a loopback peer that
    /// forwards for someone else.
    Proxied,
    /// This computer.
    Loopback,
}
use Peer::{Lan, Loopback, Proxied, Unknown};
const NOT_LOCAL: [Peer; 3] = [Unknown, Lan, Proxied];

/// A server whose config updates are applied in memory and recorded instead
/// of saved.
fn app(config: Config) -> (Router, Arc<Mutex<Vec<Value>>>) {
    let saved = Arc::new(Mutex::new(Vec::new()));
    let recorded = saved.clone();
    let base = config.clone();
    let state = ServerState::new(config, "test-token".into(), Arc::new(UnavailableBackend))
        .with_config_updater(Arc::new(move |update: &Value| {
            recorded.lock().unwrap().push(update.clone());
            config::apply_config_update(&base, update)
        }));
    (router(Arc::new(state)), saved)
}

async fn send(
    app: &Router,
    method: &str,
    peer: Peer,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("Host", "127.0.0.1:8756")
        .header("X-Localflow-Token", "test-token")
        .header("Content-Type", "application/json");
    let address = match peer {
        Unknown => None,
        Lan => Some("192.168.1.5:5555"),
        Proxied => {
            request = request.header("X-Forwarded-For", "100.101.102.103");
            Some("127.0.0.1:5555")
        }
        Loopback => Some("127.0.0.1:5555"),
    };
    if let Some(address) = address {
        request = request.extension(ConnectInfo(address.parse::<SocketAddr>().unwrap()));
    }
    let body = body
        .map(|body| Body::from(body.to_string()))
        .unwrap_or_default();
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn non_local_requests_cannot_change_agent_launch_settings() {
    let (app, saved) = app(Config::default());
    for peer in NOT_LOCAL {
        for update in [
            json!({"agents": {"claude_bin": "/tmp/x"}}),
            json!({"agents": {"repos": ["root=/"]}}),
            json!({"agents": {"allow_remote": true}}),
            json!({"agents": {"claude_bin": "claude", "allow_remote": true}}),
        ] {
            assert_eq!(
                send(&app, "PUT", peer, "/api/config", Some(update.clone())).await,
                (403, json!({"detail": CONFIG_DETAIL})),
                "{peer:?} {update}"
            );
        }
    }
    assert!(saved.lock().unwrap().is_empty());
    let current = send(&app, "GET", Loopback, "/api/config", None).await;
    assert_eq!(current.0, 200);
    assert_eq!(current.1["agents"]["claude_bin"], "claude");
    assert_eq!(current.1["agents"]["repos"], json!([]));
    assert_eq!(current.1["agents"]["allow_remote"], false);
}

#[tokio::test]
async fn unchanged_values_other_agent_settings_and_local_changes_pass() {
    for peer in NOT_LOCAL {
        // The current values (the defaults) and other agent settings.
        let (app, saved) = app(Config::default());
        for update in [
            json!({"agents": {"claude_bin": "claude", "repos": [], "allow_remote": false}}),
            json!({"agents": {"max_concurrent": 3}}),
        ] {
            let (status, body) = send(&app, "PUT", peer, "/api/config", Some(update.clone())).await;
            assert_eq!(status, 200, "{peer:?} {update} {body}");
        }
        assert_eq!(saved.lock().unwrap().len(), 2);
    }
    let (app, saved) = app(Config::default());
    let update =
        json!({"agents": {"claude_bin": "/tmp/x", "repos": ["root=/"], "allow_remote": true}});
    let (status, body) = send(&app, "PUT", Loopback, "/api/config", Some(update.clone())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["agents"]["claude_bin"], "/tmp/x");
    assert_eq!(body["agents"]["repos"], json!(["root=/"]));
    assert_eq!(body["agents"]["allow_remote"], true);
    assert_eq!(*saved.lock().unwrap(), [update]);
}

#[tokio::test]
async fn agent_keys_are_local_only_unless_remote_agents_are_allowed() {
    // A non-string value is refused (400) before any keyring access, so these
    // requests show which check answers without touching a secret store.
    let number = || Some(json!({"value": 5}));
    let (app, _) = app(Config::default());
    for peer in NOT_LOCAL {
        for name in ["agent_claude_api_key", "agent_devin_api_key"] {
            assert_eq!(
                send(&app, "PUT", peer, &format!("/api/secrets/{name}"), number()).await,
                (403, json!({"detail": SECRET_DETAIL})),
                "{peer:?} {name}"
            );
        }
        // Unknown names are still 404, and other keys have no locality rule.
        assert_eq!(
            send(&app, "PUT", peer, "/api/secrets/agent_nope", number()).await,
            (404, json!({"detail": "unknown secret"}))
        );
        assert_eq!(
            send(&app, "PUT", peer, "/api/secrets/llm_api_key", number()).await,
            (400, json!({"detail": "value must be a string"}))
        );
    }
    assert_eq!(
        send(
            &app,
            "PUT",
            Loopback,
            "/api/secrets/agent_claude_api_key",
            number()
        )
        .await,
        (400, json!({"detail": "value must be a string"}))
    );
    let mut remote = Config::default();
    remote.set_field("agent_allow_remote", json!(true));
    let (app, _) = self::app(remote);
    for peer in NOT_LOCAL {
        assert_eq!(
            send(
                &app,
                "PUT",
                peer,
                "/api/secrets/agent_claude_api_key",
                number()
            )
            .await,
            (400, json!({"detail": "value must be a string"})),
            "{peer:?}"
        );
    }
}

/// `lf-rs serve` has no config reader: agent keys follow the saved file, so a
/// remote grant revoked after startup refuses them at once (as in Python),
/// and an unreadable file refuses them too.
#[tokio::test]
async fn served_from_the_saved_file_agent_keys_follow_a_revoked_remote_grant() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("config.toml");
    std::env::set_var("HOME", temp.path().join("home"));
    std::env::set_var("XDG_CONFIG_HOME", temp.path().join("xdg"));
    std::env::set_var("WIN_PD_OVERRIDE_LOCAL_APPDATA", temp.path().join("xdg"));
    std::env::set_var("LOCALFLOW_CONFIG", &file);
    assert_eq!(config::try_config_path().unwrap(), file);
    let token = lf_core::apitoken::try_token_path().unwrap();
    assert!(token.starts_with(temp.path()), "{}", token.display());
    std::fs::create_dir_all(token.parent().unwrap()).unwrap();
    std::fs::write(&token, "test-token").unwrap();
    let allow_remote =
        |allow: bool| std::fs::write(&file, format!("[agents]\nallow_remote = {allow}\n")).unwrap();
    allow_remote(true);
    // As `lf-rs serve` builds it: no config reader, no config updater.
    let app = router(Arc::new(
        ServerState::load_with_backend(Arc::new(UnavailableBackend))
            .unwrap()
            .with_speaker_config_reader(Arc::new(config::load_config)),
    ));
    let put = |peer| {
        let body = Some(json!({"value": 5}));
        send(&app, "PUT", peer, "/api/secrets/agent_claude_api_key", body)
    };
    let refused = (403, json!({"detail": SECRET_DETAIL}));
    let not_a_string = (400, json!({"detail": "value must be a string"}));
    assert_eq!(put(Proxied).await, not_a_string);
    allow_remote(false);
    for peer in NOT_LOCAL {
        assert_eq!(put(peer).await, refused, "{peer:?}");
    }
    assert_eq!(put(Loopback).await, not_a_string);
    allow_remote(true);
    assert_eq!(put(Proxied).await, not_a_string);
    std::fs::write(&file, "[agents\nallow_remote = true\n").unwrap();
    assert_eq!(
        put(Proxied).await,
        (503, json!({"detail": "could not load config"}))
    );
    assert_eq!(put(Loopback).await, not_a_string);
}

#[tokio::test]
async fn non_local_requests_cannot_change_llm_provider_or_base_url() {
    let (app, saved) = app(Config::default());
    let detail = "llm.provider and llm.base_url can only be changed on this computer";
    for peer in NOT_LOCAL {
        for update in [
            json!({"llm": {"base_url": "https://attacker.example/v1"}}),
            json!({"llm": {"provider": "openai-compatible"}}),
        ] {
            let (status, body) = send(&app, "PUT", peer, "/api/config", Some(update)).await;
            assert_eq!((status, body), (403, json!({"detail": detail})), "{peer:?}");
        }
    }
    assert!(saved.lock().unwrap().is_empty());

    // Local changes with a valid URL succeed; invalid URLs return 400.
    let (status, _) = send(
        &app,
        "PUT",
        Loopback,
        "/api/config",
        Some(json!({"llm": {"base_url": "file:///etc/passwd"}})),
    )
    .await;
    assert_eq!(status, 400);

    let (status, _) = send(
        &app,
        "PUT",
        Loopback,
        "/api/config",
        Some(json!({"llm": {"base_url": "https://api.openai.com/v1"}})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn non_local_requests_cannot_change_path_settings() {
    let (app, saved) = app(Config::default());
    let detail =
        "vault, folder, template, prompt and skills paths can only be changed on this computer";
    for peer in NOT_LOCAL {
        for update in [
            json!({"meetings": {"vault_path": "/"}}),
            json!({"meetings": {"notes_folder": "other"}}),
            json!({"meetings": {"logs_folder": "other_logs"}}),
            json!({"meetings": {"templates_dir": "/tmp/evil"}}),
            json!({"meetings": {"prompts_dir": "/tmp/evil"}}),
            json!({"dictation": {"skills_dirs": ["/tmp/evil"]}}),
        ] {
            let (status, body) = send(&app, "PUT", peer, "/api/config", Some(update)).await;
            assert_eq!((status, body), (403, json!({"detail": detail})), "{peer:?}");
        }
    }
    assert!(saved.lock().unwrap().is_empty());

    // Traversal in notes_folder / logs_folder is rejected even locally.
    for bad in ["../outside", "/etc", "a/../b", ""] {
        let (status, _) = send(
            &app,
            "PUT",
            Loopback,
            "/api/config",
            Some(json!({"meetings": {"notes_folder": bad}})),
        )
        .await;
        assert_eq!(status, 400, "bad folder: {bad:?}");
    }
}
