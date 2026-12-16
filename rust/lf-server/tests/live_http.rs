//! Live TCP integration tests for `lf-server`'s `Server::bind_with_state`
//! with real `ConnectInfo<SocketAddr>`, authentication, local-only guards,
//! retired Web UI routes, and OpenAPI/docs endpoints.

use lf_core::config::Config;
use lf_server::{backend::UnavailableBackend, Server, ServerState};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::oneshot;

const TOKEN: &str = "live-http-test-token";

struct RunningServer {
    base: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl RunningServer {
    async fn start() -> Self {
        let mut config = Config::default();
        config.set_field("meetings_enabled", json!(false));
        let state = Arc::new(ServerState::new(
            config,
            TOKEN.into(),
            Arc::new(UnavailableBackend),
        ));
        let server = Server::bind_with_state("127.0.0.1", 0, state)
            .await
            .expect("bind");
        let addr = server.local_addr().expect("local_addr");
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            server
                .run_until(async move {
                    let _ = rx.await;
                })
                .await
        });
        Self {
            base: format!("http://127.0.0.1:{}", addr.port()),
            stop: Some(tx),
            task: Some(task),
        }
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn live_tcp_auth_retired_web_ui_docs_and_local_only_config_guards() {
    let srv = RunningServer::start().await;
    let base = srv.base.clone();

    tokio::task::spawn_blocking(move || {
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();

        // /healthz is unauthenticated.
        let r = client.get(format!("{base}/healthz")).send().unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.json::<Value>().unwrap(), json!({"ok": true}));

        // Retired Web HTML UI and launch-code routes require auth and return 404 when authenticated.
        for path in ["/", "/settings", "/api/launch-code"] {
            let unauth = client.get(format!("{base}{path}")).send().unwrap();
            assert_eq!(unauth.status(), 401, "GET {path} unauth");

            let remote = client
                .get(format!("{base}{path}"))
                .header("Host", "remote.example")
                .send()
                .unwrap();
            assert_eq!(remote.status(), 403, "GET {path} remote host");

            let authed = client
                .get(format!("{base}{path}"))
                .header("X-Localflow-Token", TOKEN)
                .send()
                .unwrap();
            assert_eq!(authed.status(), 404, "GET {path} authed");
        }
        let launch_post = client
            .post(format!("{base}/api/launch-code"))
            .header("X-Localflow-Token", TOKEN)
            .send()
            .unwrap();
        assert_eq!(launch_post.status(), 404);

        // API docs & OpenAPI schema stay available and omit retired web UI routes.
        for path in ["/docs", "/redoc", "/docs/oauth2-redirect"] {
            let r = client
                .get(format!("{base}{path}"))
                .header("X-Localflow-Token", TOKEN)
                .send()
                .unwrap();
            assert_eq!(r.status(), 200, "{path}");
        }
        let spec: Value = client
            .get(format!("{base}/openapi.json"))
            .header("X-Localflow-Token", TOKEN)
            .send()
            .unwrap()
            .json()
            .unwrap();
        let paths = spec["paths"].as_object().unwrap();
        assert!(!paths.contains_key("/"));
        assert!(!paths.contains_key("/settings"));
        assert!(!paths.contains_key("/api/launch-code"));
        assert!(paths.contains_key("/healthz"));
        assert!(paths.contains_key("/api/config"));

        // Non-local Host or proxy headers block local-only config changes even with valid token.
        let remote_put = client
            .put(format!("{base}/api/config"))
            .header("X-Localflow-Token", TOKEN)
            .header("X-Forwarded-For", "10.0.0.9")
            .json(&json!({"llm": {"provider": "openai"}}))
            .send()
            .unwrap();
        assert_eq!(remote_put.status(), 403);
        assert_eq!(
            remote_put.json::<Value>().unwrap(),
            json!({"detail": "llm.provider and llm.base_url can only be changed on this computer"})
        );

        let remote_agent_put = client
            .put(format!("{base}/api/config"))
            .header("X-Localflow-Token", TOKEN)
            .header("Host", "remote.example")
            .json(&json!({"agents": {"allow_remote": true}}))
            .send()
            .unwrap();
        assert_eq!(remote_agent_put.status(), 403);
    })
    .await
    .unwrap();

    srv.shutdown().await;
}
