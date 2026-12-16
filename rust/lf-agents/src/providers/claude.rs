//! `claude -p` as a local headless subprocess.
//! Port of `localflow/agents/providers/claude.py`.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use lf_core::config::Config;
use regex::Regex;
use serde_json::Value;

use crate::models::{
    truncate_chars, AgentSession, ProviderCapabilities, ProviderError, Readiness, SessionError,
};
use crate::providers::{
    is_executable_file, which_binary, AgentProvider, EventSink, ProviderContext,
};
use crate::redact::scrub_env;

pub static MODEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._:\[\]-]{0,80}$").expect("valid regex"));

const PERMISSION_MODES: &[&str] = &["default", "acceptEdits", "plan"];
const VERSION_TIMEOUT_SECONDS: u64 = 10;
const MAX_STDOUT_LINES: usize = 4000;
const MAX_STDERR_LINES: usize = 200;
const POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

pub fn build_argv(config: &Config, resume_id: &str, model_override: &str) -> Vec<String> {
    let wrapper = config.field_str("agent_claude_wrapper").unwrap_or("none");
    let binary = config
        .field_str("agent_claude_bin")
        .filter(|s| !s.is_empty())
        .unwrap_or("claude");
    let mut argv = if wrapper == "headroom" {
        vec![
            "headroom".to_string(),
            "wrap".to_string(),
            binary.to_string(),
            "--".to_string(),
        ]
    } else {
        vec![binary.to_string()]
    };
    if config.field_bool("agent_claude_stream").unwrap_or(false) {
        argv.extend([
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ]);
    } else {
        argv.extend([
            "-p".to_string(),
            "--output-format".to_string(),
            "json".to_string(),
        ]);
    }
    if !resume_id.is_empty() {
        argv.push("--resume".to_string());
        argv.push(resume_id.to_string());
    }
    let mode = config
        .field_str("agent_claude_permission_mode")
        .unwrap_or("default");
    if PERMISSION_MODES.contains(&mode) && mode != "default" {
        argv.push("--permission-mode".to_string());
        argv.push(mode.to_string());
    }
    let model = if !model_override.is_empty() {
        model_override
    } else {
        config.field_str("agent_claude_model").unwrap_or_default()
    };
    if !model.is_empty() && MODEL_RE.is_match(model) {
        argv.push("--model".to_string());
        argv.push(model.to_string());
    }
    argv
}

pub fn wrapper_env(wrapper: &str) -> &'static [(&'static str, &'static str)] {
    match wrapper {
        "headroom" => &[
            ("HEADROOM_SAVINGS_PROFILE", "coding"),
            ("HEADROOM_TELEMETRY", "on"),
            ("HEADROOM_BEACON", "off"),
        ],
        _ => &[],
    }
}

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| truncate_chars(line, 200))
        .unwrap_or_else(|| "no output".to_string())
}

fn result_object(lines: &VecDeque<String>) -> Option<Value> {
    for line in lines.iter().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.get("type").and_then(Value::as_str) == Some("result") {
                return Some(val);
            }
        }
    }
    None
}

fn assistant_text(data: &Value) -> String {
    let Some(content) = data
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    let mut parts = String::new();
    for block in content {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                parts.push_str(text);
            }
        }
    }
    parts
}

struct RunningProc {
    pid: u32,
    exited: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}

pub struct ClaudeProvider {
    ctx: Arc<ProviderContext>,
    procs: Arc<Mutex<HashMap<String, RunningProc>>>,
}

impl ClaudeProvider {
    pub fn new(ctx: Arc<ProviderContext>) -> Self {
        Self {
            ctx,
            procs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn binary_found(&self, config: &Config) -> bool {
        let binary = config
            .field_str("agent_claude_bin")
            .filter(|s| !s.is_empty())
            .unwrap_or("claude");
        let path = Path::new(binary);
        if path.is_absolute() {
            is_executable_file(path)
        } else {
            which_binary(binary).is_some()
        }
    }

    fn build_env(&self, config: &Config) -> HashMap<String, String> {
        let raw: HashMap<String, String> = std::env::vars().collect();
        let mut env = scrub_env(&raw);
        env.remove("ANTHROPIC_API_KEY");
        let key = self.ctx.get_secret("agent_claude_api_key");
        if !key.is_empty() {
            env.insert("ANTHROPIC_API_KEY".to_string(), key);
        }
        let wrapper = config.field_str("agent_claude_wrapper").unwrap_or("none");
        for (k, v) in wrapper_env(wrapper) {
            env.insert((*k).to_string(), (*v).to_string());
        }
        env
    }

    fn run_version_check(&self, binary: &str) -> Readiness {
        let raw: HashMap<String, String> = std::env::vars().collect();
        let env = scrub_env(&raw);
        let mut child = match Command::new(binary)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .envs(env)
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                return Readiness::not_ready(
                    "missing_binary",
                    format!("claude --version failed ({:?}).", err.kind()),
                )
            }
        };
        let deadline = Instant::now() + Duration::from_secs(VERSION_TIMEOUT_SECONDS);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut out = String::new();
                    if let Some(mut stdout) = child.stdout.take() {
                        let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
                    }
                    if !status.success() {
                        return Readiness::not_ready(
                            "missing_binary",
                            format!("claude --version exited {}.", status.code().unwrap_or(-1)),
                        );
                    }
                    return Readiness::ok_detail(self.ctx.redactor.redact(&last_line(&out)));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Readiness::not_ready(
                            "missing_binary",
                            "claude --version failed (TimeoutExpired).",
                        );
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Readiness::not_ready(
                        "missing_binary",
                        format!("claude --version failed ({:?}).", err.kind()),
                    );
                }
            }
        }
    }
}

impl AgentProvider for ClaudeProvider {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn label(&self) -> String {
        "Claude Code".to_string()
    }

    fn capabilities(&self, config: &Config) -> ProviderCapabilities {
        ProviderCapabilities {
            kind: "local_process".to_string(),
            resume: true,
            live_message: false,
            cancel: true,
            streaming: config.field_bool("agent_claude_stream").unwrap_or(false),
            needs_cwd: true,
            reattach: false,
            secret_names: vec!["agent_claude_api_key".to_string()],
        }
    }

    fn secret_names(&self) -> Vec<String> {
        vec!["agent_claude_api_key".to_string()]
    }

    fn required_secrets(&self, _config: &Config) -> Vec<String> {
        // Optional: empty means the CLI uses its own login.
        Vec::new()
    }

    fn readiness(&self, config: &Config, deep: bool) -> Readiness {
        let wrapper = config.field_str("agent_claude_wrapper").unwrap_or("none");
        if !self.binary_found(config) {
            return Readiness::not_ready(
                "missing_binary",
                "The claude command was not found; install Claude Code or set agents.claude_bin.",
            );
        }
        if wrapper == "headroom" && which_binary("headroom").is_none() {
            return Readiness::not_ready(
                "missing_wrapper",
                "The headroom command was not found; install it or set agents.claude_wrapper to none.",
            );
        }
        if !deep {
            return Readiness::ok();
        }
        let binary = config
            .field_str("agent_claude_bin")
            .filter(|s| !s.is_empty())
            .unwrap_or("claude");
        self.run_version_check(binary)
    }

    fn pinned(&self, _config: &Config) -> Arc<dyn AgentProvider> {
        // Share the same process table so stop/cancel/close find the running child.
        Arc::new(Self {
            ctx: self.ctx.clone(),
            procs: self.procs.clone(),
        })
    }

    fn start(
        &self,
        config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        if session.cwd.is_empty() || !Path::new(&session.cwd).is_dir() {
            return Err(ProviderError::new(
                "spawn_failed",
                "the working directory does not exist",
            ));
        }
        let resume_id = session
            .internal
            .get("resume_external_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let model_override = session.options().get("model").cloned().unwrap_or_default();
        let argv = build_argv(config, resume_id, &model_override);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&session.cwd)
            .env_clear()
            .envs(self.build_env(config))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid() is async-signal-safe and puts the child in its own
            // process group so stop/cancel/close can signal the whole group.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }

        let child = cmd.spawn().map_err(|err| {
            ProviderError::new(
                "spawn_failed",
                format!("could not start claude ({:?})", err.kind()),
            )
        })?;
        let pid = child.id();
        let exited = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        {
            let mut procs = self.procs.lock().unwrap_or_else(|p| p.into_inner());
            procs.insert(
                session.id.clone(),
                RunningProc {
                    pid,
                    exited: exited.clone(),
                    stopped: stopped.clone(),
                },
            );
        }
        let streaming = config.field_bool("agent_claude_stream").unwrap_or(false);
        let prompt = session.prompt.clone();
        let session_id = session.id.clone();
        let procs = self.procs.clone();
        let _ = std::thread::Builder::new()
            .name(format!("lf-agents-claude-{session_id}"))
            .spawn(move || {
                read_claude_process(
                    session_id, prompt, child, pid, exited, stopped, procs, sink, streaming,
                );
            });
        Ok(())
    }

    fn stop(&self, session: &AgentSession) {
        let entry = {
            let procs = self.procs.lock().unwrap_or_else(|p| p.into_inner());
            procs
                .get(&session.id)
                .map(|p| (p.pid, p.exited.clone(), p.stopped.clone()))
        };
        let Some((pid, exited, stopped)) = entry else {
            return;
        };
        stopped.store(true, Ordering::Release);
        if exited.load(Ordering::Acquire) {
            // On Unix, surviving descendants in the child's process group may
            // still be running even after the leader has exited; only signal
            // the process group (never fall back to kill(pid) on a reaped PID).
            #[cfg(unix)]
            signal_pgid_only(pid, true);
            return;
        }
        signal_group(pid, false);
        let grace_secs = if self.ctx.kill_grace_seconds.is_finite() {
            self.ctx.kill_grace_seconds.clamp(0.05, 60.0)
        } else {
            5.0
        };
        let grace = Duration::from_secs_f64(grace_secs);
        let sid = session.id.clone();
        let _ = std::thread::Builder::new()
            .name(format!("lf-agents-kill-{sid}"))
            .spawn(move || {
                let deadline = Instant::now() + grace;
                while Instant::now() < deadline {
                    if exited.load(Ordering::Acquire) {
                        #[cfg(unix)]
                        signal_pgid_only(pid, true);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                #[cfg(unix)]
                if exited.load(Ordering::Acquire) {
                    signal_pgid_only(pid, true);
                } else {
                    signal_group(pid, true);
                }
                #[cfg(not(unix))]
                if !exited.load(Ordering::Acquire) {
                    signal_group(pid, true);
                }
            });
    }

    fn cancel(
        &self,
        _config: &Config,
        session: &AgentSession,
        sink: Arc<dyn EventSink>,
    ) -> Result<(), ProviderError> {
        self.stop(session);
        sink.finish("cancelled", "", None);
        Ok(())
    }

    fn close(&self) {
        let entries: Vec<(u32, Arc<AtomicBool>, Arc<AtomicBool>)> = {
            let procs = self.procs.lock().unwrap_or_else(|p| p.into_inner());
            procs
                .values()
                .map(|p| (p.pid, p.exited.clone(), p.stopped.clone()))
                .collect()
        };
        for (pid, exited, stopped) in entries {
            stopped.store(true, Ordering::Release);
            #[cfg(unix)]
            if exited.load(Ordering::Acquire) {
                signal_pgid_only(pid, true);
            } else {
                signal_group(pid, true);
            }
            #[cfg(not(unix))]
            if !exited.load(Ordering::Acquire) {
                signal_group(pid, true);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn read_claude_process(
    session_id: String,
    prompt: String,
    mut child: Child,
    #[cfg_attr(not(unix), allow(unused_variables))] pid: u32,
    exited: Arc<AtomicBool>,
    #[cfg_attr(not(unix), allow(unused_variables))] stopped: Arc<AtomicBool>,
    procs: Arc<Mutex<HashMap<String, RunningProc>>>,
    sink: Arc<dyn EventSink>,
    streaming: bool,
) {
    let stderr_lines = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
        MAX_STDERR_LINES,
    )));
    let err_done = child.stderr.take().and_then(|stderr| {
        let stderr_lines = stderr_lines.clone();
        let err_sink = sink.clone();
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        std::thread::Builder::new()
            .name(format!("lf-agents-claude-err-{session_id}"))
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    {
                        let mut buf = stderr_lines.lock().unwrap_or_else(|p| p.into_inner());
                        if buf.len() >= MAX_STDERR_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(line.clone());
                    }
                    if streaming {
                        err_sink.output("stderr", &line);
                    }
                    line.clear();
                }
                let _ = tx.send(());
            })
            .ok()
            .map(|_| rx)
    });

    // Write prompt bytes on a dedicated thread while draining stdout/stderr
    // concurrently so large prompts (up to 20k chars / ~80 KiB) cannot deadlock
    // on full OS pipe buffers.
    let stdin_done = child.stdin.take().and_then(|mut stdin| {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        std::thread::Builder::new()
            .name(format!("lf-agents-claude-in-{session_id}"))
            .spawn(move || {
                let _ = stdin.write_all(prompt.as_bytes());
                let _ = stdin.flush();
                drop(stdin);
                let _ = tx.send(());
            })
            .ok()
            .map(|_| rx)
    });

    let mut lines: VecDeque<String> = VecDeque::with_capacity(MAX_STDOUT_LINES.min(256));
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if lines.len() >= MAX_STDOUT_LINES {
                lines.pop_front();
            }
            lines.push_back(line.clone());
            if streaming {
                handle_stream_line(&line, sink.as_ref());
            }
            line.clear();
        }
    }

    let returncode = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    exited.store(true, Ordering::Release);
    #[cfg(unix)]
    if stopped.load(Ordering::Acquire) {
        signal_pgid_only(pid, true);
    }
    // Bounded drain: if a detached grandchild inherited stderr or stdin, never
    // block session completion indefinitely after the main process has exited.
    if let Some(rx) = err_done {
        let _ = rx.recv_timeout(POST_EXIT_DRAIN_TIMEOUT);
    }
    if let Some(rx) = stdin_done {
        let _ = rx.recv_timeout(POST_EXIT_DRAIN_TIMEOUT);
    }
    {
        let mut map = procs.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(&session_id);
    }
    drop(child);
    let stderr = {
        let buf = stderr_lines.lock().unwrap_or_else(|p| p.into_inner());
        buf.iter().cloned().collect::<String>()
    };
    finish_claude(&lines, &stderr, returncode, sink.as_ref(), streaming);
}

fn handle_stream_line(line: &str, sink: &dyn EventSink) {
    let stripped = line.trim();
    if stripped.is_empty() {
        return;
    }
    let Ok(val) = serde_json::from_str::<Value>(stripped) else {
        sink.output("system", stripped);
        return;
    };
    if !val.is_object() {
        return;
    }
    if val.get("type").and_then(Value::as_str) == Some("system") {
        if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
            if !sid.is_empty() {
                sink.external(sid, "");
            }
        }
    }
    if val.get("type").and_then(Value::as_str) == Some("assistant") {
        let text = assistant_text(&val);
        if !text.is_empty() {
            sink.output("agent", &text);
        }
    }
}

fn finish_claude(
    lines: &VecDeque<String>,
    stderr: &str,
    returncode: i32,
    sink: &dyn EventSink,
    streaming: bool,
) {
    let Some(result) = result_object(lines) else {
        let code = if returncode != 0 {
            "exit_nonzero"
        } else {
            "bad_output"
        };
        let what = if returncode != 0 {
            format!("claude exited {returncode}")
        } else {
            "unreadable claude output".to_string()
        };
        sink.finish(
            "failed",
            "",
            Some(SessionError {
                code: code.to_string(),
                message: format!("{what}: {}", last_line(stderr)),
            }),
        );
        return;
    };
    if let Some(sid) = result.get("session_id").and_then(Value::as_str) {
        if !sid.is_empty() {
            sink.external(sid, "");
        }
    }
    let cost_usd = result
        .get("total_cost_usd")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_f64);
    let duration_ms = result
        .get("duration_ms")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    let turns = result
        .get("num_turns")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    sink.usage(cost_usd, duration_ms, turns);

    let text = result
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !streaming && !text.is_empty() {
        sink.output("agent", &text);
    }
    let is_error = result
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_error {
        let msg_src = if !text.is_empty() {
            text.as_str()
        } else {
            stderr
        };
        sink.finish(
            "failed",
            &text,
            Some(SessionError {
                code: "exit_nonzero".to_string(),
                message: last_line(msg_src),
            }),
        );
    } else if returncode != 0 {
        sink.finish(
            "failed",
            &text,
            Some(SessionError {
                code: "exit_nonzero".to_string(),
                message: format!("claude exited {returncode}: {}", last_line(stderr)),
            }),
        );
    } else {
        sink.finish("completed", &text, None);
    }
}

#[cfg(unix)]
fn signal_pgid_only(pid: u32, kill: bool) {
    let sig = if kill { libc::SIGKILL } else { libc::SIGTERM };
    let pgid = pid as libc::pid_t;
    // SAFETY: sending SIGTERM/SIGKILL strictly to the child's process group.
    // Never fall back to kill(pid) after the leader may have been reaped.
    let _ = unsafe { libc::killpg(pgid, sig) };
}

fn signal_group(pid: u32, kill: bool) {
    #[cfg(unix)]
    {
        let sig = if kill { libc::SIGKILL } else { libc::SIGTERM };
        let pgid = pid as libc::pid_t;
        // SAFETY: sending SIGTERM/SIGKILL to a process group we spawned.
        let rc = unsafe { libc::killpg(pgid, sig) };
        if rc != 0 {
            let _ = unsafe { libc::kill(pgid, sig) };
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        if !kill {
            // Best-effort graceful Ctrl-Break to the child's process group
            // (matching Python `proc.send_signal(signal.CTRL_BREAK_EVENT)`).
            // SAFETY: pid belongs to a child spawned with CREATE_NEW_PROCESS_GROUP.
            let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
            if ok != 0 {
                return;
            }
        }
        // SAFETY: Opening and terminating a child process we spawned; `child`
        // remains owned by `read_claude_process` until after removal from
        // `procs`, preventing PID reuse while termination runs.
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if !handle.is_null() {
            unsafe {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, kill);
    }
}
