//! Integration tests for all 21 `/api/agents/*` (`agents-api v1`) routes mounted
//! inside `lf-server`, including auth, locality guards, long-polling, profiles,
//! secrets, pagination, and hot-command rules.

use std::net::SocketAddr;
use std::sync::atomic::AtomicU16;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use lf_agents::api::{hold, MAX_WAITERS};
use lf_agents::secrets::MemorySecretStore;
use lf_agents::{mount, AgentsService, AgentsServiceConfig};
use lf_core::config::Config;
use lf_core::hotphrases::HotPhraseStore;
use lf_server::backend::UnavailableBackend;
use lf_server::ServerState;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const TOKEN: &str = "test-api-token-0123456789abcdef";

struct TestEnv {
    _dir: TempDir,
    config: Arc<Mutex<Config>>,
    secrets: Arc<MemorySecretStore>,
    service: Arc<AgentsService>,
    app: Router,
    hot_phrases_path: std::path::PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join("proj");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let agents_dir = dir.path().join("agents");
        let hot_phrases_path = dir.path().join("hot_phrases.json");
        let dict_path = dir.path().join("dictionary.json");

        let mut cfg = Config::defaults_for(false);
        cfg.set_field("agents_enabled", json!(true));
        cfg.set_field("agent_sandbox", json!(true));
        cfg.set_field("agent_hot_commands", json!(false));
        cfg.set_field("agent_allow_remote", json!(false));
        cfg.set_field("agent_default_provider", json!("mock"));
        cfg.set_field("agent_default_repo", json!("proj"));
        cfg.set_field(
            "agent_repos",
            json!([format!("proj={}", repo_dir.display())]),
        );
        cfg.set_field("server_port", json!(8756));

        let config = Arc::new(Mutex::new(cfg.clone()));
        let reader_cfg = config.clone();
        let secrets = Arc::new(MemorySecretStore::new());
        let service = AgentsService::new(AgentsServiceConfig {
            agents_dir,
            hot_phrases_path: hot_phrases_path.clone(),
            dictionary_path: Some(dict_path),
            config_reader: Arc::new(move || Ok(reader_cfg.lock().unwrap().clone())),
            secrets: secrets.clone(),
            server_port: Arc::new(AtomicU16::new(8756)),
            supervise: true,
            inline_start: false,
            recover: true,
            lazy_init: false,
            require_bound: false,
            mock_poll_seconds: 0.02,
            kill_grace_seconds: 0.2,
            devin_base_url: None,
        });

        let server_cfg = config.clone();
        let state = Arc::new(
            ServerState::new(cfg, TOKEN.to_string(), Arc::new(UnavailableBackend))
                .with_config_reader(Arc::new(move || Ok(server_cfg.lock().unwrap().clone())))
                .with_agents(mount(service.clone())),
        );
        let app = lf_server::router(state);
        Self {
            _dir: dir,
            config,
            secrets,
            service,
            app,
            hot_phrases_path,
        }
    }

    fn set_field(&self, key: &str, value: Value) {
        self.config.lock().unwrap().set_field(key, value);
    }

    #[allow(clippy::too_many_arguments)]
    async fn req(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        peer: SocketAddr,
        host: &str,
        token: Option<&str>,
        extra_headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host);
        if let Some(tok) = token {
            builder = builder.header("x-localflow-token", tok);
        }
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let body = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let mut req = builder.body(body).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let raw = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        (status, headers, json)
    }

    async fn local(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, _, val) = self
            .req(
                method,
                uri,
                body,
                "127.0.0.1:50000".parse().unwrap(),
                "127.0.0.1:8756",
                Some(TOKEN),
                &[],
            )
            .await;
        (status, val)
    }

    async fn wait_terminal(&self, session_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = self
                .local(
                    Method::GET,
                    &format!("/api/agents/sessions/{session_id}"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let state = body["session"]["state"].as_str().unwrap_or_default();
            if matches!(state, "completed" | "failed" | "cancelled" | "timed_out") {
                return body["session"].clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {session_id}: {body}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.service.shutdown();
    }
}

#[tokio::test]
async fn status_providers_and_deep_check() {
    let env = TestEnv::new();
    let (code, status) = env.local(Method::GET, "/api/agents/status", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(status["api_version"], 1);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["sandbox"], true);
    assert_eq!(status["repos"][0]["alias"], "proj");
    assert_eq!(status["repos"][0]["exists"], true);

    let (code, providers) = env.local(Method::GET, "/api/agents/providers", None).await;
    assert_eq!(code, StatusCode::OK);
    let list = providers["providers"].as_array().unwrap();
    let ids: Vec<&str> = list.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["claude", "devin", "http", "mock"]);

    let devin = list.iter().find(|p| p["id"] == "devin").unwrap();
    assert_eq!(devin["readiness"]["ready"], false);
    assert_eq!(devin["readiness"]["code"], "missing_secret");
    assert_eq!(devin["readiness"]["checked"], "shallow");
    assert_eq!(devin["secrets"][0]["name"], "agent_devin_api_key");
    assert_eq!(devin["secrets"][0]["set"], false);
    assert_eq!(devin["secrets"][0]["required"], true);

    let http = list.iter().find(|p| p["id"] == "http").unwrap();
    assert_eq!(http["profile"], "");
    assert_eq!(http["readiness"]["code"], "missing_profile");

    let (code, check) = env
        .local(
            Method::POST,
            "/api/agents/providers/mock/check",
            Some(json!({"profile": ""})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(check["readiness"]["checked"], "deep");
    assert_eq!(check["readiness"]["ready"], true);

    let (code, missing) = env
        .local(
            Method::POST,
            "/api/agents/providers/nope/check",
            Some(json!({})),
        )
        .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "not_found");
}

#[tokio::test]
async fn launch_idempotency_events_and_validation() {
    let env = TestEnv::new();
    let (code, body) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "run the mock script", "provider": "mock", "id": "00000000abcd", "title": "My first run"})),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);
    assert_eq!(body["session"]["state"], "queued");
    let sid = body["session"]["id"].as_str().unwrap().to_string();

    let done = env.wait_terminal(&sid).await;
    assert_eq!(done["state"], "completed");
    assert_eq!(done["title"], "My first run");
    assert_eq!(done["result_text"], "done: My first run");

    let mut seen = Vec::new();
    let mut after = 0u64;
    loop {
        let (code, page) = env
            .local(
                Method::GET,
                &format!("/api/agents/sessions/{sid}/events?after={after}&limit=2"),
                None,
            )
            .await;
        assert_eq!(code, StatusCode::OK);
        let evs = page["events"].as_array().unwrap();
        if !evs.is_empty() {
            assert_eq!(evs[0]["seq"].as_u64().unwrap(), after + 1);
        }
        seen.extend(evs.iter().map(|e| e["seq"].as_u64().unwrap()));
        after = page["next_after"].as_u64().unwrap();
        if page["terminal"] == true && page["has_more"] == false {
            break;
        }
    }
    let last_seq = done["last_seq"].as_u64().unwrap();
    assert_eq!(seen, (1..=last_seq).collect::<Vec<_>>());

    // Idempotent replay returns 200
    let (code, again) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "run the mock script", "provider": "mock", "id": "00000000abcd", "title": "My first run"})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(again["session"]["id"], sid);

    // Same id, different request -> 409 id_conflict
    let (code, conflict) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "different", "provider": "mock", "id": "00000000abcd"})),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "id_conflict");

    // Unknown session -> 404
    let (code, gone) = env
        .local(Method::GET, "/api/agents/sessions/ffffffffffff", None)
        .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    assert_eq!(gone["code"], "not_found");

    // Validation errors + prompt_too_long
    for (payload, expected_status, expected_code) in [
        (
            json!({"prompt": "x", "provider": "mock", "nope": 1}),
            StatusCode::BAD_REQUEST,
            "validation",
        ),
        (
            json!({"prompt": "x".repeat(20001), "provider": "mock"}),
            StatusCode::PAYLOAD_TOO_LARGE,
            "prompt_too_long",
        ),
        (
            json!({"prompt": "x", "provider": "unknown"}),
            StatusCode::BAD_REQUEST,
            "validation",
        ),
        (
            json!({"prompt": "x", "provider": "mock", "repo": "proj", "cwd": "/tmp"}),
            StatusCode::BAD_REQUEST,
            "validation",
        ),
        (json!({"prompt": 5}), StatusCode::BAD_REQUEST, "validation"),
    ] {
        let (code, resp) = env
            .local(Method::POST, "/api/agents/sessions", Some(payload))
            .await;
        assert_eq!(code, expected_status);
        assert_eq!(resp["code"], expected_code);
    }

    // Invalid JSON returns 400 (not 422)
    let mut bad_req = Request::builder()
        .method(Method::POST)
        .uri("/api/agents/sessions")
        .header("host", "127.0.0.1:8756")
        .header("x-localflow-token", TOKEN)
        .header("content-type", "application/json")
        .body(Body::from("{oops"))
        .unwrap();
    bad_req.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:50000".parse::<SocketAddr>().unwrap(),
    ));
    let resp = env.app.clone().oneshot(bad_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let raw = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let parsed: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(parsed["code"], "validation");
}

#[tokio::test]
async fn provider_not_ready_unsupported_and_queue_full_retry_after() {
    let env = TestEnv::new();
    env.set_field("agent_sandbox", json!(false));

    let (code, body) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "hi", "provider": "devin"})),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(body["code"], "provider_not_ready");
    assert_eq!(body["readiness"]["code"], "missing_secret");

    let (code, body) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "hi", "provider": "devin", "resume_of": "aaaaaaaaaaaa"})),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(body["code"], "unsupported");

    env.set_field("agent_sandbox", json!(true));
    env.set_field("agent_max_concurrent", json!(1));
    env.set_field("agent_max_queued", json!(1));
    let _ = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "h1", "provider": "mock", "options": {"script": "hang"}})),
        )
        .await;
    let _ = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "h2", "provider": "mock", "options": {"script": "hang"}})),
        )
        .await;
    let (code, headers, body) = env
        .req(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "h3", "provider": "mock", "options": {"script": "hang"}})),
            "127.0.0.1:50000".parse().unwrap(),
            "127.0.0.1:8756",
            Some(TOKEN),
            &[],
        )
        .await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers.get("retry-after").unwrap(), "5");
    assert_eq!(body["code"], "queue_full");
}

#[tokio::test]
async fn cancel_messages_delete_and_feature_off() {
    let env = TestEnv::new();
    let (_, body) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "ask me", "provider": "mock", "options": {"script": "needs_input"}})),
        )
        .await;
    let sid = body["session"]["id"].as_str().unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, s) = env
            .local(Method::GET, &format!("/api/agents/sessions/{sid}"), None)
            .await;
        if s["session"]["state"] == "waiting_input" {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (code, sent) = env
        .local(
            Method::POST,
            &format!("/api/agents/sessions/{sid}/messages"),
            Some(json!({"text": "go ahead"})),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);
    assert_eq!(sent["event"]["type"], "message");
    assert_eq!(sent["event"]["text"], "go ahead");

    let done = env.wait_terminal(&sid).await;
    assert_eq!(done["result_text"], "received: go ahead");

    let (code, late) = env
        .local(
            Method::POST,
            &format!("/api/agents/sessions/{sid}/messages"),
            Some(json!({"text": "again"})),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(late["code"], "session_conflict");
    assert_eq!(late["state"], "completed");
    assert_eq!(late["expected"], json!(["running", "waiting_input"]));

    let (code, _) = env
        .local(
            Method::POST,
            &format!("/api/agents/sessions/{sid}/cancel"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);

    let (_, hang) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "wait", "provider": "mock", "options": {"script": "hang"}})),
        )
        .await;
    let hid = hang["session"]["id"].as_str().unwrap().to_string();

    let (code, _) = env
        .local(Method::DELETE, &format!("/api/agents/sessions/{hid}"), None)
        .await;
    assert_eq!(code, StatusCode::CONFLICT);

    // Feature off blocks launch, messages, hot-commands/test, but allows GET & cancel
    env.set_field("agents_enabled", json!(false));
    for (uri, payload) in [
        (
            "/api/agents/sessions",
            json!({"prompt": "x", "provider": "mock"}),
        ),
        (
            &format!("/api/agents/sessions/{hid}/messages"),
            json!({"text": "hi"}),
        ),
        ("/api/agents/hot-commands/test", json!({"text": "x"})),
    ] {
        let (code, resp) = env.local(Method::POST, uri, Some(payload)).await;
        assert_eq!(code, StatusCode::CONFLICT, "{uri}");
        assert_eq!(resp["code"], "agents_disabled");
    }

    let (code, cancelled) = env
        .local(
            Method::POST,
            &format!("/api/agents/sessions/{hid}/cancel"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(cancelled["session"]["state"], "cancelled");

    let (code, deleted) = env
        .local(Method::DELETE, &format!("/api/agents/sessions/{hid}"), None)
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(deleted, json!({"deleted": true}));

    let (code, _) = env
        .local(Method::GET, &format!("/api/agents/sessions/{hid}"), None)
        .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_pagination_filters_long_poll_and_waiter_cap() {
    let env = TestEnv::new();
    env.set_field("agent_max_concurrent", json!(8));
    env.set_field("agent_max_queued", json!(64));

    let mut ids = Vec::new();
    for i in 0..7 {
        let script = if i % 2 == 1 { "fail" } else { "ok" };
        let (_, body) = env
            .local(
                Method::POST,
                "/api/agents/sessions",
                Some(json!({"prompt": format!("p{i}"), "title": format!("run number {i}"), "provider": "mock", "options": {"script": script}})),
            )
            .await;
        ids.push(body["session"]["id"].as_str().unwrap().to_string());
    }
    for sid in &ids {
        env.wait_terminal(sid).await;
    }

    let mut walked = Vec::new();
    let mut before: Option<String> = None;
    loop {
        let uri = match &before {
            Some(c) => format!("/api/agents/sessions?limit=3&before={c}"),
            None => "/api/agents/sessions?limit=3".to_string(),
        };
        let (code, page) = env.local(Method::GET, &uri, None).await;
        assert_eq!(code, StatusCode::OK);
        for s in page["sessions"].as_array().unwrap() {
            assert!(s.get("prompt").is_none());
            assert!(s.get("result_text").is_none());
            assert!(s.get("result_preview").is_some());
            walked.push(s["id"].as_str().unwrap().to_string());
        }
        before = page["next_cursor"].as_str().map(String::from);
        if before.is_none() {
            break;
        }
    }
    let mut expected = ids.clone();
    expected.sort();
    walked.sort();
    assert_eq!(walked, expected);

    let (_, failed) = env
        .local(Method::GET, "/api/agents/sessions?state=failed", None)
        .await;
    assert_eq!(failed["sessions"].as_array().unwrap().len(), 3);

    let (_, matched) = env
        .local(Method::GET, "/api/agents/sessions?q=NUMBER%203", None)
        .await;
    assert_eq!(matched["sessions"][0]["title"], "run number 3");

    for bad in [
        "/api/agents/sessions?state=bogus",
        "/api/agents/sessions?limit=0",
        "/api/agents/sessions?limit=999",
        "/api/agents/sessions?before=%%%",
        "/api/agents/sessions?origin=x",
        "/api/agents/sessions?color=red",
    ] {
        let (code, _) = env.local(Method::GET, bad, None).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
    }

    // Long-poll changes feed wakes immediately on new launch
    let (_, start) = env.local(Method::GET, "/api/agents/changes", None).await;
    let since = start["revision"].as_u64().unwrap();
    let mgr = env.service.manager().clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = mgr
            .launch(&json!({"prompt": "wake", "provider": "mock", "options": {"script": "fail"}}));
    });
    let began = Instant::now();
    let (code, changed) = env
        .local(
            Method::GET,
            &format!("/api/agents/changes?since={since}&wait=5"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(changed["waited"], true);
    assert!(!changed["sessions"].as_array().unwrap().is_empty());

    let future = env
        .local(Method::GET, "/api/agents/changes?since=99999999", None)
        .await
        .1;
    assert_eq!(future["reset"], true);

    // Waiter cap at 16 returns false immediately when saturated
    let sem = Arc::new(Semaphore::new(MAX_WAITERS));
    let mut permits = Vec::new();
    for _ in 0..MAX_WAITERS {
        permits.push(sem.clone().try_acquire_owned().unwrap());
    }
    let held = hold(env.service.manager(), &sem, || false, 5.0).await;
    assert!(!held);
    drop(permits);
}

#[tokio::test]
async fn hot_commands_http_profiles_secrets_and_locality_guards() {
    let env = TestEnv::new();
    let phrase_store = HotPhraseStore::new(&env.hot_phrases_path);
    phrase_store.add("review list", "expanded", true).unwrap();

    // Hot commands CRUD + overlap checks
    let (code, created) = env
        .local(
            Method::POST,
            "/api/agents/hot-commands",
            Some(json!({"trigger": "launch claude", "provider": "claude"})),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED);
    let rule_id = created["id"].as_str().unwrap().to_string();

    let (code, dup) = env
        .local(
            Method::POST,
            "/api/agents/hot-commands",
            Some(json!({"trigger": "Launch Claude!", "provider": "devin"})),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(dup["code"], "rule_conflict");

    let (code, phrase_overlap) = env
        .local(
            Method::POST,
            "/api/agents/hot-commands",
            Some(json!({"trigger": "review list now", "provider": "devin"})),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(phrase_overlap["code"], "rule_conflict");

    let (_, off) = env
        .local(
            Method::POST,
            "/api/agents/hot-commands/test",
            Some(json!({"text": "launch claude to fix tests"})),
        )
        .await;
    assert_eq!(off["matched"], false);
    assert_eq!(off["reason"], "feature_off");

    env.set_field("agent_hot_commands", json!(true));
    let (_, hit) = env
        .local(
            Method::POST,
            "/api/agents/hot-commands/test",
            Some(json!({"text": "Launch Claude in proj to fix the tests"})),
        )
        .await;
    assert_eq!(
        hit,
        json!({
            "matched": true,
            "rule_id": rule_id,
            "provider": "claude",
            "profile": "",
            "repo": "proj",
            "prompt": "fix the tests",
            "reason": "",
        })
    );

    let (code, updated) = env
        .local(
            Method::PUT,
            &format!("/api/agents/hot-commands/{rule_id}"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(updated["enabled"], false);

    let (code, deleted) = env
        .local(
            Method::DELETE,
            &format!("/api/agents/hot-commands/{rule_id}"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(deleted, json!({"deleted": true}));

    // HTTP profiles + origin-change token wipe + own-port rejection
    let profile_body = json!({
        "label": "Agent",
        "base_url": "https://agents.example.com",
        "headers": {"Authorization": "Bearer {secret}"},
        "start": {"method": "POST", "path": "/runs", "body": {"in": "{prompt}"}},
        "status": {"method": "GET", "path": "/runs/{external_id}", "state_path": "s", "state_map": {"done": "completed"}}
    });
    let (code, profile) = env
        .local(
            Method::POST,
            "/api/agents/http-profiles",
            Some(profile_body.clone()),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(profile["secret_set"], false);
    assert!(profile.get("secret_origin").is_none());
    let pid = profile["id"].as_str().unwrap().to_string();

    let (code, provider) = env
        .local(
            Method::PUT,
            "/api/agents/providers/http/secret",
            Some(json!({"profile": pid, "value": "tok-123456789"})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(provider["secrets"][0]["set"], true);
    assert!(!provider.to_string().contains("tok-123456789"));

    let (code, same_origin) = env
        .local(
            Method::PUT,
            &format!("/api/agents/http-profiles/{pid}"),
            Some(json!({"label": "Renamed"})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(same_origin["secret_set"], true);

    let (code, moved) = env
        .local(
            Method::PUT,
            &format!("/api/agents/http-profiles/{pid}"),
            Some(json!({"base_url": "https://evil.example.net"})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(moved["secret_set"], false);

    // Own-port SSRF rejected
    let (code, own) = env
        .local(
            Method::POST,
            "/api/agents/http-profiles",
            Some(json!({"label": "Self", "base_url": "http://127.0.0.1:8756", "start": {"method": "POST", "path": "/api/config"}})),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(own["detail"].as_str().unwrap().contains("LocalFlow server"));

    // Invalid port -> 400 (not 500)
    let (code, bad_port) = env
        .local(
            Method::POST,
            "/api/agents/http-profiles",
            Some(json!({"label": "Bad", "base_url": "https://agents.example.com:99999", "start": {"method": "POST", "path": "/r"}})),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(bad_port["detail"]
        .as_str()
        .unwrap()
        .contains("invalid port"));

    // Unavailable keyring -> 503 secrets_unavailable
    env.secrets.set_unavailable(true);
    let (code, err) = env
        .local(
            Method::PUT,
            "/api/agents/providers/devin/secret",
            Some(json!({"value": "apk_user_1234567890"})),
        )
        .await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err["code"], "secrets_unavailable");
    env.secrets.set_unavailable(false);

    // Auth & locality & strict-local enforcement
    let local_peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();
    let remote_peer: SocketAddr = "10.0.0.5:50000".parse().unwrap();

    let (code, _, _) = env
        .req(
            Method::GET,
            "/api/agents/status",
            None,
            local_peer,
            "127.0.0.1:8756",
            None,
            &[],
        )
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    let (code, _, _) = env
        .req(
            Method::GET,
            "/api/agents/status",
            None,
            local_peer,
            "evil.example.com",
            None,
            &[],
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    let (code, _, _) = env
        .req(
            Method::GET,
            "/api/agents/status",
            None,
            remote_peer,
            "127.0.0.1:8756",
            Some(TOKEN),
            &[],
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    let (code, _, body) = env
        .req(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "x", "provider": "mock"})),
            local_peer,
            "127.0.0.1:8756",
            Some(TOKEN),
            &[("x-forwarded-for", "1.2.3.4")],
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "local_only");

    // allow_remote=true enables local* routes (POST /sessions), NOT strict-local (profiles/secrets)
    env.set_field("agent_allow_remote", json!(true));
    let (code, _, _) = env
        .req(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "remote ok", "provider": "mock"})),
            remote_peer,
            "127.0.0.1:8756",
            Some(TOKEN),
            &[],
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);

    for (method, uri, payload) in [
        (
            Method::POST,
            "/api/agents/http-profiles",
            Some(profile_body),
        ),
        (
            Method::PUT,
            &format!("/api/agents/http-profiles/{pid}"),
            Some(json!({"label": "X"})),
        ),
        (
            Method::DELETE,
            &format!("/api/agents/http-profiles/{pid}"),
            None,
        ),
        (
            Method::PUT,
            "/api/agents/providers/devin/secret",
            Some(json!({"value": "secret-val-1234"})),
        ),
    ] {
        let (code, _, body) = env
            .req(
                method,
                uri,
                payload,
                remote_peer,
                "127.0.0.1:8756",
                Some(TOKEN),
                &[],
            )
            .await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(body["code"], "local_only");
    }

    let (code, _) = env
        .local(
            Method::DELETE,
            &format!("/api/agents/http-profiles/{pid}"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK);
}

#[tokio::test]
async fn long_poll_exits_promptly_on_shutdown() {
    let env = TestEnv::new();
    let (code, launched) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({
                "prompt": "hang for shutdown test",
                "provider": "mock",
                "options": {"script": "hang"}
            })),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let sid = launched["session"]["id"].as_str().unwrap().to_string();
    let since = env.service.manager().store.revision();
    let after = env.service.manager().store.require(&sid).unwrap().last_seq;

    let app_changes = env.app.clone();
    let app_events = env.app.clone();
    let events_uri = format!("/api/agents/sessions/{sid}/events?after={after}&wait=25");

    let t0 = Instant::now();
    let changes_task = tokio::spawn(async move {
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/agents/changes?since={since}&wait=25"))
            .header("host", "127.0.0.1:8756")
            .header("x-localflow-token", TOKEN)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 51001))))
            .body(Body::empty())
            .unwrap();
        app_changes.oneshot(req).await.unwrap().status()
    });
    let events_task = tokio::spawn(async move {
        let req = Request::builder()
            .method(Method::GET)
            .uri(events_uri)
            .header("host", "127.0.0.1:8756")
            .header("x-localflow-token", TOKEN)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 51002))))
            .body(Body::empty())
            .unwrap();
        app_events.oneshot(req).await.unwrap().status()
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    env.service.shutdown();

    let (c_status, e_status) = tokio::time::timeout(Duration::from_secs(3), async {
        (changes_task.await.unwrap(), events_task.await.unwrap())
    })
    .await
    .expect("long-poll handlers must exit promptly on shutdown");
    assert_eq!(c_status, StatusCode::OK);
    assert_eq!(e_status, StatusCode::OK);
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "long-poll stalled for {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn empty_state_filter_returns_all_sessions() {
    let env = TestEnv::new();
    let (code, _) = env
        .local(
            Method::POST,
            "/api/agents/sessions",
            Some(json!({"prompt": "state filter test", "provider": "mock"})),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);

    for query in ["state=,,,", "state=%20,%20,%20"] {
        let (code, body) = env
            .local(Method::GET, &format!("/api/agents/sessions?{query}"), None)
            .await;
        assert_eq!(code, StatusCode::OK, "query={query}");
        assert_eq!(
            body["sessions"].as_array().unwrap().len(),
            1,
            "query={query} must return all sessions"
        );
    }
}

#[tokio::test]
async fn http_profile_secret_respects_keyring_source_and_origin_binding() {
    let env = TestEnv::new();
    let (code, created) = env
        .local(
            Method::POST,
            "/api/agents/http-profiles",
            Some(json!({
                "label": "Origin Bound",
                "base_url": "https://origin-a.example.com",
                "headers": {"Authorization": "Bearer {secret}"},
                "start": {"method": "POST", "path": "/runs", "body": {"prompt": "{prompt}"}},
            })),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED);
    let pid = created["id"].as_str().unwrap().to_string();
    let secret_key = lf_agents::http_profiles::secret_name(&pid);
    let env_key = lf_core::secrets::env_name(&secret_key);

    // Save token in keyring -> binds secret_source="keyring" and secret_origin.
    let (code, _) = env
        .local(
            Method::PUT,
            "/api/agents/providers/http/secret",
            Some(json!({"profile": pid, "value": "keyring-token-123456"})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    // Now set an env var AND clear keyring; because secret_source == "keyring",
    // neither profile_out nor provider_entry may report set: true from the env var.
    env.secrets.set_env(&env_key, "env-token-override-99999");
    let (code, _) = env
        .local(
            Method::PUT,
            "/api/agents/providers/http/secret",
            Some(json!({"profile": pid, "value": ""})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    let (code, profiles) = env
        .local(Method::GET, "/api/agents/http-profiles", None)
        .await;
    assert_eq!(code, StatusCode::OK);
    let p_entry = profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == pid)
        .unwrap();
    assert_eq!(
        p_entry["secret_set"], false,
        "profile_out must use keyring lookup when secret_source == keyring"
    );

    let (code, providers) = env.local(Method::GET, "/api/agents/providers", None).await;
    assert_eq!(code, StatusCode::OK);
    let prov = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "http" && p["profile"] == pid)
        .unwrap();
    assert_eq!(
        prov["secrets"][0]["set"], false,
        "provider_entry must respect secret_source == keyring"
    );

    // Move base_url to a different origin while env var is still set and remove
    // secret_source to isolate origin-binding check.
    let (code, updated) = env
        .local(
            Method::PUT,
            &format!("/api/agents/http-profiles/{pid}"),
            Some(json!({"base_url": "https://origin-b.example.com"})),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(updated["secret_set"], false);

    // Remove secret_source from disk so only secret_origin mismatch protects it.
    env.service
        .manager()
        .profiles
        .mutate(|list| {
            for entry in list.iter_mut() {
                if entry.get("id").and_then(Value::as_str) == Some(pid.as_str()) {
                    entry.remove("secret_source");
                }
            }
            Ok::<(), lf_agents::models::AgentError>(())
        })
        .unwrap();

    let prov_after = env.service.manager().provider_entry("http", &pid, false);
    assert_eq!(
        prov_after["secrets"][0]["set"], false,
        "provider_entry must respect secret_bound origin mismatch"
    );
    let (_, profiles_after) = env
        .local(Method::GET, "/api/agents/http-profiles", None)
        .await;
    let p_after = profiles_after["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == pid)
        .unwrap();
    assert_eq!(p_after["secret_set"], false);
}
