//! Tests for all 4 providers (`mock`, `claude`, `devin`, `http`), sticky redaction,
//! persistence/recovery/pruning, and the `lf-runtime` dictation hot-command handoff seam.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lf_agents::handoff::HotCommandInterceptor;
use lf_agents::hotcommands;
use lf_agents::providers::claude::{build_argv, wrapper_env};
use lf_agents::redact::scrub_env;
use lf_agents::secrets::{MemorySecretStore, SecretStore};
use lf_agents::{AgentsService, AgentsServiceConfig};
use lf_core::config::Config;
use lf_core::history::HistoryStore;
use lf_providers::{Health, LlmProvider, ModelInfo, ProviderError as LlmProviderError};
use lf_runtime::controller::{Job, JobKind};
use lf_runtime::engine::SpeechEngine;
use lf_runtime::pipeline::{process_job_with_hook, Models, Vocabulary};
use serde_json::{json, Value};

fn make_service(
    root: &std::path::Path,
    cfg: Config,
    secrets: Arc<MemorySecretStore>,
    devin_base_url: Option<String>,
) -> Arc<AgentsService> {
    let config = Arc::new(Mutex::new(cfg));
    AgentsService::new(AgentsServiceConfig {
        agents_dir: root.join("agents"),
        hot_phrases_path: root.join("hot_phrases.json"),
        dictionary_path: Some(root.join("dictionary.json")),
        config_reader: Arc::new(move || Ok(config.lock().unwrap().clone())),
        secrets,
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: true,
        inline_start: false,
        recover: true,
        lazy_init: false,
        require_bound: false,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url,
    })
}

fn wait_terminal(service: &AgentsService, sid: &str) -> lf_agents::models::AgentSession {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = service.manager().store.require(sid).unwrap();
        if lf_agents::models::is_terminal(&s.state) {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {sid}: {:?}",
            s.state
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

type StubReply = (u16, String, Vec<(String, String)>);

#[derive(Clone)]
struct StubRoute {
    method: String,
    path: String,
    replies: VecDeque<StubReply>,
}

struct CapturedReq {
    method: String,
    path: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
}

fn start_stub_server(
    routes: Vec<StubRoute>,
    expected_requests: usize,
) -> (
    String,
    Arc<Mutex<Vec<CapturedReq>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = captured.clone();
    let handle = std::thread::spawn(move || {
        let mut routes = routes;
        for _ in 0..expected_requests {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(end) = text.find("\r\n\r\n") {
                    let cl = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if raw.len() >= end + 4 + cl {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&raw).to_string();
            let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let mut lines = head.lines();
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            let mut headers = std::collections::HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_lowercase(), v.trim().to_string());
                }
            }
            cap_clone.lock().unwrap().push(CapturedReq {
                method: method.clone(),
                path: path.clone(),
                headers,
                body: body.to_string(),
            });
            let reply = routes
                .iter_mut()
                .find(|r| r.method == method && r.path == path)
                .and_then(|r| {
                    if r.replies.len() > 1 {
                        r.replies.pop_front()
                    } else {
                        r.replies.front().cloned()
                    }
                })
                .unwrap_or((404, "{}".to_string(), vec![]));
            let mut extra = String::new();
            for (k, v) in reply.2 {
                extra.push_str(&format!("{k}: {v}\r\n"));
            }
            let resp = format!(
                "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
                reply.0,
                reply.1.len(),
                extra,
                reply.1
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{port}"), captured, handle)
}

#[test]
fn mock_scripts_redaction_flood_resume_and_flaky_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set_secret("agent_devin_api_key", "apk_planted_secret_999999")
        .unwrap();
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(true));
    cfg.set_field("agent_max_output_kb", json!(16));
    cfg.set_field("agent_max_concurrent", json!(4));
    let service = make_service(dir.path(), cfg, secrets, None);

    // secret_echo redacts both events and result_text
    let (s, _) = service
        .manager()
        .launch(
            &json!({"prompt": "echo", "provider": "mock", "options": {"script": "secret_echo"}}),
        )
        .unwrap();
    let done = wait_terminal(&service, &s.id);
    assert_eq!(done.state, "completed");
    assert!(!done.result_text.contains("apk_planted_secret_999999"));
    assert!(done.result_text.contains("[redacted:agent_devin_api_key]"));
    let evs = service.manager().store.events(&s.id, 0, 100);
    assert!(evs
        .iter()
        .all(|e| !e.text.contains("apk_planted_secret_999999")));

    // flood emits truncated marker and sets result_truncated
    let (flood, _) = service
        .manager()
        .launch(&json!({"prompt": "flood", "provider": "mock", "options": {"script": "flood"}}))
        .unwrap();
    let done_flood = wait_terminal(&service, &flood.id);
    assert_eq!(done_flood.state, "completed");
    assert!(done_flood.result_truncated);
    let flood_evs = service.manager().store.events(&flood.id, 0, 500);
    assert!(flood_evs.iter().any(|e| e.event_type == "truncated"));

    // resume_of chains parent_id and preserves root_id
    let (child, _) = service
        .manager()
        .launch(&json!({"prompt": "follow up", "provider": "mock", "resume_of": s.id}))
        .unwrap();
    let done_child = wait_terminal(&service, &child.id);
    assert_eq!(done_child.parent_id, s.id);
    assert_eq!(done_child.root_id, s.id);
    let (grandchild, _) = service
        .manager()
        .launch(&json!({"prompt": "third", "provider": "mock", "resume_of": child.id}))
        .unwrap();
    let done_gc = wait_terminal(&service, &grandchild.id);
    assert_eq!(done_gc.parent_id, child.id);
    assert_eq!(done_gc.root_id, s.id);

    // flaky_cancel transitions cancelling -> failed (cancel_failed)
    let (fc, _) = service
        .manager()
        .launch(
            &json!({"prompt": "flaky", "provider": "mock", "options": {"script": "flaky_cancel"}}),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while service.manager().store.require(&fc.id).unwrap().state != "running" {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = service.manager().cancel(&fc.id).unwrap();
    assert_eq!(after.state, "failed");
    assert_eq!(after.error.as_ref().unwrap().code, "cancel_failed");

    service.shutdown();
}

#[test]
fn claude_argv_env_and_subprocess_lifecycle() {
    let mut cfg = Config::defaults_for(false);
    assert_eq!(
        build_argv(&cfg, "", ""),
        vec!["claude", "-p", "--output-format", "json"]
    );
    assert_eq!(
        build_argv(&cfg, "fake-session-123", ""),
        vec![
            "claude",
            "-p",
            "--output-format",
            "json",
            "--resume",
            "fake-session-123"
        ]
    );
    cfg.set_field("agent_claude_wrapper", json!("headroom"));
    assert_eq!(
        build_argv(&cfg, "", ""),
        vec![
            "headroom",
            "wrap",
            "claude",
            "--",
            "-p",
            "--output-format",
            "json"
        ]
    );
    assert_eq!(wrapper_env("headroom").len(), 3);
    cfg.set_field("agent_claude_wrapper", json!("none"));
    cfg.set_field("agent_claude_permission_mode", json!("plan"));
    assert_eq!(
        build_argv(&cfg, "", ""),
        vec![
            "claude",
            "-p",
            "--output-format",
            "json",
            "--permission-mode",
            "plan"
        ]
    );
    cfg.set_field("agent_claude_permission_mode", json!("default"));
    cfg.set_field("agent_claude_model", json!("claude-sonnet-4-5"));
    assert_eq!(
        build_argv(&cfg, "", ""),
        vec![
            "claude",
            "-p",
            "--output-format",
            "json",
            "--model",
            "claude-sonnet-4-5"
        ]
    );
    assert_eq!(
        build_argv(&cfg, "", "claude-opus-4-1"),
        vec![
            "claude",
            "-p",
            "--output-format",
            "json",
            "--model",
            "claude-opus-4-1"
        ]
    );
    cfg.set_field("agent_claude_model", json!(""));
    cfg.set_field("agent_claude_stream", json!(true));
    assert_eq!(
        build_argv(&cfg, "", ""),
        vec![
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--verbose"
        ]
    );

    // scrub_env strips LOCALFLOW_*, FIREWORKS_API_KEY, DEVIN_API_KEY
    let mut env_map = std::collections::HashMap::new();
    env_map.insert("PATH".into(), "/usr/bin".into());
    env_map.insert("LOCALFLOW_API_TOKEN".into(), "secret".into());
    env_map.insert("FIREWORKS_API_KEY".into(), "fw".into());
    env_map.insert("DEVIN_API_KEY".into(), "dv".into());
    let scrubbed = scrub_env(&env_map);
    assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
    assert!(!scrubbed.contains_key("LOCALFLOW_API_TOKEN"));
    assert!(!scrubbed.contains_key("FIREWORKS_API_KEY"));
    assert!(!scrubbed.contains_key("DEVIN_API_KEY"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let bin = dir.path().join("fake-claude");
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "fake-claude 1.2.3"
  exit 0
fi
PROMPT=$(cat)
case "$PROMPT" in
  *MODE_ERROR*)
    echo '{"type":"result","session_id":"ext-err","is_error":true,"result":"boom","total_cost_usd":0.01,"duration_ms":10,"num_turns":1}'
    exit 0
    ;;
  *MODE_GARBAGE*)
    echo 'not json at all'
    exit 0
    ;;
  *)
    echo '{"type":"result","session_id":"ext-ok-1","is_error":false,"result":"hello from claude","total_cost_usd":0.0123,"duration_ms":456,"num_turns":3}'
    exit 0
    ;;
esac
"#;
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let secrets = Arc::new(MemorySecretStore::new());
        let mut cfg = Config::defaults_for(false);
        cfg.set_field("agents_enabled", json!(true));
        cfg.set_field("agent_sandbox", json!(false));
        cfg.set_field("agent_claude_bin", json!(bin.to_string_lossy().to_string()));
        cfg.set_field("agent_repos", json!([format!("repo={}", repo.display())]));
        cfg.set_field("agent_default_repo", json!("repo"));

        let service = make_service(dir.path(), cfg, secrets, None);
        let deep = service.manager().readiness("claude", "", true);
        assert!(deep.ready);
        assert_eq!(deep.detail, "fake-claude 1.2.3");

        let (ok, _) = service
            .manager()
            .launch(&json!({"prompt": "do work", "provider": "claude"}))
            .unwrap();
        let done = wait_terminal(&service, &ok.id);
        assert_eq!(done.state, "completed");
        assert_eq!(done.external_id, "ext-ok-1");
        assert_eq!(done.result_text, "hello from claude");
        let usage = done.usage.as_ref().unwrap();
        assert_eq!(usage.cost_usd, Some(0.0123));
        assert_eq!(usage.duration_ms, Some(456));
        assert_eq!(usage.turns, Some(3));

        let (err_s, _) = service
            .manager()
            .launch(&json!({"prompt": "MODE_ERROR", "provider": "claude"}))
            .unwrap();
        let done_err = wait_terminal(&service, &err_s.id);
        assert_eq!(done_err.state, "failed");
        assert_eq!(done_err.error.as_ref().unwrap().code, "exit_nonzero");

        let (garb, _) = service
            .manager()
            .launch(&json!({"prompt": "MODE_GARBAGE", "provider": "claude"}))
            .unwrap();
        let done_g = wait_terminal(&service, &garb.id);
        assert_eq!(done_g.state, "failed");
        assert_eq!(done_g.error.as_ref().unwrap().code, "bad_output");

        service.shutdown();
    }
}

#[test]
fn devin_provider_full_lifecycle_and_retry_limit() {
    let (base_url, captured, handle) = start_stub_server(
        vec![
            StubRoute {
                method: "GET".into(),
                path: "/v1/sessions?limit=1".into(),
                replies: VecDeque::from([(200, json!({"sessions": []}).to_string(), vec![])]),
            },
            StubRoute {
                method: "POST".into(),
                path: "/v1/sessions".into(),
                replies: VecDeque::from([(
                    200,
                    json!({"session_id": "dev-1", "url": "https://app.devin.ai/sessions/dev-1"})
                        .to_string(),
                    vec![],
                )]),
            },
            StubRoute {
                method: "GET".into(),
                path: "/v1/sessions/dev-1".into(),
                replies: VecDeque::from([
                    (
                        200,
                        json!({"status_enum": "blocked", "messages": [{"type": "devin_message", "message": "Need approval"}]})
                            .to_string(),
                        vec![],
                    ),
                    (
                        200,
                        json!({"status_enum": "finished", "messages": [{"type": "devin_message", "message": "Need approval"}, {"type": "user_message", "message": "Approved"}, {"type": "devin_message", "message": "All done!"}]})
                            .to_string(),
                        vec![],
                    ),
                ]),
            },
            StubRoute {
                method: "POST".into(),
                path: "/v1/sessions/dev-1/message".into(),
                replies: VecDeque::from([(200, "{}".to_string(), vec![])]),
            },
        ],
        5,
    );

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("proj");
    std::fs::create_dir_all(&repo).unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set_secret("agent_devin_api_key", "apk_test_token_12345678")
        .unwrap();
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(false));
    cfg.set_field("agent_poll_seconds", json!(2));
    cfg.set_field("agent_repos", json!([format!("proj={}", repo.display())]));

    let service = AgentsService::new(AgentsServiceConfig {
        agents_dir: dir.path().join("agents"),
        hot_phrases_path: dir.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(cfg.clone())),
        secrets,
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: true,
        recover: true,
        lazy_init: false,
        require_bound: false,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: Some(base_url),
    });

    assert!(service.manager().readiness("devin", "", true).ready);
    let (s, _) = service
        .manager()
        .launch(&json!({"prompt": "Fix bug", "provider": "devin", "repo": "proj"}))
        .unwrap();
    assert_eq!(
        service.manager().store.require(&s.id).unwrap().external_id,
        "dev-1"
    );
    service.manager().poll_all_now();
    assert_eq!(
        service.manager().store.require(&s.id).unwrap().state,
        "waiting_input"
    );
    service
        .manager()
        .send_message(&s.id, Some("Approved"))
        .unwrap();
    service.manager().poll_all_now();
    let done = service.manager().store.require(&s.id).unwrap();
    assert_eq!(done.state, "completed");
    assert_eq!(done.result_text, "All done!");

    handle.join().unwrap();
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 5);
    assert_eq!(
        (reqs[0].method.as_str(), reqs[0].path.as_str()),
        ("GET", "/v1/sessions?limit=1")
    );
    assert_eq!(
        (reqs[1].method.as_str(), reqs[1].path.as_str()),
        ("POST", "/v1/sessions")
    );
    assert_eq!(
        (reqs[2].method.as_str(), reqs[2].path.as_str()),
        ("GET", "/v1/sessions/dev-1")
    );
    assert_eq!(
        (reqs[3].method.as_str(), reqs[3].path.as_str()),
        ("POST", "/v1/sessions/dev-1/message")
    );
    assert_eq!(
        (reqs[4].method.as_str(), reqs[4].path.as_str()),
        ("GET", "/v1/sessions/dev-1")
    );
    assert_eq!(
        reqs[1].headers.get("via").map(String::as_str),
        Some("1.1 localflow-agent")
    );
    let start_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(start_body["idempotent"], true);
    assert!(start_body["prompt"]
        .as_str()
        .unwrap()
        .starts_with("Repository: proj\n\nFix bug"));

    service.shutdown();
}

#[test]
fn http_provider_webhook_and_polled_5xx_failure_threshold() {
    let (base_url, captured, handle) = start_stub_server(
        vec![
            StubRoute {
                method: "POST".into(),
                path: "/hook".into(),
                replies: VecDeque::from([(200, json!({"accepted": true}).to_string(), vec![])]),
            },
            StubRoute {
                method: "POST".into(),
                path: "/v1/runs".into(),
                replies: VecDeque::from([(200, json!({"id": "run-9"}).to_string(), vec![])]),
            },
            StubRoute {
                method: "GET".into(),
                path: "/v1/runs/run-9".into(),
                replies: VecDeque::from([(503, json!({"detail": "down"}).to_string(), vec![])]),
            },
        ],
        7, // 1 webhook + 1 start + 5 failing polls
    );

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(false));
    cfg.set_field("agent_poll_seconds", json!(2));

    let service = AgentsService::new(AgentsServiceConfig {
        agents_dir: dir.path().join("agents"),
        hot_phrases_path: dir.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(cfg.clone())),
        secrets: secrets.clone(),
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: true,
        recover: true,
        lazy_init: false,
        require_bound: false,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: None,
    });

    // Webhook profile (no status endpoint)
    service
        .manager()
        .profiles
        .mutate(|list| {
            list.push(
                json!({
                    "id": "aaaaaaaa",
                    "label": "Webhook",
                    "base_url": base_url,
                    "enabled": true,
                    "headers": {},
                    "start": {"method": "POST", "path": "/hook", "body": {"text": "{prompt}"}},
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            list.push(
                json!({
                    "id": "bbbbbbbb",
                    "label": "Polled",
                    "base_url": base_url,
                    "enabled": true,
                    "headers": {"Authorization": "Bearer {secret}"},
                    "start": {"method": "POST", "path": "/v1/runs", "body": {"input": "{prompt}"}, "id_path": "id"},
                    "status": {"method": "GET", "path": "/v1/runs/{external_id}", "state_path": "status", "state_map": {"done": "completed"}, "poll_seconds": 10},
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            Ok::<(), lf_agents::models::AgentError>(())
        })
        .unwrap();
    secrets
        .set_secret("agent_http_bbbbbbbb_token", "http-tok-12345678")
        .unwrap();

    // Webhook completes immediately on start
    let (wh, _) = service
        .manager()
        .launch(&json!({"prompt": "quote\"inject", "provider": "http", "profile": "aaaaaaaa"}))
        .unwrap();
    let done_wh = service.manager().store.require(&wh.id).unwrap();
    assert_eq!(done_wh.state, "completed");
    assert_eq!(done_wh.result_text, r#"{"accepted":true}"#);

    // 5 consecutive 503 polls fail with upstream_error (5 attempts)
    let (polled, _) = service
        .manager()
        .launch(&json!({"prompt": "watch", "provider": "http", "profile": "bbbbbbbb"}))
        .unwrap();
    for attempt in 1..=5 {
        service.manager().poll_all_now();
        let cur = service.manager().store.require(&polled.id).unwrap();
        if attempt < 5 {
            assert_eq!(cur.state, "running");
        } else {
            assert_eq!(cur.state, "failed");
            let err = cur.error.as_ref().unwrap();
            assert_eq!(err.code, "upstream_error");
            assert!(err.message.contains("5 attempts"));
        }
    }

    handle.join().unwrap();
    let reqs = captured.lock().unwrap();
    let wh_body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(wh_body["text"], "quote\"inject");
    assert_eq!(
        reqs[1].headers.get("authorization").map(String::as_str),
        Some("Bearer http-tok-12345678")
    );
    service.shutdown();
}

struct StubSpeech(String);
impl SpeechEngine for StubSpeech {
    fn load(&self) -> Result<(), String> {
        Ok(())
    }
    fn unload(&self) {}
    fn transcribe(&self, _: &[f32], _: Option<&str>) -> Result<String, String> {
        Ok(self.0.clone())
    }
}

struct CountingLlm(Arc<AtomicUsize>);
impl LlmProvider for CountingLlm {
    fn id(&self) -> &'static str {
        "stub"
    }
    fn offline(&self) -> bool {
        true
    }
    fn complete(&self, _: &str, text: &str, _: Option<i64>) -> Result<String, LlmProviderError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(format!("CLEAN:{text}"))
    }
    fn list_models(&self) -> Result<Vec<ModelInfo>, LlmProviderError> {
        Ok(vec![])
    }
    fn healthcheck(&self) -> Health {
        Health {
            ok: true,
            detail: String::new(),
        }
    }
}

#[test]
fn dictation_hot_command_seam_launches_records_command_history_and_enforces_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("simrepo");
    std::fs::create_dir_all(&repo).unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_hot_commands", json!(true));
    cfg.set_field("agent_sandbox", json!(true));
    cfg.set_field(
        "agent_repos",
        json!([format!("simrepo={}", repo.display())]),
    );
    cfg.set_field("agent_default_repo", json!("simrepo"));
    cfg.set_field("cleanup_enabled", json!(true));
    cfg.set_field("cleanup_level", json!("light"));
    cfg.set_field("spoken_punctuation", json!(true));
    cfg.set_field("sounds_enabled", json!(true));

    let service = make_service(dir.path(), cfg.clone(), secrets, None);
    let known = |id: &str| service.manager().known_provider(id);
    hotcommands::add_rule(
        &service.manager().hot_commands,
        json!({"trigger": "launch claude", "provider": "claude"})
            .as_object()
            .unwrap(),
        &cfg,
        &known,
        &[],
    )
    .unwrap();

    let cues = Arc::new(Mutex::new(Vec::<String>::new()));
    let cues_rec = cues.clone();
    let hook = HotCommandInterceptor::in_process(
        service.manager().clone(),
        Arc::new(move |cue| cues_rec.lock().unwrap().push(cue.to_string())),
    );

    let history = HistoryStore::open(
        Some(dir.path().join("history.db")),
        Some(dir.path().join("clips")),
        true,
    )
    .unwrap();
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm = CountingLlm(llm_calls.clone());
    let vocab = Vocabulary {
        replacements: vec![("local flow".into(), "LocalFlow".into())],
        ..Default::default()
    };

    let job = Job {
        kind: JobKind::Dictate,
        audio: Some(vec![0.25; 16000]),
        app_info: None,
        selection: String::new(),
        preset: None,
        clipboard_before: None,
    };

    // 1. Matching hot command: suppresses paste, skips LLM, deletes clip, records kind="command"
    let speech =
        StubSpeech("Launch Claude in simrepo to make local flow start faster period".into());
    let models = Models {
        speech: &speech,
        llm: Some(&llm),
    };
    let (text, err) =
        process_job_with_hook(&job, &cfg, &models, &vocab, Some(&history), Some(&hook));
    assert!(!err);
    assert_eq!(text, None, "hot command must suppress paste");
    assert_eq!(llm_calls.load(Ordering::SeqCst), 0, "LLM cleanup skipped");
    assert!(hook.join(Duration::from_secs(5)));

    let sessions = service.manager().store.list();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].origin, "hot_command");
    assert_eq!(sessions[0].provider, "claude");
    assert_eq!(sessions[0].repo, "simrepo");
    assert_eq!(sessions[0].prompt, "make LocalFlow start faster.");
    assert_eq!(*cues.lock().unwrap(), vec!["lock".to_string()]);

    let entries = history.recent(10, None, 0).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, "command");
    assert_eq!(entries[0].final_text, "");
    assert!(entries[0].audio_path.is_none());
    assert_eq!(
        std::fs::read_dir(dir.path().join("clips")).unwrap().count(),
        0
    );

    // 2. Immediate repeat within 3s cooldown falls through to normal dictation
    let (text2, err2) =
        process_job_with_hook(&job, &cfg, &models, &vocab, Some(&history), Some(&hook));
    assert!(!err2);
    assert!(
        text2.is_some(),
        "cooldown repeat falls through to normal dictation"
    );
    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    assert_eq!(service.manager().store.list().len(), 1);

    service.shutdown();
}

#[test]
fn recovery_reattaches_cloud_marks_local_interrupted_and_prunes_terminal_only() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(true));
    cfg.set_field("agent_max_sessions", json!(10));

    // Seed a queued session and a running mock session on disk, then recover on fresh manager.
    let store = lf_agents::store::AgentSessionStore::new(dir.path().join("agents"));
    let mut queued = lf_agents::models::AgentSession {
        id: "111111111111".into(),
        provider: "mock".into(),
        profile: String::new(),
        state: "queued".into(),
        origin: "api".into(),
        rule_id: String::new(),
        title: "queued".into(),
        prompt: "queued".into(),
        repo: String::new(),
        cwd: String::new(),
        parent_id: String::new(),
        root_id: "111111111111".into(),
        external_id: String::new(),
        external_url: String::new(),
        sandbox: true,
        created_at: String::new(),
        started_at: None,
        updated_at: String::new(),
        finished_at: None,
        timeout_seconds: 600,
        last_seq: 0,
        revision: 0,
        result_text: String::new(),
        result_truncated: false,
        error: None,
        usage: None,
        cancel_requested: false,
        internal: serde_json::Map::new(),
        extra: serde_json::Map::new(),
    };
    queued
        .internal
        .insert("effective_provider".into(), json!("mock"));
    store.create(queued).unwrap();

    let mut running = store.require("111111111111").unwrap();
    running.id = "222222222222".into();
    running.root_id = "222222222222".into();
    running.title = "reattach me".into();
    running.external_id = "mock-222222222222".into();
    store.create(running).unwrap();
    store
        .transition(
            "222222222222",
            "starting",
            Some(&["queued"]),
            Default::default(),
            Default::default(),
        )
        .unwrap();
    store
        .transition(
            "222222222222",
            "running",
            Some(&["starting"]),
            Default::default(),
            Default::default(),
        )
        .unwrap();

    let service = make_service(dir.path(), cfg, secrets, None);
    let q_after = service.manager().store.require("111111111111").unwrap();
    assert_eq!(q_after.state, "failed");
    assert_eq!(q_after.error.as_ref().unwrap().code, "interrupted");

    // Reattached cloud/mock session runs to completion.
    let done = wait_terminal(&service, "222222222222");
    assert_eq!(done.state, "completed");

    // Verify 0700 dir and 0600 files on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(dir.path().join("agents"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(dir.path().join("agents").join("sessions.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
    }

    service.shutdown();
}

#[test]
fn python_compatible_launch_request_digest_with_unicode_and_nested_options() {
    let body = json!({
        "prompt": "Fix résumé bug — 日本語 🚀",
        "provider": "claude",
        "id": "abcdef012345",
        "profile": "",
        "repo": "proj",
        "cwd": "/tmp/café",
        "resume_of": "",
        "title": "Café title",
        "timeout_seconds": 600,
        "origin": "api",
        "rule_id": "",
        "options": {
            "z_nested": {"b": 2, "a": "héllo 🚀"},
            "a_model": "claude-sonnet"
        }
    });
    let req = lf_agents::models::LaunchRequest::from_value(&body).unwrap();
    // Reference SHA-256 computed with Python:
    // hashlib.sha256(json.dumps(request.digest_fields(), sort_keys=True, ensure_ascii=False).encode("utf-8")).hexdigest()
    assert_eq!(
        req.digest(),
        "b19b22701f4d87409be8b294e42a654b428a50fa80308135580871e754139183"
    );
}

#[test]
fn untrusted_retry_after_and_negative_max_output_kb_never_panic() {
    use lf_agents::providers::{max_output_bytes, status_error, MAX_RETRY_AFTER_SECONDS};

    for bad in ["inf", "-inf", "NaN", "-5", "abc"] {
        let err = status_error(429, Some(bad));
        assert_eq!(err.code, "rate_limited");
        assert!(
            err.retry_after.is_none(),
            "Retry-After={bad} must be ignored"
        );
    }
    let huge = status_error(429, Some("1e20"));
    assert_eq!(huge.retry_after, Some(MAX_RETRY_AFTER_SECONDS));

    // Negative / zero / extreme agent_max_output_kb must clamp cleanly without overflow.
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agent_max_output_kb", json!(-100));
    assert_eq!(max_output_bytes(&cfg), 1024);
    cfg.set_field("agent_max_output_kb", json!(0));
    assert_eq!(max_output_bytes(&cfg), 1024);
    cfg.set_field("agent_max_output_kb", json!(i64::MAX));
    assert_eq!(max_output_bytes(&cfg), usize::MAX);

    // End-to-end poll against an HTTP server returning Retry-After: inf / NaN / 1e20.
    let (base_url, _cap, server_handle) = start_stub_server(
        vec![
            StubRoute {
                method: "POST".into(),
                path: "/runs".into(),
                replies: VecDeque::from(vec![(200, json!({"id": "r1"}).to_string(), vec![])]),
            },
            StubRoute {
                method: "GET".into(),
                path: "/runs/r1".into(),
                replies: VecDeque::from(vec![
                    (429, "{}".into(), vec![("Retry-After".into(), "inf".into())]),
                    (429, "{}".into(), vec![("Retry-After".into(), "NaN".into())]),
                    (
                        429,
                        "{}".into(),
                        vec![("Retry-After".into(), "1e20".into())],
                    ),
                    (
                        200,
                        json!({"status": "done", "result": "ok"}).to_string(),
                        vec![],
                    ),
                ]),
            },
        ],
        5,
    );

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(false));
    cfg.set_field("agent_poll_seconds", json!(2));
    cfg.set_field("agent_max_output_kb", json!(-5));

    let service = AgentsService::new(AgentsServiceConfig {
        agents_dir: dir.path().join("agents"),
        hot_phrases_path: dir.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(cfg.clone())),
        secrets,
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: true,
        recover: true,
        lazy_init: false,
        require_bound: false,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: None,
    });
    service
        .manager()
        .profiles
        .mutate(|list| {
            list.push(
                json!({
                    "id": "bbbbbbbb",
                    "label": "RateLimit",
                    "base_url": base_url,
                    "enabled": true,
                    "headers": {},
                    "start": {"method": "POST", "path": "/runs", "body": {"prompt": "{prompt}"}, "id_path": "id"},
                    "status": {
                        "method": "GET",
                        "path": "/runs/{external_id}",
                        "state_path": "status",
                        "state_map": {"done": "completed"},
                        "result_path": "result",
                        "poll_seconds": 2
                    }
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            Ok::<(), lf_agents::models::AgentError>(())
        })
        .unwrap();

    let (s, _) = service
        .manager()
        .launch(&json!({"prompt": "retry after safety", "provider": "http", "profile": "bbbbbbbb"}))
        .unwrap();
    for _ in 0..4 {
        service.manager().poll_all_now();
    }
    let done = service.manager().store.require(&s.id).unwrap();
    assert_eq!(done.state, "completed");
    server_handle.join().unwrap();
}

#[test]
fn lazy_startup_and_owner_lock_prevent_unborn_recovery_mutations() {
    struct CountingSecrets(Arc<AtomicUsize>);
    impl lf_agents::secrets::SecretStore for CountingSecrets {
        fn get_secret(&self, _name: &str) -> String {
            self.0.fetch_add(1, Ordering::SeqCst);
            String::new()
        }
        fn get_keyring_secret(&self, _name: &str) -> String {
            self.0.fetch_add(1, Ordering::SeqCst);
            String::new()
        }
        fn set_secret(
            &self,
            _name: &str,
            _value: &str,
        ) -> Result<(), lf_agents::models::AgentError> {
            Ok(())
        }
        fn delete_secret(&self, _name: &str) -> Result<(), lf_agents::models::AgentError> {
            Ok(())
        }
    }

    // 1. Boot with agents.enabled == false and lazy_init + require_bound creates NO files and
    //    performs ZERO keyring lookups, even after mark_bound() and shutdown().
    let dir = tempfile::tempdir().unwrap();
    let agents_dir = dir.path().join("agents");
    let secret_calls = Arc::new(AtomicUsize::new(0));
    let mut disabled_cfg = Config::defaults_for(false);
    disabled_cfg.set_field("agents_enabled", json!(false));

    let lazy_service = AgentsService::new(AgentsServiceConfig {
        agents_dir: agents_dir.clone(),
        hot_phrases_path: dir.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(disabled_cfg.clone())),
        secrets: Arc::new(CountingSecrets(secret_calls.clone())),
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: true,
        inline_start: false,
        recover: true,
        lazy_init: true,
        require_bound: true,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: None,
    });
    assert!(
        !agents_dir.exists(),
        "boot must not create agents dir or lock"
    );
    assert_eq!(secret_calls.load(Ordering::SeqCst), 0);
    lazy_service.mark_bound(8756);
    assert!(
        !agents_dir.exists(),
        "mark_bound with agents.enabled=false must stay lazy"
    );
    assert_eq!(secret_calls.load(Ordering::SeqCst), 0);
    lazy_service.shutdown();
    assert!(
        !agents_dir.exists(),
        "shutdown of uninitialized service must not touch disk"
    );

    // 2. A live primary server owns an active Claude session; a secondary server that fails to
    //    bind (never calls mark_bound) OR contends on owner.lock must NEVER mark it interrupted.
    let dir2 = tempfile::tempdir().unwrap();
    let agents_dir2 = dir2.path().join("agents");
    let mut enabled_cfg = Config::defaults_for(false);
    enabled_cfg.set_field("agents_enabled", json!(true));
    enabled_cfg.set_field("agent_sandbox", json!(false));

    let primary = AgentsService::new(AgentsServiceConfig {
        agents_dir: agents_dir2.clone(),
        hot_phrases_path: dir2.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new({
            let c = enabled_cfg.clone();
            move || Ok(c.clone())
        }),
        secrets: Arc::new(MemorySecretStore::new()),
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: false,
        recover: true,
        lazy_init: true,
        require_bound: true,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: None,
    });
    primary.mark_bound(8756);

    let active_claude = lf_agents::models::AgentSession {
        id: "aaaaaaaa1111".into(),
        provider: "claude".into(),
        profile: String::new(),
        state: "queued".into(),
        origin: "api".into(),
        rule_id: String::new(),
        title: "live claude".into(),
        prompt: "still running".into(),
        repo: String::new(),
        cwd: String::new(),
        parent_id: String::new(),
        root_id: "aaaaaaaa1111".into(),
        external_id: String::new(),
        external_url: String::new(),
        sandbox: false,
        created_at: String::new(),
        started_at: None,
        updated_at: String::new(),
        finished_at: None,
        timeout_seconds: 600,
        last_seq: 0,
        revision: 0,
        result_text: String::new(),
        result_truncated: false,
        error: None,
        usage: None,
        cancel_requested: false,
        internal: serde_json::Map::new(),
        extra: serde_json::Map::new(),
    };
    primary.manager().store.create(active_claude).unwrap();
    primary
        .manager()
        .store
        .transition(
            "aaaaaaaa1111",
            "starting",
            Some(&["queued"]),
            Default::default(),
            Default::default(),
        )
        .unwrap();
    primary
        .manager()
        .store
        .transition(
            "aaaaaaaa1111",
            "running",
            Some(&["starting"]),
            Default::default(),
            Default::default(),
        )
        .unwrap();

    // Secondary server constructed before bind fails (never calls mark_bound).
    let secondary_unbound = AgentsService::new(AgentsServiceConfig {
        agents_dir: agents_dir2.clone(),
        hot_phrases_path: dir2.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new({
            let c = enabled_cfg.clone();
            move || Ok(c.clone())
        }),
        secrets: Arc::new(MemorySecretStore::new()),
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: false,
        recover: true,
        lazy_init: true,
        require_bound: true,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: None,
    });
    secondary_unbound.shutdown();

    // Secondary server contending on another port sees owner.lock held and skips recovery.
    let secondary_contending = AgentsService::new(AgentsServiceConfig {
        agents_dir: agents_dir2.clone(),
        hot_phrases_path: dir2.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(enabled_cfg.clone())),
        secrets: Arc::new(MemorySecretStore::new()),
        server_port: Arc::new(AtomicU16::new(8757)),
        supervise: false,
        inline_start: false,
        recover: true,
        lazy_init: true,
        require_bound: true,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: None,
    });
    secondary_contending.mark_bound(8757);
    secondary_contending.shutdown();

    let check_store = lf_agents::store::AgentSessionStore::new(agents_dir2);
    let session = check_store.require("aaaaaaaa1111").unwrap();
    assert_eq!(
        session.state, "running",
        "failed/contending secondary server must not interrupt live server sessions"
    );
    primary.shutdown();
}

#[test]
fn raw_status_is_redacted_in_events_and_sessions_json() {
    let secret = "apk_devin_super_secret_token_9876";
    let (base_url, _cap, server_handle) = start_stub_server(
        vec![
            StubRoute {
                method: "POST".into(),
                path: "/v1/sessions".into(),
                replies: VecDeque::from(vec![(
                    200,
                    json!({"session_id": "dev-redact", "url": "https://app.devin.ai/s/1"})
                        .to_string(),
                    vec![],
                )]),
            },
            StubRoute {
                method: "GET".into(),
                path: "/v1/sessions/dev-redact".into(),
                replies: VecDeque::from(vec![(
                    200,
                    json!({
                        "status_enum": format!("unknown_{secret}"),
                        "messages": []
                    })
                    .to_string(),
                    vec![],
                )]),
            },
            StubRoute {
                method: "POST".into(),
                path: "/http-runs".into(),
                replies: VecDeque::from(vec![(200, json!({"id": "hr1"}).to_string(), vec![])]),
            },
            StubRoute {
                method: "GET".into(),
                path: "/http-runs/hr1".into(),
                replies: VecDeque::from(vec![(
                    200,
                    json!({"status": format!("wait_{secret}")}).to_string(),
                    vec![],
                )]),
            },
        ],
        5,
    );

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    secrets.set_secret("agent_devin_api_key", secret).unwrap();
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(false));

    let service = AgentsService::new(AgentsServiceConfig {
        agents_dir: dir.path().join("agents"),
        hot_phrases_path: dir.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(cfg.clone())),
        secrets,
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: true,
        recover: true,
        lazy_init: false,
        require_bound: false,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: Some(base_url.clone()),
    });

    // 1. Devin unknown raw_status -> sessions.json (via sink.note)
    let (_s_devin, _) = service
        .manager()
        .launch(&json!({"prompt": "check raw_status note redaction", "provider": "devin"}))
        .unwrap();
    service.manager().poll_all_now();

    let sessions_raw =
        std::fs::read_to_string(dir.path().join("agents").join("sessions.json")).unwrap();
    assert!(
        !sessions_raw.contains(secret),
        "raw_status in sessions.json must be redacted: {sessions_raw}"
    );
    assert!(
        sessions_raw.contains("[redacted:agent_devin_api_key]"),
        "expected redaction marker in sessions.json: {sessions_raw}"
    );

    // 2. HTTP mapped raw_status -> events/<id>.jsonl (via sink.state)
    let mapped_key = format!("wait_{secret}");
    service
        .manager()
        .profiles
        .mutate(|list| {
            list.push(
                json!({
                    "id": "cccccccc",
                    "label": "RawStatus",
                    "base_url": base_url,
                    "enabled": true,
                    "headers": {},
                    "start": {"method": "POST", "path": "/http-runs", "body": {"prompt": "{prompt}"}, "id_path": "id"},
                    "status": {
                        "method": "GET",
                        "path": "/http-runs/{external_id}",
                        "state_path": "status",
                        "state_map": { mapped_key: "waiting_input" },
                        "poll_seconds": 2
                    }
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            Ok::<(), lf_agents::models::AgentError>(())
        })
        .unwrap();
    let (s_http, _) = service
        .manager()
        .launch(&json!({"prompt": "check raw_status event redaction", "provider": "http", "profile": "cccccccc"}))
        .unwrap();
    service.manager().poll_all_now();

    let events_raw = std::fs::read_to_string(
        dir.path()
            .join("agents")
            .join("events")
            .join(format!("{}.jsonl", s_http.id)),
    )
    .unwrap();
    assert!(
        !events_raw.contains(secret),
        "raw_status in events/<id>.jsonl must be redacted: {events_raw}"
    );
    assert!(
        events_raw.contains("[redacted:agent_devin_api_key]"),
        "expected redaction marker in events/<id>.jsonl: {events_raw}"
    );
    server_handle.join().unwrap();
}

#[test]
fn persist_error_propagates_and_delete_preserves_event_log_and_unknown_keys() {
    let dir = tempfile::tempdir().unwrap();
    let agents_dir = dir.path().join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();

    // Seed sessions.json with unknown top-level and per-session keys.
    let seeded = json!({
        "version": 1,
        "revision": 3,
        "future_top_key": {"keep": true},
        "sessions": [{
            "id": "abcdef123456",
            "provider": "mock",
            "state": "completed",
            "title": "preserve me",
            "prompt": "hello",
            "root_id": "abcdef123456",
            "future_session_key": "must_survive"
        }]
    });
    std::fs::write(
        agents_dir.join("sessions.json"),
        serde_json::to_string_pretty(&seeded).unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(agents_dir.join("events")).unwrap();
    let event_file = agents_dir.join("events").join("abcdef123456.jsonl");
    std::fs::write(
        &event_file,
        "{\"seq\":1,\"ts\":\"2026-01-01T00:00:00Z\",\"type\":\"state\",\"stream\":\"system\",\"text\":\"\",\"state\":\"completed\",\"data\":{}}\n",
    )
    .unwrap();

    let store = lf_agents::store::AgentSessionStore::new(agents_dir.clone());
    store
        .update(
            "abcdef123456",
            lf_agents::store::SessionPatch {
                result_text: Some("updated".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("sessions.json")).unwrap())
            .unwrap();
    assert_eq!(saved["future_top_key"], json!({"keep": true}));
    assert_eq!(saved["sessions"][0]["future_session_key"], "must_survive");

    // Force persist failure on delete by replacing sessions.json with a directory.
    std::fs::remove_file(agents_dir.join("sessions.json")).unwrap();
    std::fs::create_dir(agents_dir.join("sessions.json")).unwrap();

    let err = store.delete("abcdef123456", true);
    assert!(err.is_err(), "persist_locked I/O error must propagate");
    assert!(
        event_file.exists(),
        "event log must NOT be unlinked when sessions.json persistence fails"
    );
    assert!(
        store.get("abcdef123456").is_some(),
        "in-memory session must be rolled back when delete persistence fails"
    );
}

#[test]
fn devin_percent_encodes_external_id_and_evicts_finished_state() {
    let (base_url, captured, server_handle) = start_stub_server(
        vec![
            StubRoute {
                method: "POST".into(),
                path: "/v1/sessions".into(),
                replies: VecDeque::from(vec![(
                    200,
                    json!({"session_id": "dev/1?x=2#frag", "url": "https://app.devin.ai/s/1"})
                        .to_string(),
                    vec![],
                )]),
            },
            StubRoute {
                method: "GET".into(),
                path: "/v1/sessions/dev%2F1%3Fx%3D2%23frag".into(),
                replies: VecDeque::from(vec![(
                    200,
                    json!({
                        "status_enum": "finished",
                        "messages": [{"type": "devin_message", "message": "encoded ok"}]
                    })
                    .to_string(),
                    vec![],
                )]),
            },
        ],
        2,
    );

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set_secret("agent_devin_api_key", "apk_devin_encoding_test_1234")
        .unwrap();
    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(false));

    let service = AgentsService::new(AgentsServiceConfig {
        agents_dir: dir.path().join("agents"),
        hot_phrases_path: dir.path().join("hot_phrases.json"),
        dictionary_path: None,
        config_reader: Arc::new(move || Ok(cfg.clone())),
        secrets,
        server_port: Arc::new(AtomicU16::new(8756)),
        supervise: false,
        inline_start: true,
        recover: true,
        lazy_init: false,
        require_bound: false,
        mock_poll_seconds: 0.01,
        kill_grace_seconds: 0.2,
        devin_base_url: Some(base_url),
    });

    let (s, _) = service
        .manager()
        .launch(&json!({"prompt": "test encoding", "provider": "devin"}))
        .unwrap();
    service.manager().poll_all_now();
    let done = service.manager().store.require(&s.id).unwrap();
    assert_eq!(done.state, "completed");
    server_handle.join().unwrap();
    let reqs = captured.lock().unwrap();
    assert!(
        reqs.iter()
            .any(|r| r.method == "GET" && r.path == "/v1/sessions/dev%2F1%3Fx%3D2%23frag"),
        "expected percent-encoded external_id path, got: {:?}",
        reqs.iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect::<Vec<_>>()
    );
}

#[test]
fn hot_command_snapshot_reads_signature_and_rules_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let store = lf_agents::store::HotCommandStore::new(dir.path().join("hot_commands.json"));
    let (sig0, rules0) = store.load_with_signature();
    assert!(sig0.is_none());
    assert!(rules0.is_empty());

    store
        .mutate(|list| {
            list.push(
                json!({
                    "id": "r1",
                    "trigger": "ask claude",
                    "provider": "claude",
                    "enabled": true
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            Ok::<(), lf_agents::models::AgentError>(())
        })
        .unwrap();
    let (sig1, rules1) = store.load_with_signature();
    assert!(sig1.is_some());
    assert_eq!(rules1.len(), 1);
    assert_eq!(rules1[0]["trigger"], "ask claude");

    store
        .mutate(|list| {
            list[0].insert("trigger".into(), json!("ask devin now"));
            Ok::<(), lf_agents::models::AgentError>(())
        })
        .unwrap();
    let (sig2, rules2) = store.load_with_signature();
    assert!(sig2.is_some());
    assert_eq!(rules2[0]["trigger"], "ask devin now");
}

#[cfg(unix)]
#[test]
fn claude_large_prompt_no_deadlock_and_inherited_stderr_grandchild_does_not_hang() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    // Fake claude script that:
    // 1. Spawns a background grandchild inheriting stderr (`sleep 5 >/dev/null &`) and exits,
    // 2. Writes an immediate stdout line before reading all ~80 KiB from stdin (would deadlock
    //    if parent wrote stdin synchronously before draining stdout).
    let script = dir.path().join("fake-claude-large.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
(sleep 5 >/dev/null) &
echo '{"type":"system","session_id":"large-sid-1"}'
BYTES=$(wc -c | tr -d ' ')
echo "stderr-before-exit" >&2
printf '{"type":"result","session_id":"large-sid-1","result":"read %s bytes","is_error":false}\n' "$BYTES"
exit 0
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = Config::defaults_for(false);
    cfg.set_field("agents_enabled", json!(true));
    cfg.set_field("agent_sandbox", json!(false));
    cfg.set_field("agent_claude_bin", json!(script.to_string_lossy()));
    cfg.set_field("agent_claude_stream", json!(true));
    cfg.set_field("agent_repos", json!([format!("proj={}", repo.display())]));

    let secrets = Arc::new(MemorySecretStore::new());
    let service = make_service(dir.path(), cfg, secrets, None);

    // 20,000 4-byte UTF-8 chars (80,000 bytes, exceeds 64 KiB OS pipe buffer!).
    let large_prompt = "😀".repeat(20_000);
    assert_eq!(large_prompt.chars().count(), 20_000);
    assert!(large_prompt.len() > 65_536);

    let t0 = Instant::now();
    let (s, _) = service
        .manager()
        .launch(&json!({
            "prompt": large_prompt,
            "provider": "claude",
            "repo": "proj"
        }))
        .unwrap();
    let done = wait_terminal(&service, &s.id);
    assert_eq!(done.state, "completed");
    assert_eq!(
        done.result_text,
        format!("read {} bytes", large_prompt.len())
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "inherited stderr grandchild blocked completion for {:?}",
        t0.elapsed()
    );
    service.shutdown();
}
