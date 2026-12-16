//! Live stdio subprocess integration tests for `localflow-mcp`.
//!
//! Spawns the real `localflow-mcp` binary against an isolated sandbox (HOME,
//! XDG/AppData, LOCALFLOW_CONFIG) with seeded SQLite dictation history and
//! prompt queue files, verifying JSON-RPC framing, tool schemas, search/get
//! semantics, error handling, and strict read-only behavior.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::{Duration, Local, Timelike};
use lf_core::history::{HistoryStore, NewEntry};
use serde_json::{json, Value};

const MCP_BIN: &str = env!("CARGO_BIN_EXE_localflow-mcp");

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("profile")).expect("profile dir");
        Self { dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn home(&self) -> PathBuf {
        self.root().join("profile")
    }

    fn config(&self) -> PathBuf {
        self.root().join("config.toml")
    }

    fn history_path(&self) -> PathBuf {
        self.home().join(".localflow").join("history.sqlite")
    }

    fn run(&self, lines: &[Vec<u8>], extra_env: &[(&str, &str)]) -> Vec<Value> {
        let before = snapshot(self.root());
        let mut payload = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                payload.push(b'\n');
            }
            payload.extend_from_slice(line);
        }

        let mut cmd = Command::new(MCP_BIN);
        for (key, _) in std::env::vars_os() {
            let upper = key.to_string_lossy().to_uppercase();
            if upper.starts_with("LOCALFLOW_") || upper.starts_with("XDG_") {
                cmd.env_remove(&key);
            }
        }
        let home = self.home();
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", self.root().join("xdg"))
            .env("APPDATA", self.root().join("appdata"))
            .env("LOCALAPPDATA", self.root().join("localappdata"))
            .env("WIN_PD_OVERRIDE_LOCAL_APPDATA", self.root().join("xdg"))
            .env("LOCALFLOW_CONFIG", self.config())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().expect("spawn localflow-mcp");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&payload)
            .expect("write stdin");
        let output = child.wait_with_output().expect("wait localflow-mcp");
        assert!(
            output.status.success(),
            "localflow-mcp failed ({:?}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.stdout.is_empty() {
            assert!(
                output.stdout.ends_with(b"\n"),
                "stdout must end with newline"
            );
        }

        let replies: Vec<Value> = output
            .stdout
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                let reply: Value = serde_json::from_slice(line).expect("valid json-rpc reply");
                if let Some(info) = reply.pointer("/result/serverInfo") {
                    assert!(info["version"].is_string());
                }
                if let Some(structured) = reply.pointer("/result/structuredContent") {
                    let content = reply["result"]["content"]
                        .as_array()
                        .expect("content array");
                    assert_eq!(content.len(), 1);
                    assert_eq!(content[0]["type"], "text");
                    let parsed: Value =
                        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
                    assert_eq!(&parsed, structured);
                }
                reply
            })
            .collect();

        assert_eq!(
            snapshot(self.root()),
            before,
            "localflow-mcp must not modify its sandbox"
        );
        replies
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut map = BTreeMap::new();
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            if path.is_dir() {
                out.insert(rel, None);
                walk(base, &path, out);
            } else if path.is_file() {
                out.insert(rel, Some(fs::read(&path).unwrap()));
            }
        }
    }
    walk(root, root, &mut map);
    map
}

fn req(method: &str, params: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": method,
        "method": method,
        "params": params,
    }))
    .unwrap()
}

fn call(name: &str, arguments: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": name,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    }))
    .unwrap()
}

fn result_or_error(reply: &Value) -> &Value {
    reply
        .get("result")
        .or_else(|| reply.get("error"))
        .expect("reply has result or error")
}

#[test]
fn rpc_framing_protocol_versions_and_tool_schemas() {
    let sb = Sandbox::new();
    let replies = sb.run(
        &[
            b"   ".to_vec(),
            req("initialize", json!({"protocolVersion": "2024-11-05"})),
            req("initialize", json!({"protocolVersion": "2025-03-26"})),
            req("initialize", json!({"protocolVersion": "2099-12-31"})),
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .unwrap(),
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 29, "result": {}})).unwrap(),
            b"{malformed".to_vec(),
            b"\"\xff\"".to_vec(),
            b"[]".to_vec(),
            b"12".to_vec(),
            req("tools/list", json!({})),
            req("tools/call", json!({"name": "no_such_tool"})),
            req("tools/call", json!({"name": ["no_such_tool"]})),
            req(
                "tools/call",
                json!({"name": "get_dictation", "arguments": []}),
            ),
            req("tools/call", json!({"name": "get_dictation"})),
            call("get_dictation", json!({"id": null})),
            call("get_dictation", json!({"id": true})),
            call("get_dictation", json!({"id": 1.0})),
            call("get_prompt", json!({"id": 1})),
            call("search_dictations", json!({"kind": "typo"})),
            call("search_prompts", json!({"status": "typo"})),
            call("search_prompts", json!({"z": 1, "a": 2})),
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": "ping",
                "method": "ping",
                "params": ["not an object"]
            }))
            .unwrap(),
            req("resources/list", json!({})),
            req("ping", json!({})),
        ],
        &[],
    );
    assert_eq!(replies.len(), 22);
    let versions: Vec<&str> = replies[..3]
        .iter()
        .map(|r| r["result"]["protocolVersion"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["2024-11-05", "2025-03-26", "2025-06-18"]);
    // Malformed / invalid UTF-8 / non-object JSON-RPC frames produce error objects.
    for (idx, reply) in replies.iter().enumerate().take(7).skip(3) {
        assert!(reply.get("error").is_some(), "idx {idx}: {reply:?}");
    }
    let tools: std::collections::BTreeSet<&str> = replies[7]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        [
            "get_dictation",
            "get_prompt",
            "search_dictations",
            "search_prompts"
        ]
        .into_iter()
        .collect()
    );
    // Invalid tool names, argument types, and unknown methods return JSON-RPC errors.
    for (idx, reply) in replies.iter().enumerate().take(21).skip(8) {
        assert!(reply.get("error").is_some(), "idx {idx}: {reply:?}");
    }
    assert_eq!(replies[21]["result"], json!({}));
}

#[test]
fn dictation_search_get_ranking_and_substring_fallback() {
    let sb = Sandbox::new();
    let history = HistoryStore::open(Some(sb.history_path()), None, true).unwrap();
    let today = Local::now()
        .with_hour(12)
        .unwrap()
        .with_minute(0)
        .unwrap()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let day = today - Duration::days(3);

    let pricing = history
        .add(&NewEntry {
            kind: "dictate".into(),
            app_name: Some("Slack".into()),
            bundle_id: Some("com.example.slack".into()),
            category: Some("work".into()),
            duration_s: 3.75,
            raw_text: "pricing page".into(),
            final_text: "Café pricing page".into(),
            status: "ok".into(),
            audio_path: None,
            ts: Some(day.timestamp() as f64),
        })
        .unwrap()
        .unwrap();
    let command = history
        .add(&NewEntry {
            kind: "command".into(),
            app_name: Some("Mail".into()),
            raw_text: "haiku instructions cucumber".into(),
            final_text: "Zucchini supplies".into(),
            ts: Some((today - Duration::days(10)).timestamp() as f64),
            ..NewEntry::new("command")
        })
        .unwrap()
        .unwrap();
    let failed = history
        .add(&NewEntry {
            kind: "dictate".into(),
            app_name: Some("Slack".into()),
            status: "failed".into(),
            final_text: "private".into(),
            ts: Some(today.timestamp() as f64),
            ..NewEntry::new("dictate")
        })
        .unwrap()
        .unwrap();
    let long = history
        .add(&NewEntry {
            kind: "transform".into(),
            final_text: "🌿".repeat(20_001),
            ts: Some(day.timestamp() as f64),
            ..NewEntry::new("transform")
        })
        .unwrap()
        .unwrap();
    history
        .add(&NewEntry {
            kind: "dictate".into(),
            raw_text: "  ".into(),
            ts: Some(today.timestamp() as f64),
            ..NewEntry::new("dictate")
        })
        .unwrap();

    let day_iso = day.date_naive().format("%Y-%m-%d").to_string();
    let replies = sb.run(
        &[
            call("search_dictations", json!({})),
            call("search_dictations", json!({"limit": 0})),
            call(
                "search_dictations",
                json!({"query": "\"pricing page\"", "app": " SLACK "}),
            ),
            call(
                "search_dictations",
                json!({"query": "haiku", "kind": "command"}),
            ),
            call("search_dictations", json!({"query": "cumb"})),
            call(
                "search_dictations",
                json!({"query": "no such content", "limit": null}),
            ),
            call("search_dictations", json!({"app": "com.example.slack"})),
            call(
                "search_dictations",
                json!({"since": day_iso, "until": day_iso}),
            ),
            call(
                "search_dictations",
                json!({"since": "7 D", "until": "today"}),
            ),
            call("search_dictations", json!({"until": "7d"})),
            call("search_dictations", json!({"since": "last Tuesday"})),
            call("search_dictations", json!({"until": "soon"})),
            call("get_dictation", json!({"id": pricing})),
            call("get_dictation", json!({"id": failed})),
            call("get_dictation", json!({"id": long})),
            call("get_dictation", json!({"id": -1})),
        ],
        &[],
    );
    let results: Vec<&Value> = replies.iter().map(result_or_error).collect();
    let recent_ids: Vec<i64> = results[0]["structuredContent"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect();
    assert_eq!(recent_ids, [long, pricing, command]);
    assert_eq!(results[2]["structuredContent"]["results"][0]["id"], pricing);
    assert_eq!(results[3]["structuredContent"]["results"][0]["id"], command);
    assert_eq!(results[4]["structuredContent"]["match"], "substring");
    assert_eq!(results[5]["structuredContent"]["count"], 0);
    assert_eq!(results[6]["structuredContent"]["results"][0]["id"], pricing);
    assert_eq!(results[10]["isError"], true);
    assert_eq!(results[11]["isError"], true);
    assert_eq!(
        results[12]["structuredContent"]["final_text"],
        "Café pricing page"
    );
    assert_eq!(results[13]["structuredContent"]["status"], "failed");
    assert_eq!(results[14]["structuredContent"]["truncated"], true);
    assert_eq!(
        results[14]["structuredContent"]["final_text"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        20_000
    );
    assert_eq!(results[15]["isError"], true);
}

#[test]
fn ranked_limit_counts_dictations_and_long_substring_snippets() {
    let sb = Sandbox::new();
    let history = HistoryStore::open(Some(sb.history_path()), None, true).unwrap();
    let long_id = history
        .add(&NewEntry {
            kind: "dictate".into(),
            final_text: format!("{}\n", "zebra ".repeat(160)).repeat(5),
            ts: Some(1_000.0),
            ..NewEntry::new("dictate")
        })
        .unwrap()
        .unwrap();
    let short_id = history
        .add(&NewEntry {
            kind: "dictate".into(),
            final_text: "a zebra once".into(),
            ts: Some(500.0),
            ..NewEntry::new("dictate")
        })
        .unwrap()
        .unwrap();
    history
        .add(&NewEntry {
            kind: "dictate".into(),
            final_text: format!("{}cucumber {}", "left ".repeat(20), "right ".repeat(45)),
            ..NewEntry::new("dictate")
        })
        .unwrap();

    let replies = sb.run(
        &[
            call("search_dictations", json!({"query": "zebra", "limit": 2})),
            call("search_dictations", json!({"query": "cumb"})),
        ],
        &[],
    );
    let ids: std::collections::BTreeSet<i64> = replies[0]["result"]["structuredContent"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [long_id, short_id].into_iter().collect());

    let sub = &replies[1]["result"]["structuredContent"];
    assert_eq!(sub["match"], "substring");
    assert!(sub["results"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("cucumber"));
}

#[test]
fn history_states_disabled_missing_uninitialized_and_newer() {
    for state in [
        "v2-disabled",
        "legacy-disabled",
        "missing",
        "uninitialized",
        "newer",
    ] {
        let sb = Sandbox::new();
        let path = sb.history_path();
        match state {
            "uninitialized" | "newer" => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let conn = rusqlite::Connection::open(&path).unwrap();
                let ver = if state == "newer" { 2 } else { 0 };
                conn.execute_batch(&format!("PRAGMA user_version = {ver};"))
                    .unwrap();
            }
            "legacy-disabled" => {
                fs::write(
                    sb.home().join(".localflow.toml"),
                    "history_enabled = false\nfireworks_api_key = \"test-key\"\n",
                )
                .unwrap();
            }
            "v2-disabled" => {
                fs::write(
                    sb.config(),
                    "config_version = 2\n[history]\nenabled = false\n",
                )
                .unwrap();
            }
            "missing" => {}
            _ => unreachable!(),
        }

        let replies = sb.run(
            &[
                call("search_dictations", json!({"query": "budget"})),
                call("get_dictation", json!({"id": 1})),
            ],
            &[],
        );
        assert_eq!(replies[1]["result"]["isError"], true, "{state}");
        if matches!(state, "missing" | "uninitialized") {
            assert_eq!(
                replies[0]["result"]["structuredContent"],
                json!({"count": 0, "match": "ranked", "results": []}),
                "{state}"
            );
        } else {
            assert_eq!(replies[0]["result"]["isError"], true, "{state}");
        }
    }
}

#[test]
fn prompt_search_get_relative_cwd_and_malformed_queue() {
    let sb = Sandbox::new();
    let data = sb.home().join(".localflow");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("brief.MD"),
        b"---\r\ntitle: Private header\r\n---\r\n\r\nReview cucumber budget",
    )
    .unwrap();
    fs::write(data.join("too-big.md"), vec![b' '; 256 * 1024 + 1]).unwrap();
    fs::write(data.join("bounded.md"), "🌿".repeat(20_001)).unwrap();
    fs::write(data.join("notes.txt"), "not markdown").unwrap();
    fs::write(data.join("broken.md"), [0xffu8]).unwrap();
    fs::write(
        data.join("queue.json"),
        serde_json::to_string(&json!([
            {"id": "budget", "title": "Budget review", "meeting": "Roadmap", "status": "pending",
             "created": "2024-06-20T13:04:00", "path": "~/.localflow/brief.MD"},
            {"id": "travel", "title": "Travel review", "status": "approved",
             "created": "2024-06-21T13:04:00+02:00", "path": "~/.localflow/missing.md", "repo": "local"},
            {"id": "large", "path": "~/.localflow/too-big.md"},
            {"id": "truncated", "path": "~/.localflow/bounded.md"},
            {"id": "not-md", "path": "~/.localflow/notes.txt"},
            {"id": "invalid-utf8", "path": "~/.localflow/broken.md"},
            {"id": 2},
            3
        ]))
        .unwrap(),
    )
    .unwrap();

    let replies = sb.run(
        &[
            call("search_prompts", json!({"limit": 1000})),
            call("search_prompts", json!({"status": "approved"})),
            call(
                "search_prompts",
                json!({"query": "\"cucumber budget\" roadmap"}),
            ),
            call("search_prompts", json!({"query": "cumb"})),
            call("get_prompt", json!({"id": "budget"})),
            call("get_prompt", json!({"id": "truncated"})),
            call("get_prompt", json!({"id": "travel"})),
            call("get_prompt", json!({"id": "large"})),
            call("get_prompt", json!({"id": "not-md"})),
            call("get_prompt", json!({"id": "invalid-utf8"})),
            call("get_prompt", json!({"id": "doesn't exist"})),
        ],
        &[],
    );
    assert_eq!(replies[0]["result"]["structuredContent"]["count"], 6);
    assert_eq!(replies[1]["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        replies[2]["result"]["structuredContent"]["results"][0]["id"],
        "budget"
    );
    assert_eq!(
        replies[3]["result"]["structuredContent"]["match"],
        "substring"
    );
    assert_eq!(
        replies[4]["result"]["structuredContent"]["body"],
        "Review cucumber budget"
    );
    assert_eq!(replies[5]["result"]["structuredContent"]["truncated"], true);
    for (idx, reply) in replies.iter().enumerate().take(10).skip(6) {
        assert_eq!(
            reply["result"]["structuredContent"]["note"], "prompt file missing",
            "idx {idx}"
        );
    }
    assert_eq!(replies[10]["result"]["isError"], true);

    // Relative prompt path resolved via LOCALFLOW_MCP_PROMPTS_CWD.
    let runtime = sb.root().join("runtime");
    fs::create_dir_all(runtime.join("notes")).unwrap();
    fs::write(
        runtime.join("notes").join("walrus-brief.md"),
        "Runtime walrus body",
    )
    .unwrap();
    fs::write(
        data.join("queue.json"),
        serde_json::to_string(&json!([
            {"id": "rel", "title": "Rel", "created": "2024-06-20T13:04:00",
             "path": "notes/walrus-brief.md"}
        ]))
        .unwrap(),
    )
    .unwrap();
    let rel_reqs = [
        call("get_prompt", json!({"id": "rel"})),
        call("search_prompts", json!({"query": "walrus"})),
    ];
    let supplied = sb.run(
        &rel_reqs,
        &[("LOCALFLOW_MCP_PROMPTS_CWD", runtime.to_str().unwrap())],
    );
    assert_eq!(
        supplied[0]["result"]["structuredContent"]["body"],
        "Runtime walrus body"
    );
    assert_eq!(
        supplied[1]["result"]["structuredContent"]["results"][0]["id"],
        "rel"
    );
    let unset = sb.run(&rel_reqs, &[]);
    assert_eq!(
        unset[0]["result"]["structuredContent"]["note"],
        "prompt file missing"
    );
    let empty = sb.run(&rel_reqs, &[("LOCALFLOW_MCP_PROMPTS_CWD", "")]);
    assert_eq!(
        empty[0]["result"]["structuredContent"]["note"],
        "prompt file missing"
    );

    // Malformed / missing queue.json returns empty recent results.
    fs::write(data.join("queue.json"), "[not json").unwrap();
    let malformed = sb.run(&[call("search_prompts", json!({}))], &[]);
    assert_eq!(
        malformed[0]["result"]["structuredContent"],
        json!({"count": 0, "match": "recent", "results": []})
    );
    fs::remove_file(data.join("queue.json")).unwrap();
    let missing = sb.run(&[call("search_prompts", json!({}))], &[]);
    assert_eq!(
        missing[0]["result"]["structuredContent"],
        json!({"count": 0, "match": "recent", "results": []})
    );
}
