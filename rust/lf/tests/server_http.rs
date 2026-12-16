//! Standalone live-HTTP integration tests for `lf-rs serve`.
//!
//! Spawns the real `lf-rs serve` binary on a free loopback port against an
//! isolated sandbox (HOME, XDG/AppData, LOCALFLOW_CONFIG, empty secret
//! overrides, pre-seeded API token) and exercises auth, config, providers,
//! multipart transcription, meetings, and speaker/voiceprint round-trips.

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use lf_meetings::speakers::{
    bundle,
    store::{build_record, SpeakerEntry},
    SpeakerData,
};
use lf_meetings::writer::{ObsidianWriter, WriteNote};
use lf_meetings::Segment;
use serde_json::{json, Value};

const LF_RS: &str = env!("CARGO_BIN_EXE_lf-rs");
const TOKEN: &str = "localflow-rust-live-http-token";
const SECRETS: &[&str] = &[
    "LLM_API_KEY",
    "FIREWORKS_API_KEY",
    "LLM_ACTIVATION_INDEX",
    "PROVIDER_KEY_FIREWORKS",
    "PROVIDER_KEY_OPENAI",
    "PROVIDER_KEY_OPENROUTER",
    "PROVIDER_KEY_GROQ",
    "PROVIDER_KEY_TOGETHER",
    "PROVIDER_KEY_CUSTOM",
];

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct LiveServer {
    dir: tempfile::TempDir,
    port: u16,
    child: Child,
    client: reqwest::blocking::Client,
}

impl LiveServer {
    fn start(config_toml: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        let xdg_config = root.join("xdg-config");
        let xdg_data = root.join("xdg-data");
        let roaming = root.join("roaming");
        let local = root.join("local");
        let config_path = root.join("config").join("config.toml");

        for d in [
            &home,
            &xdg_config,
            &xdg_data,
            &roaming,
            &local,
            config_path.parent().unwrap(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(&config_path, config_toml).unwrap();

        // Seed the API token where lf_core::apitoken reads it on Unix/macOS and Windows.
        for base in [&xdg_config, &local] {
            let token_file = base.join("localflow").join("api-token");
            fs::create_dir_all(token_file.parent().unwrap()).unwrap();
            fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        }

        let port = free_port();
        let log_path = root.join("rust-server.log");
        let log = fs::File::create(&log_path).unwrap();
        let log_err = log.try_clone().unwrap();

        let mut cmd = Command::new(LF_RS);
        cmd.args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));

        for (key, _) in std::env::vars_os() {
            let upper = key.to_string_lossy().to_uppercase();
            if upper.starts_with("LOCALFLOW_")
                || upper.starts_with("XDG_")
                || upper.ends_with("_API_KEY")
            {
                cmd.env_remove(&key);
            }
        }
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .env("APPDATA", &roaming)
            .env("LOCALAPPDATA", &local)
            .env("WIN_PD_OVERRIDE_LOCAL_APPDATA", &local)
            .env("WIN_PD_OVERRIDE_ROAMING_APPDATA", &roaming)
            .env("LOCALFLOW_CONFIG", &config_path)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", root.join("no-bus").display()),
            );
        for name in SECRETS {
            cmd.env(format!("LOCALFLOW_{name}"), "");
        }

        let mut child = cmd.spawn().expect("spawn lf-rs serve");
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(30);
        let health_url = format!("http://127.0.0.1:{port}/healthz");
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let text = fs::read_to_string(&log_path).unwrap_or_default();
                panic!("lf-rs serve exited early ({status}): {text}");
            }
            if let Ok(resp) = client.get(&health_url).send() {
                if resp.status() == 200 {
                    break;
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let text = fs::read_to_string(&log_path).unwrap_or_default();
                panic!("lf-rs serve did not become healthy within 30s: {text}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        // Startup must never rotate the seeded token (Unix/macOS or Windows).
        for base in [&xdg_config, &local] {
            let token_file = base.join("localflow").join("api-token");
            assert_eq!(fs::read_to_string(token_file).unwrap().trim(), TOKEN);
        }

        Self {
            dir,
            port,
            child,
            client,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn config_path(&self) -> PathBuf {
        self.dir.path().join("config").join("config.toml")
    }

    fn get_json(&self, path: &str) -> (u16, Value) {
        let r = self
            .client
            .get(self.url(path))
            .header("X-Localflow-Token", TOKEN)
            .send()
            .unwrap();
        let status = r.status().as_u16();
        let body = r.json::<Value>().unwrap_or(Value::Null);
        (status, body)
    }

    fn send_json(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self
            .client
            .request(method, self.url(path))
            .header("X-Localflow-Token", TOKEN);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().unwrap();
        let status = r.status().as_u16();
        let body = r.json::<Value>().unwrap_or(Value::Null);
        (status, body)
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn silent_wav_bytes() -> Vec<u8> {
    let sample_rate: u32 = 16_000;
    let num_samples: u32 = 16_000;
    let data_bytes: u32 = num_samples * 2;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    wav.resize(44 + data_bytes as usize, 0);
    wav
}

#[test]
fn live_server_auth_config_providers_multipart_and_meetings() {
    let srv = LiveServer::start(
        "config_version = 2\n[features]\nmeetings = false\n[meetings]\nwatch = false\n",
    );

    // Unauthenticated health check and auth enforcement (including hostile Host).
    let health = srv.client.get(srv.url("/healthz")).send().unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.json::<Value>().unwrap(), json!({"ok": true}));

    for path in [
        "/",
        "/settings",
        "/api/launch-code",
        "/api/config",
        "/api/status",
        "/api/providers/stt",
        "/api/providers/llm",
        "/api/models",
        "/api/secrets",
        "/api/perf",
        "/meeting/templates",
        "/meeting/status",
        "/prompts",
        "/docs",
        "/openapi.json",
        "/%61pi/config",
    ] {
        let local_unauth = srv.client.get(srv.url(path)).send().unwrap();
        assert_eq!(local_unauth.status(), 401, "unauth {path}");
        let remote_unauth = srv
            .client
            .get(srv.url(path))
            .header("Host", "remote.example")
            .send()
            .unwrap();
        assert_eq!(remote_unauth.status(), 403, "remote {path}");
    }

    // Valid token via query param works; wrong header overrides query token.
    let q_ok = srv
        .client
        .get(srv.url(&format!("/api/config?token={TOKEN}")))
        .send()
        .unwrap();
    assert_eq!(q_ok.status(), 200);
    let q_bad = srv
        .client
        .get(srv.url(&format!("/api/config?token={TOKEN}")))
        .header("X-Localflow-Token", "wrong")
        .send()
        .unwrap();
    assert_eq!(q_bad.status(), 401);

    // Retired Web UI routes return 404 when authenticated.
    assert_eq!(srv.get_json("/").0, 404);
    assert_eq!(srv.get_json("/settings").0, 404);
    assert_eq!(
        srv.send_json(reqwest::Method::POST, "/api/launch-code", None)
            .0,
        404
    );

    // Providers, status, models, secrets, autostart, error codes.
    let (s, stt) = srv.get_json("/api/providers/stt");
    assert_eq!(s, 200);
    assert!(stt
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["available"] == true));
    assert_eq!(srv.get_json("/api/providers/llm").0, 200);
    let (s, status) = srv.get_json("/api/status");
    assert_eq!(s, 200);
    assert_eq!(status["autostart"], "unavailable");
    assert_eq!(srv.get_json("/api/models").0, 422);
    assert_eq!(srv.get_json("/api/models?kind=stt&provider=auto").0, 200);
    assert_eq!(
        srv.send_json(
            reqwest::Method::POST,
            "/api/test/llm",
            Some(json!({"provider": "bogus"}))
        )
        .0,
        200
    );
    let (s, secrets) = srv.get_json("/api/secrets");
    assert_eq!(s, 200);
    assert!(secrets
        .as_object()
        .unwrap()
        .values()
        .all(|v| v == &json!(false)));
    assert_eq!(
        srv.send_json(
            reqwest::Method::PUT,
            "/api/secrets/bogus",
            Some(json!({"value": "x"}))
        )
        .0,
        404
    );
    assert_eq!(
        srv.send_json(
            reqwest::Method::PUT,
            "/api/secrets/llm_api_key",
            Some(json!({"value": 123}))
        )
        .0,
        400
    );
    assert_eq!(
        srv.send_json(
            reqwest::Method::POST,
            "/api/autostart",
            Some(json!({"enabled": "true"}))
        )
        .0,
        400
    );

    // PUT /api/config preserves external edits made after startup.
    fs::write(
        srv.config_path(),
        "config_version = 2\n[features]\nmeetings = false\n[meetings]\nwatch = false\n[llm]\nmodel = \"edited-outside\"\n",
    )
    .unwrap();
    let (s, put) = srv.send_json(
        reqwest::Method::PUT,
        "/api/config",
        Some(json!({"dictation": {"sample_rate": 22050}})),
    );
    assert_eq!(s, 200, "{put}");
    assert_eq!(put["llm"]["model"], "edited-outside");
    assert_eq!(put["dictation"]["sample_rate"], 22050);

    // PUT /api/config rejects unreadable config with 503 without overwriting.
    let remembered = srv.get_json("/api/config").1;
    let broken = b"config_version = 2\n[llm\nmodel = \n";
    fs::write(srv.config_path(), broken).unwrap();
    assert_eq!(
        srv.send_json(
            reqwest::Method::PUT,
            "/api/config",
            Some(json!({"dictation": {"sample_rate": 16000}})),
        ),
        (503, json!({"detail": "could not load config"}))
    );
    assert_eq!(fs::read(srv.config_path()).unwrap(), broken);
    assert_eq!(srv.get_json("/api/config"), (200, remembered));

    // Restore clean config for subsequent checks.
    fs::write(
        srv.config_path(),
        "config_version = 2\n[features]\nmeetings = false\n[meetings]\nwatch = false\n",
    )
    .unwrap();

    // Upload limit, 405, 404, empty recall, unknown template.
    // Close the connection so hyper does not race a pooled keep-alive request
    // against closing the undrained socket after returning 413.
    let too_large = srv
        .client
        .post(srv.url("/transcribe"))
        .header("X-Localflow-Token", TOKEN)
        .header("Connection", "close")
        .header(
            "Content-Length",
            (lf_server::MAX_UPLOAD_BYTES + 1).to_string(),
        )
        .send()
        .unwrap();
    assert_eq!(too_large.status(), 413);
    assert_eq!(
        srv.send_json(reqwest::Method::POST, "/api/config", Some(json!({})))
            .0,
        405
    );
    assert_eq!(srv.get_json("/not-a-route").0, 404);
    assert_eq!(
        srv.send_json(
            reqwest::Method::POST,
            "/api/recall",
            Some(json!({"question": ""}))
        ),
        (400, json!({"detail": "question is empty"}))
    );
    assert_eq!(
        srv.send_json(
            reqwest::Method::POST,
            "/meeting/start",
            Some(json!({"template": "missing"}))
        ),
        (400, json!({"detail": "unknown template 'missing'"}))
    );

    // Silent WAV multipart upload decodes cleanly without loading an STT model.
    let mut upload = Vec::new();
    upload.extend_from_slice(
        b"--lf-test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"silence.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    upload.extend_from_slice(&silent_wav_bytes());
    upload.extend_from_slice(b"\r\n--lf-test--\r\n");
    let transcribe = srv
        .client
        .post(srv.url("/transcribe"))
        .header("X-Localflow-Token", TOKEN)
        .header("Content-Type", "multipart/form-data; boundary=lf-test")
        .body(upload)
        .send()
        .unwrap();
    assert_eq!(transcribe.status(), 200);
    let body: Value = transcribe.json().unwrap();
    assert_eq!(body["text"], "");
    assert!(body["ms"].is_i64());
    assert_eq!(srv.get_json("/api/status").1["stt"]["loaded"], false);

    // Local meeting templates and idle session status/stop behavior.
    let templates = srv.home().join(".localflow").join("meeting_templates");
    fs::create_dir_all(&templates).unwrap();
    fs::write(
        templates.join("sandbox.md"),
        "---\nname: Sandbox meeting\n---\n## Decisions\n",
    )
    .unwrap();
    let (s, tpl_body) = srv.get_json("/meeting/templates");
    assert_eq!(s, 200);
    let tpl = tpl_body["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "sandbox")
        .expect("sandbox template");
    assert_eq!(tpl["name"], "Sandbox meeting");
    assert_eq!(tpl["sections"], json!(["Decisions"]));

    assert_eq!(srv.get_json("/meeting/status").1["session"], Value::Null);
    assert_eq!(
        srv.send_json(reqwest::Method::POST, "/meeting/stop", None),
        (409, json!({"detail": "no meeting session running"}))
    );

    // Speaker recognition defaults off: 403 before reading body (even with oversized Content-Length).
    let mut stream = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "POST /api/speakers HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Localflow-Token: {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 200000\r\nConnection: close\r\n\r\n",
        srv.port
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 403"), "{raw}");
    assert!(raw.contains("speaker recognition is off"), "{raw}");

    let (s, diar) = srv.get_json("/api/diarization/status");
    assert_eq!(s, 200);
    assert!(diar["models"].is_array());
}

#[test]
fn live_server_speaker_and_voiceprint_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let vault_json = serde_json::to_string(&vault.to_string_lossy()).unwrap();
    let cfg = format!(
        "config_version = 2\n[features]\nmeetings = false\n[meetings]\nwatch = false\nvault_path = {vault_json}\nspeaker_diarization = true\nspeaker_recognition = true\ndiarization_backend = \"mock\"\n"
    );
    let srv = LiveServer::start(&cfg);

    // Seed a saved diarized meeting note + sidecar + one voiceprint directly.
    let meetings_root = srv.home().join(".localflow").join("meetings");
    let speakers_root = srv.home().join(".localflow").join("speakers");
    let data = SpeakerData::with_roots(&meetings_root, &speakers_root);

    let segments = vec![
        Segment {
            offset_seconds: 0.0,
            end_seconds: None,
            text: "we ship Friday".into(),
            source: "me".into(),
            speaker_id: None,
            speaker_label: None,
        },
        Segment {
            offset_seconds: 3.0,
            end_seconds: Some(5.0),
            text: "pricing is done".into(),
            source: "others".into(),
            speaker_id: Some("S1".into()),
            speaker_label: Some("Speaker 1".into()),
        },
        Segment {
            offset_seconds: 6.0,
            end_seconds: Some(8.0),
            text: "docs too".into(),
            source: "others".into(),
            speaker_id: Some("S2".into()),
            speaker_label: Some("Speaker 2".into()),
        },
        Segment {
            offset_seconds: 9.0,
            end_seconds: Some(11.0),
            text: "and the blog".into(),
            source: "others".into(),
            speaker_id: Some("S3".into()),
            speaker_label: Some("Speaker 3".into()),
        },
    ];
    let started_at = chrono::NaiveDate::from_ymd_opt(2026, 11, 25)
        .unwrap()
        .and_hms_opt(10, 30, 0)
        .unwrap();
    let writer = ObsidianWriter::new(&vault, Path::new("Notes"), Path::new("Transcripts"));
    let saved = writer
        .write(&WriteNote {
            title: "Launch",
            category: "Zoom",
            started_at,
            duration_seconds: 125.0,
            notes_md: "## Summary\nShip",
            segments: &segments,
            user_notes: "- **00:03** **Speaker 1:** not a transcript line",
            template: "general",
            generated_title: false,
        })
        .unwrap();
    let mid = saved.meeting_id.clone().expect("meeting_id");
    let centroid = vec![0.0, 0.6, 0.8, 0.0];
    let entries = vec![
        SpeakerEntry {
            id: "S1".into(),
            source: "others".into(),
            label: "Speaker 1".into(),
            name: None,
            voiceprint_id: None,
            seconds: 4.0,
            centroid: None,
        },
        SpeakerEntry {
            id: "S2".into(),
            source: "others".into(),
            label: "Speaker 2".into(),
            name: None,
            voiceprint_id: None,
            seconds: 2.0,
            centroid: Some(centroid.clone()),
        },
        SpeakerEntry {
            id: "S3".into(),
            source: "others".into(),
            label: "Speaker 3".into(),
            name: None,
            voiceprint_id: None,
            seconds: 2.0,
            centroid: Some(vec![1.0, 0.0, 0.0, 0.0]),
        },
    ];
    let record = build_record(
        &mid,
        &saved.log_path.to_string_lossy(),
        &saved.notes_path.to_string_lossy(),
        "2026-11-25T10:30:00",
        Some("mock"),
        "ok",
        &entries,
        &segments,
    );
    {
        let held = data.lock_sidecars();
        data.store().save(&held, &record).unwrap();
    }
    let ana = {
        let held = data.lock_registry();
        data.registry()
            .enroll(&held, "Ana", &[vec![1.0f32, 0.0, 0.0, 0.0]], "mock", None)
            .unwrap()
    };

    // Rename S1 -> Dana and merge S3 -> S2 over HTTP.
    let (s, body) = srv.get_json(&format!("/api/meetings/{mid}/speakers"));
    assert_eq!(s, 200);
    assert_eq!(body["meeting_id"], mid);

    assert_eq!(
        srv.send_json(
            reqwest::Method::PUT,
            &format!("/api/meetings/{mid}/speakers/S1"),
            Some(json!({"name": "Dana"}))
        )
        .0,
        200
    );
    assert_eq!(
        srv.send_json(
            reqwest::Method::POST,
            &format!("/api/meetings/{mid}/speakers/merge"),
            Some(json!({"from": "S3", "into": "S2"}))
        )
        .0,
        200
    );
    let log_text = fs::read_to_string(&saved.log_path).unwrap();
    assert!(log_text.contains("**00:03** **Dana:** pricing is done"));
    assert!(log_text.contains("**00:09** **Speaker 2:** and the blog"));
    assert!(log_text.contains("- **00:03** **Speaker 1:** not a transcript line"));

    // Enroll Bo from S2, rename Bo -> Bo B, verify export ZIP + remote refusal, and forget all.
    let (s, bo) = srv.send_json(
        reqwest::Method::POST,
        "/api/speakers",
        Some(json!({"name": "Bo", "meeting_id": mid, "speaker_id": "S2"})),
    );
    assert_eq!(s, 201, "{bo}");
    let bo_id = bo["id"].as_str().unwrap().to_string();
    let (s, renamed) = srv.send_json(
        reqwest::Method::PATCH,
        &format!("/api/speakers/{bo_id}"),
        Some(json!({"name": "Bo B"})),
    );
    assert_eq!(s, 200);
    assert_eq!(renamed["name"], "Bo B");

    // Remote export is forbidden.
    for (hdr, val) in [
        ("Host", "remote.example"),
        ("X-Forwarded-For", "10.0.0.9"),
        ("Via", "1.1 proxy"),
    ] {
        let r = srv
            .client
            .get(srv.url("/api/speakers/export"))
            .header("X-Localflow-Token", TOKEN)
            .header(hdr, val)
            .send()
            .unwrap();
        assert_eq!(r.status(), 403, "{hdr}: {val}");
    }

    // Local export returns a valid speaker ZIP containing Ana and Bo B.
    let export = srv
        .client
        .get(srv.url("/api/speakers/export"))
        .header("X-Localflow-Token", TOKEN)
        .send()
        .unwrap();
    assert_eq!(export.status(), 200);
    assert_eq!(export.headers()["content-type"], "application/zip");
    assert_eq!(export.headers()["cache-control"], "no-store");
    assert_eq!(export.headers()["x-content-type-options"], "nosniff");
    let zip_bytes = export.bytes().unwrap();
    let parsed = bundle::read(&zip_bytes).unwrap();
    assert_eq!(parsed.entries.len(), 2);
    let exported_ids: std::collections::BTreeSet<&str> = parsed
        .entries
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        exported_ids,
        [ana.id.as_str(), bo_id.as_str()].into_iter().collect()
    );

    // Forget all voiceprints and verify transcripts keep speaker names.
    let (s, forgotten) = srv.send_json(reqwest::Method::DELETE, "/api/speakers", None);
    assert_eq!((s, forgotten), (200, json!({"forgotten": 2})));
    assert!(data.registry().list().is_empty());
    assert!(fs::read_to_string(&saved.log_path)
        .unwrap()
        .contains("Dana"));
}
