//! Persistence for agent sessions, event logs, hot-command rules, and HTTP profiles.
//! Port of `localflow/agents/store.py`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{Map, Value};

use crate::models::{
    allowed_predecessors, is_terminal, transition_allowed, utc_now, AgentError, AgentEvent,
    AgentSession, Counts, SessionError, Usage, MAX_EVENT_TEXT, TERMINAL_STATES,
};

pub const STORE_VERSION: u32 = 1;
pub const EVENT_RESERVE_BYTES: usize = 32 * 1024;
pub const MAX_TOMBSTONES: usize = 1000;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static PATH_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static OWNER_LOCKS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub fn agents_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("LOCALFLOW_AGENTS_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    lf_core::home::localflow_dir().join("agents")
}

fn ensure_dir(path: &Path) {
    let _ = fs::create_dir_all(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

fn set_file_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn canonical_lock_key(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    // Walk up to the deepest existing ancestor and canonicalize it, then
    // re-join the remaining components so symlinks (e.g. macOS `/var` ->
    // `/private/var`) produce the same key before and after `.lock` creation
    // without eagerly creating directories on disk.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return abs;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return abs;
        };
        cur = parent;
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    base
}

fn path_lock(path: &Path) -> Arc<Mutex<()>> {
    let key = canonical_lock_key(path);
    let mut map = PATH_LOCKS.lock().unwrap_or_else(|p| p.into_inner());
    map.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(key, Arc::downgrade(&lock));
    lock
}

/// Exclusive non-blocking lock guarding a single active `AgentManager` owner
/// per `agents_dir` (both cross-process via OS file locks and in-process).
pub struct OwnerLock {
    key: PathBuf,
    file: File,
}

impl OwnerLock {
    pub fn try_acquire(path: &Path) -> Option<Self> {
        if let Some(parent) = path.parent() {
            ensure_dir(parent);
        }
        let key = canonical_lock_key(path);
        {
            let mut held = OWNER_LOCKS.lock().unwrap_or_else(|p| p.into_inner());
            if !held.insert(key.clone()) {
                return None;
            }
        }
        let mut opts = OpenOptions::new();
        opts.read(true).append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = match opts.open(path) {
            Ok(f) => f,
            Err(_) => {
                OWNER_LOCKS
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&key);
                return None;
            }
        };
        if file.try_lock().is_err() {
            OWNER_LOCKS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
            return None;
        }
        Some(Self { key, file })
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        OWNER_LOCKS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.key);
    }
}

fn sibling_with_suffix(path: &Path, extra: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(extra);
    path.with_file_name(name)
}

fn file_signature(path: &Path) -> Option<(i128, u64)> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((
            meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
            meta.size(),
        ))
    }
    #[cfg(not(unix))]
    {
        let modified = meta.modified().ok()?;
        let ns = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        Some((ns, meta.len()))
    }
}

fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..10 {
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 9 => {
                    std::thread::sleep(std::time::Duration::from_millis(5 * (attempt as u64 + 1)));
                }
                Err(e) => return Err(e),
            }
        }
        fs::rename(src, dst)
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

struct LockGuard<'a> {
    _mem: MutexGuard<'a, ()>,
    file: Option<File>,
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

/// One JSON document guarded by a per-path thread lock and a sidecar file lock.
#[derive(Clone)]
pub struct LockedJsonFile {
    pub path: PathBuf,
    lock_path: PathBuf,
    mem_lock: Arc<Mutex<()>>,
}

impl LockedJsonFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let lock_path = sibling_with_suffix(&path, ".lock");
        let mem_lock = path_lock(&lock_path);
        Self {
            path,
            lock_path,
            mem_lock,
        }
    }

    fn exclusive(&self) -> LockGuard<'_> {
        let mem = self.mem_lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = self.path.parent() {
            ensure_dir(parent);
        }
        let mut opts = OpenOptions::new();
        opts.read(true).append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = match opts.open(&self.lock_path) {
            Ok(f) => match f.lock() {
                Ok(()) => Some(f),
                Err(err) => {
                    log::warn!(
                        "agents lock unavailable, proceeding unlocked: {} ({err})",
                        self.lock_path.display()
                    );
                    None
                }
            },
            Err(err) => {
                log::warn!(
                    "agents lock unavailable, proceeding unlocked: {} ({err})",
                    self.lock_path.display()
                );
                None
            }
        };
        LockGuard { _mem: mem, file }
    }

    pub fn read_value(&self) -> Option<Value> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => {
                log::warn!(
                    "agents file unreadable; treating as empty: {} ({err})",
                    self.path.display()
                );
                return None;
            }
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(val) => Some(val),
            Err(err) => {
                log::warn!(
                    "agents file unreadable; treating as empty: {} ({err})",
                    self.path.display()
                );
                None
            }
        }
    }

    pub fn write_value(&self, data: &Value) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            ensure_dir(parent);
        }
        let count = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = sibling_with_suffix(&self.path, &format!(".{}.{count}.tmp", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut file = opts.open(&tmp)?;
            let serialized = serde_json::to_string_pretty(data)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            file.write_all(serialized.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            replace_file(&tmp, &self.path)?;
            set_file_0600(&self.path);
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }

    pub fn signature(&self) -> Option<(i128, u64)> {
        file_signature(&self.path)
    }
}

pub fn encode_cursor(created_at: &str, session_id: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("{created_at}|{session_id}").as_bytes())
}

pub fn decode_cursor(cursor: &str) -> Result<(String, String), AgentError> {
    let trimmed = cursor.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed.as_bytes())
        .map_err(|_| AgentError::Validation("before is not a valid cursor".into()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| AgentError::Validation("before is not a valid cursor".into()))?;
    let (created_at, session_id) = text
        .split_once('|')
        .ok_or_else(|| AgentError::Validation("before is not a valid cursor".into()))?;
    Ok((created_at.to_string(), session_id.to_string()))
}

#[derive(Default)]
pub struct SessionPatch {
    pub external_id: Option<String>,
    pub external_url: Option<String>,
    pub result_text: Option<String>,
    pub result_truncated: Option<bool>,
    pub error: Option<Option<SessionError>>,
    pub usage: Option<Option<Usage>>,
    pub cancel_requested: Option<bool>,
    pub internal: Option<Map<String, Value>>,
}

#[derive(Debug, Clone)]
pub struct ChangesSnapshot {
    pub revision: u64,
    pub sessions: Vec<AgentSession>,
    pub deleted: Vec<String>,
    pub reset: bool,
}

struct StoreInner {
    loaded: bool,
    /// Ordered insertion-preserving list of session ids + map for fast lookup.
    order: Vec<String>,
    sessions: HashMap<String, AgentSession>,
    revision: u64,
    tombstones: Vec<(u64, String)>,
    floor: u64,
    log_bytes: HashMap<String, usize>,
    top_extra: Map<String, Value>,
}

/// `sessions.json` index plus `events/<id>.jsonl` append-only logs.
pub struct AgentSessionStore {
    pub root: PathBuf,
    pub events_dir: PathBuf,
    file: LockedJsonFile,
    inner: Mutex<StoreInner>,
}

impl AgentSessionStore {
    pub fn new(root: PathBuf) -> Self {
        let events_dir = root.join("events");
        let file = LockedJsonFile::new(root.join("sessions.json"));
        Self {
            root,
            events_dir,
            file,
            inner: Mutex::new(StoreInner {
                loaded: false,
                order: Vec::new(),
                sessions: HashMap::new(),
                revision: 0,
                tombstones: Vec::new(),
                floor: 0,
                log_bytes: HashMap::new(),
                top_extra: Map::new(),
            }),
        }
    }

    fn ensure_loaded_locked(&self, inner: &mut StoreInner) {
        if !inner.loaded {
            self.load_into_locked(inner);
        }
    }

    fn load_into_locked(&self, inner: &mut StoreInner) {
        if !self.file.path.exists() {
            inner.loaded = true;
            inner.order.clear();
            inner.sessions.clear();
            inner.revision = 0;
            inner.floor = 0;
            inner.tombstones.clear();
            inner.log_bytes.clear();
            inner.top_extra.clear();
            return;
        }
        let _guard = self.file.exclusive();
        let data = self.file.read_value();
        let mut sessions = HashMap::new();
        let mut order = Vec::new();
        let mut revision = 0u64;
        let mut top_extra = Map::new();
        if let Some(obj) = data.as_ref().and_then(Value::as_object) {
            if let Some(rev) = obj.get("revision").and_then(Value::as_u64) {
                revision = rev;
            }
            for (k, v) in obj {
                if !matches!(k.as_str(), "version" | "revision" | "sessions") {
                    top_extra.insert(k.clone(), v.clone());
                }
            }
            if let Some(arr) = obj.get("sessions").and_then(Value::as_array) {
                for item in arr {
                    if let Ok(mut session) = serde_json::from_value::<AgentSession>(item.clone()) {
                        if session.id.is_empty() {
                            continue;
                        }
                        let tail = self.tail_seq(&session.id);
                        if tail > session.last_seq {
                            session.last_seq = tail;
                        }
                        if !sessions.contains_key(&session.id) {
                            order.push(session.id.clone());
                        }
                        sessions.insert(session.id.clone(), session);
                    }
                }
            }
        }
        inner.loaded = true;
        inner.order = order;
        inner.sessions = sessions;
        inner.revision = revision;
        inner.floor = revision;
        inner.tombstones.clear();
        inner.log_bytes.clear();
        inner.top_extra = top_extra;
    }

    pub fn reload(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.load_into_locked(&mut inner);
    }

    fn event_path(&self, session_id: &str) -> PathBuf {
        self.events_dir.join(format!("{session_id}.jsonl"))
    }

    fn tail_seq(&self, session_id: &str) -> u64 {
        let path = self.event_path(session_id);
        let Ok(mut file) = File::open(path) else {
            return 0;
        };
        let Ok(size) = file.seek(SeekFrom::End(0)) else {
            return 0;
        };
        let start = size.saturating_sub(65536);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return 0;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return 0;
        }
        let text = String::from_utf8_lossy(&buf);
        for line in text.lines().rev() {
            if let Ok(val) = serde_json::from_str::<Value>(line) {
                if let Some(seq) = val.get("seq").and_then(Value::as_u64) {
                    return seq;
                }
            }
        }
        0
    }

    fn persist_locked(&self, inner: &StoreInner) -> Result<(), AgentError> {
        let _guard = self.file.exclusive();
        let records: Vec<Value> = inner
            .order
            .iter()
            .filter_map(|id| inner.sessions.get(id))
            .filter_map(|s| serde_json::to_value(s).ok())
            .collect();
        let mut obj = Map::new();
        obj.insert("version".into(), Value::from(STORE_VERSION));
        obj.insert("revision".into(), Value::from(inner.revision));
        obj.insert("sessions".into(), Value::Array(records));
        for (k, v) in &inner.top_extra {
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
        self.file.write_value(&Value::Object(obj)).map_err(|err| {
            log::error!("could not persist agent sessions: {err}");
            AgentError::Internal(format!("could not persist agent sessions: {err}"))
        })
    }

    fn bump_locked(inner: &mut StoreInner, session_id: &str) {
        inner.revision += 1;
        let rev = inner.revision;
        if let Some(session) = inner.sessions.get_mut(session_id) {
            session.revision = rev;
            session.updated_at = utc_now();
        }
    }

    pub fn revision(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner.revision
    }

    pub fn create(&self, mut session: AgentSession) -> Result<AgentSession, AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        if let Some(existing) = inner.sessions.get(&session.id) {
            return Err(AgentError::session_conflict(
                &session.id,
                &existing.state,
                &[],
            ));
        }
        let prev_revision = inner.revision;
        if session.created_at.is_empty() {
            session.created_at = utc_now();
        }
        session.state = "queued".to_string();
        inner.revision += 1;
        session.revision = inner.revision;
        session.updated_at = utc_now();
        let id = session.id.clone();
        inner.order.push(id.clone());
        inner.sessions.insert(id.clone(), session);
        self.append_locked(
            &mut inner,
            &id,
            "state",
            "system",
            "",
            Some("queued"),
            Map::new(),
            None,
        );
        if let Err(err) = self.persist_locked(&inner) {
            inner.sessions.remove(&id);
            inner.order.retain(|item| item != &id);
            inner.log_bytes.remove(&id);
            inner.revision = prev_revision;
            let _ = fs::remove_file(self.event_path(&id));
            return Err(err);
        }
        Ok(inner.sessions.get(&id).cloned().expect("just inserted"))
    }

    pub fn get(&self, session_id: &str) -> Option<AgentSession> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner.sessions.get(session_id).cloned()
    }

    pub fn require(&self, session_id: &str) -> Result<AgentSession, AgentError> {
        self.get(session_id)
            .ok_or_else(|| AgentError::NotFound(format!("no agent session {session_id}")))
    }

    pub fn list(&self) -> Vec<AgentSession> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner
            .order
            .iter()
            .filter_map(|id| inner.sessions.get(id).cloned())
            .collect()
    }

    pub fn counts(&self) -> Counts {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let mut active = 0;
        let mut queued = 0;
        let mut terminal = 0;
        for session in inner.sessions.values() {
            if is_terminal(&session.state) {
                terminal += 1;
            } else if session.state == "queued" {
                queued += 1;
            } else {
                active += 1;
            }
        }
        Counts {
            active,
            queued,
            terminal,
        }
    }

    pub fn transition(
        &self,
        session_id: &str,
        to: &str,
        expect: Option<&[&str]>,
        event_data: Map<String, Value>,
        patch: SessionPatch,
    ) -> Result<AgentSession, AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let prev_session = inner
            .sessions
            .get(session_id)
            .ok_or_else(|| AgentError::NotFound(format!("no agent session {session_id}")))?
            .clone();
        let current = prev_session.state.clone();
        if let Some(expected) = expect {
            if !expected.contains(&current.as_str()) {
                return Err(AgentError::session_conflict(session_id, current, expected));
            }
        }
        if !transition_allowed(&current, to) {
            let allowed = allowed_predecessors(to);
            return Err(AgentError::SessionConflict {
                session_id: session_id.to_string(),
                current,
                expected: allowed,
            });
        }
        let prev_revision = inner.revision;
        {
            let session = inner.sessions.get_mut(session_id).expect("checked");
            apply_patch(session, patch);
            session.state = to.to_string();
            let now = utc_now();
            if to == "starting" && session.started_at.is_none() {
                session.started_at = Some(now.clone());
            }
            if is_terminal(to) {
                session.finished_at = Some(now);
            }
        }
        Self::bump_locked(&mut inner, session_id);
        self.append_locked(
            &mut inner,
            session_id,
            "state",
            "system",
            "",
            Some(to),
            event_data,
            None,
        );
        if is_terminal(to) {
            self.fsync_events(session_id);
        }
        if let Err(err) = self.persist_locked(&inner) {
            inner.sessions.insert(session_id.to_string(), prev_session);
            inner.revision = prev_revision;
            return Err(err);
        }
        Ok(inner
            .sessions
            .get(session_id)
            .cloned()
            .expect("still present"))
    }

    pub fn update(
        &self,
        session_id: &str,
        patch: SessionPatch,
    ) -> Result<AgentSession, AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let prev_session = inner
            .sessions
            .get(session_id)
            .ok_or_else(|| AgentError::NotFound(format!("no agent session {session_id}")))?
            .clone();
        let prev_revision = inner.revision;
        {
            let session = inner.sessions.get_mut(session_id).expect("checked");
            apply_patch(session, patch);
        }
        Self::bump_locked(&mut inner, session_id);
        if let Err(err) = self.persist_locked(&inner) {
            inner.sessions.insert(session_id.to_string(), prev_session);
            inner.revision = prev_revision;
            return Err(err);
        }
        Ok(inner
            .sessions
            .get(session_id)
            .cloned()
            .expect("still present"))
    }

    pub fn delete(&self, session_id: &str, require_terminal: bool) -> Result<bool, AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let Some(session) = inner.sessions.get(session_id) else {
            return Ok(false);
        };
        if require_terminal && !is_terminal(&session.state) {
            return Err(AgentError::session_conflict(
                session_id,
                session.state.clone(),
                TERMINAL_STATES,
            ));
        }
        let prev_session = session.clone();
        let prev_order = inner.order.clone();
        let prev_revision = inner.revision;
        let prev_tombstones = inner.tombstones.clone();
        let prev_floor = inner.floor;
        let prev_log_bytes = inner.log_bytes.get(session_id).copied();

        inner.sessions.remove(session_id);
        inner.order.retain(|id| id != session_id);
        inner.revision += 1;
        let rev = inner.revision;
        inner.tombstones.push((rev, session_id.to_string()));
        if inner.tombstones.len() > MAX_TOMBSTONES {
            let excess = inner.tombstones.len() - MAX_TOMBSTONES;
            let dropped_last_rev = inner.tombstones[excess - 1].0;
            inner.floor = inner.floor.max(dropped_last_rev);
            inner.tombstones.drain(..excess);
        }
        inner.log_bytes.remove(session_id);
        // Persist updated sessions.json BEFORE unlinking events/<id>.jsonl so
        // a persistence failure never leaves a session without its event log.
        if let Err(err) = self.persist_locked(&inner) {
            inner.sessions.insert(session_id.to_string(), prev_session);
            inner.order = prev_order;
            inner.revision = prev_revision;
            inner.tombstones = prev_tombstones;
            inner.floor = prev_floor;
            if let Some(bytes) = prev_log_bytes {
                inner.log_bytes.insert(session_id.to_string(), bytes);
            }
            return Err(err);
        }
        let _ = fs::remove_file(self.event_path(session_id));
        Ok(true)
    }

    pub fn prune(&self, max_sessions: usize) -> Vec<String> {
        let victims: Vec<String> = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            self.ensure_loaded_locked(&mut inner);
            if inner.sessions.len() <= max_sessions {
                return Vec::new();
            }
            let excess = inner.sessions.len() - max_sessions;
            inner
                .order
                .iter()
                .filter(|id| {
                    inner
                        .sessions
                        .get(*id)
                        .is_some_and(|s| is_terminal(&s.state))
                })
                .take(excess)
                .cloned()
                .collect()
        };
        let mut removed = Vec::new();
        for sid in victims {
            if matches!(self.delete(&sid, true), Ok(true)) {
                removed.push(sid);
            }
        }
        removed
    }

    pub fn changes(&self, since: u64) -> ChangesSnapshot {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let reset = since < inner.floor || since > inner.revision;
        let sessions = if reset {
            Vec::new()
        } else {
            inner
                .order
                .iter()
                .filter_map(|id| inner.sessions.get(id))
                .filter(|s| s.revision > since)
                .cloned()
                .collect()
        };
        let deleted = if reset {
            Vec::new()
        } else {
            inner
                .tombstones
                .iter()
                .filter(|(rev, _)| *rev > since)
                .map(|(_, sid)| sid.clone())
                .collect()
        };
        ChangesSnapshot {
            revision: inner.revision,
            sessions,
            deleted,
            reset,
        }
    }

    // -- events ---------------------------------------------------------------

    fn fsync_events(&self, session_id: &str) {
        // Open with write access so `sync_all()` (`FlushFileBuffers`) succeeds on Windows.
        if let Ok(file) = OpenOptions::new()
            .write(true)
            .open(self.event_path(session_id))
        {
            let _ = file.sync_all();
        }
    }

    fn log_size_locked(&self, inner: &mut StoreInner, session_id: &str) -> usize {
        if let Some(&size) = inner.log_bytes.get(session_id) {
            return size;
        }
        let size = fs::metadata(self.event_path(session_id))
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        inner.log_bytes.insert(session_id.to_string(), size);
        size
    }

    fn write_event_line_locked(
        &self,
        inner: &mut StoreInner,
        session_id: &str,
        event: &AgentEvent,
    ) {
        ensure_dir(&self.root);
        ensure_dir(&self.events_dir);
        let Ok(mut line) = serde_json::to_string(&event.to_value()) else {
            return;
        };
        line.push('\n');
        let bytes = line.as_bytes();
        let mut opts = OpenOptions::new();
        opts.write(true).append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let path = self.event_path(session_id);
        if let Ok(mut file) = opts.open(&path) {
            let _ = file.write_all(bytes);
        }
        let prev = self.log_size_locked(inner, session_id);
        inner
            .log_bytes
            .insert(session_id.to_string(), prev + bytes.len());
    }

    #[allow(clippy::too_many_arguments)]
    fn append_locked(
        &self,
        inner: &mut StoreInner,
        session_id: &str,
        event_type: &str,
        stream: &str,
        text: &str,
        state: Option<&str>,
        data: Map<String, Value>,
        limit_bytes: Option<usize>,
    ) -> Option<AgentEvent> {
        if let Some(limit) = limit_bytes {
            let size = self.log_size_locked(inner, session_id);
            let estimate = text.len() + 200;
            if event_type == "output" {
                let already_truncated = inner
                    .sessions
                    .get(session_id)
                    .and_then(|s| s.internal.get("log_truncated"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if already_truncated {
                    return None;
                }
                if size + estimate > limit {
                    let marker = {
                        let session = inner.sessions.get_mut(session_id)?;
                        session
                            .internal
                            .insert("log_truncated".into(), Value::Bool(true));
                        session.last_seq += 1;
                        let mut marker_data = Map::new();
                        marker_data.insert("limit_kb".into(), Value::from((limit / 1024) as u64));
                        AgentEvent {
                            seq: session.last_seq,
                            ts: utc_now(),
                            event_type: "truncated".to_string(),
                            stream: "system".to_string(),
                            text: "output limit reached; later output dropped".to_string(),
                            state: None,
                            data: marker_data,
                        }
                    };
                    self.write_event_line_locked(inner, session_id, &marker);
                    return None;
                }
            } else if event_type != "state" && size + estimate > limit + EVENT_RESERVE_BYTES {
                return None;
            }
        }
        let event = {
            let session = inner.sessions.get_mut(session_id)?;
            session.last_seq += 1;
            AgentEvent {
                seq: session.last_seq,
                ts: utc_now(),
                event_type: event_type.to_string(),
                stream: stream.to_string(),
                text: text.to_string(),
                state: state.map(String::from),
                data,
            }
        };
        self.write_event_line_locked(inner, session_id, &event);
        Some(event)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_event(
        &self,
        session_id: &str,
        event_type: &str,
        stream: &str,
        text: &str,
        state: Option<&str>,
        data: Map<String, Value>,
        limit_bytes: Option<usize>,
    ) -> Result<Option<AgentEvent>, AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_loaded_locked(&mut inner);
        if !inner.sessions.contains_key(session_id) {
            return Err(AgentError::NotFound(format!(
                "no agent session {session_id}"
            )));
        }
        let chunks = split_char_chunks(text, MAX_EVENT_TEXT);
        let mut last = None;
        for chunk in chunks {
            let event = self.append_locked(
                &mut inner,
                session_id,
                event_type,
                stream,
                &chunk,
                state,
                data.clone(),
                limit_bytes,
            );
            if event.is_none() && event_type == "output" {
                break;
            }
            if event.is_some() {
                last = event;
            }
        }
        let should_persist = inner.sessions.get_mut(session_id).is_some_and(|session| {
            let truncated = session
                .internal
                .get("log_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let saved = session
                .internal
                .get("log_truncated_saved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if truncated && !saved {
                session
                    .internal
                    .insert("log_truncated_saved".into(), Value::Bool(true));
                true
            } else {
                false
            }
        });
        if should_persist {
            self.persist_locked(&inner)?;
        }
        Ok(last)
    }

    pub fn events(&self, session_id: &str, after: u64, limit: usize) -> Vec<AgentEvent> {
        let content = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            self.ensure_loaded_locked(&mut inner);
            match fs::read_to_string(self.event_path(session_id)) {
                Ok(c) => c,
                Err(_) => return Vec::new(),
            }
        };
        let mut out = Vec::new();
        for line in content.lines() {
            let Ok(val) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            let seq = obj.get("seq").and_then(Value::as_u64).unwrap_or(0);
            if seq <= after {
                continue;
            }
            let event = AgentEvent {
                seq,
                ts: obj
                    .get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                event_type: obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                stream: obj
                    .get("stream")
                    .and_then(Value::as_str)
                    .unwrap_or("system")
                    .to_string(),
                text: obj
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                state: obj.get("state").and_then(Value::as_str).map(String::from),
                data: obj
                    .get("data")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            };
            out.push(event);
            if out.len() >= limit {
                break;
            }
        }
        out
    }
}

fn split_char_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        current.push(ch);
        count += 1;
        if count == max_chars {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn apply_patch(session: &mut AgentSession, patch: SessionPatch) {
    if let Some(v) = patch.external_id {
        session.external_id = v;
    }
    if let Some(v) = patch.external_url {
        session.external_url = v;
    }
    if let Some(v) = patch.result_text {
        session.result_text = v;
    }
    if let Some(v) = patch.result_truncated {
        session.result_truncated = v;
    }
    if let Some(v) = patch.error {
        session.error = v;
    }
    if let Some(v) = patch.usage {
        session.usage = v;
    }
    if let Some(v) = patch.cancel_requested {
        session.cancel_requested = v;
    }
    if let Some(map) = patch.internal {
        for (k, v) in map {
            session.internal.insert(k, v);
        }
    }
}

pub type FileSignature = (i128, u64);
pub type ListSnapshot = (Option<FileSignature>, Vec<Map<String, Value>>);
type ListCache = (FileSignature, Vec<Map<String, Value>>);

/// Cached JSON list store shared between processes (`hot_commands.json` / `http_providers.json`).
pub struct JsonListStore {
    pub file: LockedJsonFile,
    cache: Mutex<Option<ListCache>>,
}

impl JsonListStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            file: LockedJsonFile::new(path),
            cache: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.file.path
    }

    pub fn signature(&self) -> Option<FileSignature> {
        self.file.signature()
    }

    /// Atomically snapshot the file's `(mtime_ns, size)` signature together
    /// with its parsed JSON entries under the same lock so a concurrent edit
    /// cannot cache stale entries under a newer signature.
    pub fn load_with_signature(&self) -> ListSnapshot {
        let Some(sig) = self.file.signature() else {
            *self.cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
            return (None, Vec::new());
        };
        if let Some((cached_sig, entries)) = &*self.cache.lock().unwrap_or_else(|p| p.into_inner())
        {
            if *cached_sig == sig {
                return (Some(sig), entries.clone());
            }
        }
        let (locked_sig, entries) = {
            let _guard = self.file.exclusive();
            let locked_sig = self.file.signature();
            let entries = self.read_entries_locked();
            (locked_sig, entries)
        };
        *self.cache.lock().unwrap_or_else(|p| p.into_inner()) =
            locked_sig.map(|s| (s, entries.clone()));
        (locked_sig, entries)
    }

    pub fn list(&self) -> Vec<Map<String, Value>> {
        self.load_with_signature().1
    }

    pub fn get(&self, id: &str) -> Option<Map<String, Value>> {
        self.list()
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
    }

    pub fn mutate<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&mut Vec<Map<String, Value>>) -> Result<T, E>,
        E: From<AgentError>,
    {
        let result = {
            let _guard = self.file.exclusive();
            let mut entries = self.read_entries_locked();
            let result = f(&mut entries)?;
            let array = Value::Array(entries.into_iter().map(Value::Object).collect());
            self.file
                .write_value(&array)
                .map_err(|e| E::from(AgentError::Internal(format!("write failed: {e}"))))?;
            result
        };
        *self.cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
        Ok(result)
    }

    fn read_entries_locked(&self) -> Vec<Map<String, Value>> {
        match self.file.read_value() {
            Some(Value::Array(items)) => items
                .into_iter()
                .filter_map(|v| match v {
                    Value::Object(map) => Some(map),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

pub type HotCommandStore = JsonListStore;
pub type HttpProfileStore = JsonListStore;
