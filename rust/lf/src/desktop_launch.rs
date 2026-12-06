//! Port of `localflow/desktop_launch.py` (the `lf --gpui` launcher) for
//! `lf-rs hub`. Selection: `--gpui`/`--legacy`, then `LOCALFLOW_RUNTIME=python`
//! (legacy; any other value is ignored), then `LOCALFLOW_UI`, then
//! [`DEFAULT_UI`] (GPUI). A GPUI selection opens only an absolute
//! `LOCALFLOW_DESKTOP_BIN` or the package `scripts/install_gpui_preview.sh`
//! owns (Linux), the `LocalFlow Preview` folder unzipped into
//! `%LOCALAPPDATA%\Programs\` (Windows), or on macOS the default app
//! `install.sh` installs at `~/Applications/LocalFlow.app` (a candidate only
//! when its `CFBundleExecutable` is `lf-desktop`), else a legacy
//! `~/Applications/LocalFlow Preview.app`, after a bounded `--help` probe, and only once LocalFlow is set up
//! (the active config has `lf_core::config::configuration_marker`), so the
//! preview never opens its own first-run wizard from `hub`; anything wrong
//! prints one notice and
//! opens the legacy window once. When GPUI comes only from the default, an
//! unsupported platform, no candidate at all (no override, nothing at the
//! package root), the Setup page or no active config with the setup marker
//! (no legacy flat fallback) opens
//! the legacy window quietly, as Python does: the default covers configured
//! Hub windows only, so first run stays on the legacy wizard.
//! The macOS default app owns dictation, so when it is the selected candidate
//! ([`Launcher::native_owner`], never with an override) the Setup page and
//! first run open it too, the set-up re-check is skipped, and the request goes
//! to a running app first (`--handoff`, exit 3 when none is open), then
//! through LaunchServices (`open -a <bundle> --args ...`).
//! Notices are byte-identical to Python's. `lf-hub` keeps its own
//! copy of the probe in `lf_ui::desktop_launch` (different messages, no
//! fallback), so the shared constants are checked against it in the tests.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{fail, outln, usage, Io};

pub const UI_ENV: &str = "LOCALFLOW_UI";
/// The launcher only honours `python`.
pub const RUNTIME_ENV: &str = "LOCALFLOW_RUNTIME";
pub const BIN_ENV: &str = "LOCALFLOW_DESKTOP_BIN";
pub const SANDBOX_ENV: &str = "LOCALFLOW_SANDBOX";

pub const LINUX_ROOT: [&str; 3] = [".local", "share", "localflow-preview"];
/// Also the `MANIFEST.json` name in the Windows folder.
pub const LINUX_MANIFEST_NAME: &str = "localflow-preview";
/// Under `%LOCALAPPDATA%`.
pub const WINDOWS_ROOT: [&str; 2] = ["Programs", "LocalFlow Preview"];
/// The default macOS app `install.sh` installs; the Python runtime's and the
/// legacy `lf-hub` bundles share the path, so only an `lf-desktop` executable
/// makes it a candidate.
pub const MAC_APP: [&str; 2] = ["Applications", "LocalFlow.app"];
pub const MAC_BUNDLE_ID: &str = "com.cortexrnd.localflow.app";
pub const MAC_EXECUTABLE: &str = "lf-desktop";
/// `= "rust"` in the bundle `install.sh` installs.
pub const MAC_RUNTIME_KEY: &str = "LocalFlowRuntime";
/// A LocalFlow Preview bundle left by an earlier `scripts/install_gpui_preview.sh`.
pub const MAC_PREVIEW_APP: [&str; 2] = ["Applications", "LocalFlow Preview.app"];
pub const MAC_PREVIEW_BUNDLE_ID: &str = "com.cortexrnd.localflow.desktop-preview";
/// The default app's hand-off: only reach an open window, exit
/// [`HANDOFF_NOT_RUNNING`] when none is open.
pub const HANDOFF_FLAG: &str = "--handoff";
pub const HANDOFF_NOT_RUNNING: i32 = 3;
pub const MAC_OPEN: &str = "/usr/bin/open";
pub const LAUNCH_STATUS_MARKER: &str = "EXIT STATUS (launch-status: 1):";

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub const STARTUP_WAIT: Duration = Duration::from_millis(1500);
const MAX_METADATA_BYTES: u64 = 1 << 20;
const MAX_HELP_BYTES: u64 = 64 * 1024;

pub const NOTICE_INVALID_ENV: &str =
    "lf: LOCALFLOW_UI must be gpui or legacy; opening the legacy window.";
pub const NOTICE_PLATFORM: &str =
    "lf: LocalFlow Preview has no package for this platform; opening the legacy window.";
pub const NOTICE_NOT_INSTALLED: &str = "lf: LocalFlow Preview isn't installed \
     (see scripts/install_gpui_preview.sh); opening the legacy window.";
pub const NOTICE_NOT_INSTALLED_WINDOWS: &str = "lf: LocalFlow Preview isn't installed \
     (unzip the LocalFlow Preview folder into %LOCALAPPDATA%\\Programs); \
     opening the legacy window.";
pub const NOTICE_NOT_OWNED: &str = "lf: the LocalFlow Preview install location holds \
     something the preview installer didn't install; opening the legacy window.";
pub const NOTICE_BAD_OVERRIDE: &str = "lf: LOCALFLOW_DESKTOP_BIN must be an absolute path \
     to an executable lf-desktop; opening the legacy window.";
pub const NOTICE_PROBE: &str = "lf: that lf-desktop is too old (update LocalFlow Preview) \
     or isn't LocalFlow Preview; opening the legacy window.";
pub const NOTICE_SPAWN: &str = "lf: couldn't start LocalFlow Preview; opening the legacy window.";
pub const NOTICE_NOT_SET_UP: &str =
    "lf: LocalFlow isn't set up yet (run lf setup); opening the legacy window.";
pub const SANDBOX_REFUSAL: &str = "LOCALFLOW_SANDBOX is set, and `lf` opens LocalFlow Preview \
     only on your real data. Run the preview directly instead: lf-desktop --sandbox \
     (Linux: localflow-preview --sandbox; macOS: open -a \"LocalFlow Preview\" --args \
     --sandbox), or use --legacy.";

// The macOS default app (`~/Applications/LocalFlow.app`) says "LocalFlow".
pub const NOTICE_NOT_INSTALLED_MACOS: &str =
    "lf: LocalFlow isn't installed (see install.sh); opening the legacy window.";
pub const NOTICE_MAIN_NOT_OWNED: &str = "lf: ~/Applications/LocalFlow.app runs lf-desktop \
     but isn't the LocalFlow app install.sh installs; opening the legacy window.";
pub const NOTICE_MAIN_PROBE: &str = "lf: that lf-desktop is too old (update LocalFlow) \
     or isn't LocalFlow; opening the legacy window.";
pub const NOTICE_MAIN_SPAWN: &str = "lf: couldn't start LocalFlow; opening the legacy window.";

pub fn notice_early_exit(code: i32) -> String {
    format!("lf: LocalFlow Preview exited during startup (code {code}); opening the legacy window.")
}

pub fn notice_main_early_exit(code: i32) -> String {
    format!("lf: LocalFlow exited during startup (code {code}); opening the legacy window.")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ui {
    Gpui,
    Legacy,
}

/// Python `DEFAULT_UI` (Scope 4b). Rollback: `Ui::Legacy` here and in Python.
pub const DEFAULT_UI: Ui = Ui::Gpui;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

/// Python `platform_key()`: no preview package outside Linux, macOS and Windows.
pub fn platform_key() -> Option<Platform> {
    if cfg!(target_os = "linux") {
        Some(Platform::Linux)
    } else if cfg!(target_os = "macos") {
        Some(Platform::Macos)
    } else if cfg!(windows) {
        Some(Platform::Windows)
    } else {
        None
    }
}

/// Python `not_installed_notice()`: Windows has no installer script, only the
/// folder; macOS has `install.sh`.
pub fn not_installed_notice(key: Platform) -> &'static str {
    match key {
        Platform::Windows => NOTICE_NOT_INSTALLED_WINDOWS,
        Platform::Macos => NOTICE_NOT_INSTALLED_MACOS,
        Platform::Linux => NOTICE_NOT_INSTALLED,
    }
}

pub fn flag_choice(gpui: bool, legacy: bool) -> Result<Option<Ui>> {
    match (gpui, legacy) {
        (true, true) => usage("--gpui and --legacy can't be used together"),
        (true, false) => Ok(Some(Ui::Gpui)),
        (false, true) => Ok(Some(Ui::Legacy)),
        (false, false) => Ok(None),
    }
}

/// What a launch reads from the outside world; [`Launcher::system`] in production.
pub struct Launcher<'a> {
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    pub platform: Option<Platform>,
    pub home: Option<PathBuf>,
    /// Whether the active config is set up; asked only right before a spawn.
    pub set_up: &'a dyn Fn() -> bool,
    pub probe_timeout: Duration,
    pub startup_wait: Duration,
    /// [`is_configured`] in production; read only for an implicit default.
    pub configured: &'a dyn Fn() -> bool,
    /// [`MAC_OPEN`] in production: LaunchServices for the macOS default app.
    pub mac_open: PathBuf,
}

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Python `desktop_launch.setup_route` for `lf-rs hub` (which has no
/// `--setup`): the Setup page.
pub fn setup_page(page: Option<&str>) -> bool {
    page.is_some_and(|page| crate::pyfmt::py_strip(page) == "Setup")
}

/// Python `desktop_launch.configured`, read-only: the active config file must
/// exist, load, pass `config_from_v2` and carry
/// [`lf_core::config::configuration_marker`] ([`lf_core::config::active_config_set_up`]).
/// There is deliberately no legacy flat fallback (native checks only the
/// active file). The launcher never migrates or writes: a flat file already
/// migrated elsewhere (for example by the Python CLI's own config load) is an
/// active config like any other, while one whose migration was deferred or
/// failed leaves no active file and stays on the legacy window, which handles
/// its migration as before. Missing, unreadable or malformed configs, and an
/// unresolvable home, are not configured. This probe's `localflow.config`
/// warnings are dropped on this thread only ([`crate::quiet_config_log`]),
/// as Python silences that logger; other output is unchanged.
pub fn is_configured() -> bool {
    crate::quiet_config_log(lf_core::config::active_config_set_up)
}

impl Launcher<'static> {
    pub fn system() -> Self {
        Launcher {
            env: &process_env,
            platform: platform_key(),
            home: lf_core::home::python_home().ok(),
            set_up: &lf_core::config::active_config_set_up,
            probe_timeout: PROBE_TIMEOUT,
            startup_wait: STARTUP_WAIT,
            configured: &is_configured,
            mac_open: PathBuf::from(MAC_OPEN),
        }
    }
}

impl Launcher<'_> {
    fn var(&self, name: &str) -> String {
        (self.env)(name)
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Python `_runtime_python`: `LOCALFLOW_RUNTIME` is `python` (any other
    /// value is ignored here).
    fn runtime_python(&self) -> bool {
        crate::pyfmt::py_strip(&self.var(RUNTIME_ENV)).to_lowercase() == "python"
    }

    /// `LOCALAPPDATA` when it's an absolute path, else `<home>/AppData/Local`.
    pub fn local_appdata(&self, home: &Path) -> PathBuf {
        match (self.env)("LOCALAPPDATA").map(PathBuf::from) {
            Some(path) if path.is_absolute() => path,
            _ => home.join("AppData").join("Local"),
        }
    }

    /// Python `_package_root`.
    fn package_root(&self, key: Platform, home: &Path) -> PathBuf {
        match key {
            Platform::Linux => LINUX_ROOT.iter().fold(home.to_path_buf(), |p, s| p.join(s)),
            Platform::Macos => mac_root(home).0,
            Platform::Windows => WINDOWS_ROOT
                .iter()
                .fold(self.local_appdata(home), |p, s| p.join(s)),
        }
    }

    /// (choice, notice): flag, `LOCALFLOW_RUNTIME=python`, `LOCALFLOW_UI`,
    /// then [`DEFAULT_UI`].
    pub fn choose_ui(&self, flag: Option<Ui>) -> (Ui, Option<&'static str>) {
        if let Some(flag) = flag {
            return (flag, None);
        }
        if self.runtime_python() {
            return (Ui::Legacy, None);
        }
        match crate::pyfmt::py_strip(&self.var(UI_ENV))
            .to_lowercase()
            .as_str()
        {
            "" => (DEFAULT_UI, None),
            "legacy" => (Ui::Legacy, None),
            "gpui" => (Ui::Gpui, None),
            _ => (Ui::Legacy, Some(NOTICE_INVALID_ENV)),
        }
    }

    /// Python `implicit_choice`: no flag, no `LOCALFLOW_RUNTIME=python` and a
    /// blank `LOCALFLOW_UI`.
    pub fn implicit_choice(&self, flag: Option<Ui>) -> bool {
        flag.is_none()
            && !self.runtime_python()
            && crate::pyfmt::py_strip(&self.var(UI_ENV)).is_empty()
    }

    /// Python `native_owner`: the selected candidate is the macOS default app
    /// `install.sh` installs, which owns dictation (so the Setup page and first
    /// run may open it). Never with `LOCALFLOW_DESKTOP_BIN`, never off macOS.
    pub fn native_owner(&self) -> bool {
        if self.platform != Some(Platform::Macos)
            || (self.env)(BIN_ENV).is_some_and(|value| !value.is_empty())
        {
            return false;
        }
        self.home
            .as_deref()
            .filter(|home| home.is_absolute())
            .is_some_and(|home| {
                // The same checks the launch uses (a real directory, our
                // bundle, an executable lf-desktop): a broken bundle is never
                // treated as the owner.
                let main = MAC_APP.iter().fold(home.to_path_buf(), |p, s| p.join(s));
                main_candidate(&main) && owned_install(Platform::Macos, &main, true).is_ok()
            })
    }

    /// Python `candidate_absent`, for the implicit default only: an
    /// unsupported platform, or no override and nothing at the package root
    /// (or no absolute home). Anything at the root, owned or not, is a
    /// candidate that [`Self::find_desktop`] then checks and reports; on macOS
    /// the default app's path counts only with an `lf-desktop` bundle in it.
    pub fn candidate_absent(&self) -> bool {
        let Some(key) = self.platform else {
            return true;
        };
        if (self.env)(BIN_ENV).is_some_and(|value| !value.is_empty()) {
            return false;
        }
        let Some(home) = self.home.as_deref().filter(|home| home.is_absolute()) else {
            return true;
        };
        std::fs::symlink_metadata(self.package_root(key, home)).is_err()
    }

    /// `lf-desktop`'s own rule: `LOCALFLOW_SANDBOX` is exactly `1` or `true`.
    pub fn sandbox_requested(&self) -> bool {
        (self.env)(SANDBOX_ENV).is_some_and(|value| value == "1" || value == "true")
    }

    /// The executable to open; an explicit override never falls through.
    pub fn find_desktop(&self) -> Result<PathBuf, &'static str> {
        let Some(key) = self.platform else {
            return Err(NOTICE_PLATFORM);
        };
        if let Some(value) = (self.env)(BIN_ENV).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            return if path.is_absolute() && executable_file(&path, true) {
                Ok(path)
            } else {
                Err(NOTICE_BAD_OVERRIDE)
            };
        }
        match self.home.as_deref().filter(|home| home.is_absolute()) {
            Some(home) if key == Platform::Macos => {
                let (root, main) = mac_root(home);
                owned_install(key, &root, main)
            }
            Some(home) => owned_install(key, &self.package_root(key, home), false),
            None => Err(not_installed_notice(key)),
        }
    }

    /// Open the selected window: LocalFlow Preview, or `legacy` exactly once.
    /// `page` is the canonical page, `None` for a bare command.
    pub fn launch(
        &self,
        flag: Option<Ui>,
        page: Option<&str>,
        legacy: &mut dyn FnMut(&mut Io<'_>) -> Result<()>,
        io: &mut Io<'_>,
    ) -> Result<()> {
        let (choice, notice) = self.choose_ui(flag);
        if let Some(notice) = notice {
            outln!(io.err, "{notice}")?;
        }
        if choice != Ui::Gpui {
            return legacy(io);
        }
        // The conditional default covers configured Hub windows only: the
        // Setup page and first run stay on the legacy wizard, and nothing
        // installed stays legacy, unless the macOS default app (which owns
        // dictation) is the candidate. Cheapest first, as in Python.
        let implicit = self.implicit_choice(flag);
        let owner = self.native_owner();
        if implicit
            && !owner
            && (setup_page(page) || self.candidate_absent() || !(self.configured)())
        {
            return legacy(io);
        }
        if self.sandbox_requested() {
            return fail(SANDBOX_REFUSAL);
        }
        let found = self.find_desktop().and_then(|exe| {
            if probe(&exe, self.probe_timeout) {
                Ok(exe)
            } else if owner {
                Err(NOTICE_MAIN_PROBE)
            } else {
                Err(NOTICE_PROBE)
            }
        });
        // The preview must never open its own first-run wizard from a Hub route.
        // The implicit default keeps this re-check quiet, as its early one is.
        // The macOS default app owns dictation and runs its own wizard.
        let found = found.and_then(|exe| {
            if owner {
                return Ok(exe);
            }
            let set_up = if implicit {
                crate::quiet_config_log(|| (self.set_up)())
            } else {
                (self.set_up)()
            };
            set_up.then_some(exe).ok_or(NOTICE_NOT_SET_UP)
        });
        let notice = match found {
            Ok(exe) => {
                let argv = desktop_argv(&exe, page);
                let started = if owner {
                    open_main(&argv, &self.mac_open, self.probe_timeout, self.startup_wait)
                } else {
                    spawn(&argv, self.startup_wait)
                };
                match started {
                    Ok(()) => return Ok(()),
                    Err(notice) => notice,
                }
            }
            Err(notice) => notice.to_string(),
        };
        outln!(io.err, "{notice}")?;
        legacy(io)
    }
}

#[cfg(unix)]
fn accessible(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the whole call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn accessible(_path: &Path) -> bool {
    true
}

/// A regular file the user may execute (`os.access(X_OK)`).
fn executable_file(path: &Path, follow_symlinks: bool) -> bool {
    let meta = if follow_symlinks {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    meta.is_ok_and(|meta| meta.is_file()) && accessible(path)
}

/// Contents of a non-symlink regular file of bounded size.
fn small_regular_file(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_METADATA_BYTES {
        return None;
    }
    let mut bytes = std::fs::read(path).ok()?;
    bytes.truncate(MAX_METADATA_BYTES as usize);
    Some(bytes)
}

fn manifest_owned(root: &Path) -> bool {
    small_regular_file(&root.join("MANIFEST.json"))
        .and_then(|raw| String::from_utf8(raw).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|manifest| {
            manifest.get("name").and_then(|v| v.as_str()) == Some(LINUX_MANIFEST_NAME)
        })
}

/// `plistlib.loads`: binary (`bplist00`) or XML starting `<?xml`/`<plist`.
fn plist_dict(raw: &[u8]) -> Option<plist::Dictionary> {
    let value = if raw.starts_with(b"bplist00") {
        plist::Value::from_reader(io::Cursor::new(raw)).ok()?
    } else {
        let text = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
        if !(text.starts_with(b"<?xml") || text.starts_with(b"<plist")) {
            return None;
        }
        plist::Value::from_reader_xml(io::Cursor::new(text)).ok()?
    };
    value.into_dictionary()
}

/// Python `_mac_info`: a bundle's non-symlink, bounded `Info.plist`.
fn mac_info(app: &Path) -> Option<plist::Dictionary> {
    small_regular_file(&app.join("Contents").join("Info.plist")).and_then(|raw| plist_dict(&raw))
}

fn info_string<'a>(info: &'a plist::Dictionary, key: &str) -> Option<&'a str> {
    info.get(key).and_then(|v| v.as_string())
}

/// A LocalFlow Preview bundle: the bundle id only (Python `_mac_owned`).
fn mac_owned(app: &Path) -> bool {
    mac_info(app)
        .is_some_and(|info| info_string(&info, "CFBundleIdentifier") == Some(MAC_PREVIEW_BUNDLE_ID))
}

/// Python `_main_candidate`: the default app's path holds an `lf-desktop`
/// bundle (the Python `launcher` and legacy `lf-hub` bundles are not).
fn main_candidate(app: &Path) -> bool {
    mac_info(app)
        .is_some_and(|info| info_string(&info, "CFBundleExecutable") == Some(MAC_EXECUTABLE))
}

/// Python `_main_owned`: our id, `lf-desktop` and `LocalFlowRuntime=rust`.
fn main_owned(app: &Path) -> bool {
    mac_info(app).is_some_and(|info| {
        info_string(&info, "CFBundleExecutable") == Some(MAC_EXECUTABLE)
            && info_string(&info, "CFBundleIdentifier") == Some(MAC_BUNDLE_ID)
            && info_string(&info, MAC_RUNTIME_KEY) == Some("rust")
    })
}

/// Python `_mac_root`: (root, main), the default app when it's a candidate,
/// else the legacy Preview path.
fn mac_root(home: &Path) -> (PathBuf, bool) {
    let main = MAC_APP.iter().fold(home.to_path_buf(), |p, s| p.join(s));
    if main_candidate(&main) {
        return (main, true);
    }
    let preview = MAC_PREVIEW_APP
        .iter()
        .fold(home.to_path_buf(), |p, s| p.join(s));
    (preview, false)
}

/// The package's `lf-desktop` under its `root` (see
/// [`Launcher::package_root`]), only if its metadata says it's ours; `main`
/// is the macOS default app (else a legacy Preview bundle there).
pub fn owned_install(key: Platform, root: &Path, main: bool) -> Result<PathBuf, &'static str> {
    let join =
        |base: &Path, parts: &[&str]| parts.iter().fold(base.to_path_buf(), |p, s| p.join(s));
    let mut not_owned = NOTICE_NOT_OWNED;
    let (exe, owned): (PathBuf, fn(&Path) -> bool) = match key {
        Platform::Linux => (join(root, &["bin", "lf-desktop"]), manifest_owned),
        Platform::Macos if main => {
            not_owned = NOTICE_MAIN_NOT_OWNED;
            (
                join(root, &["Contents", "MacOS", MAC_EXECUTABLE]),
                main_owned,
            )
        }
        Platform::Macos => (
            join(root, &["Contents", "MacOS", MAC_EXECUTABLE]),
            mac_owned,
        ),
        Platform::Windows => (root.join("lf-desktop.exe"), manifest_owned),
    };
    let not_installed = not_installed_notice(key);
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return Err(not_installed);
    };
    if !meta.is_dir() || !owned(root) {
        return Err(not_owned);
    }
    if !executable_file(&exe, false) {
        return Err(not_installed);
    }
    Ok(exe)
}

fn py_whitespace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// The Python probe's regexes: `\A\s*lf-desktop(?![\w-])`, then lines (split
/// on `\n`) `^[ \t]*--page <PAGE>(?:[ \t]|$)`, `^[ \t]*--setup(?:[ \t]|$)`
/// and `^[ \t]*<marker>[ \t]*$`.
pub fn help_has_interface(text: &str) -> bool {
    let identity = text
        .trim_start_matches(py_whitespace)
        .strip_prefix("lf-desktop")
        .is_some_and(|rest| {
            !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-')
        });
    let blank = |c: char| c == ' ' || c == '\t';
    let has_line = |token: &str| {
        text.split('\n').any(|line| {
            line.trim_start_matches(blank)
                .strip_prefix(token)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(blank))
        })
    };
    let launch_status = text
        .split('\n')
        .any(|line| line.trim_matches(blank) == LAUNCH_STATUS_MARKER);
    identity && has_line("--page <PAGE>") && has_line("--setup") && launch_status
}

/// `exe --help` exits 0 within `timeout` with the lf-desktop interface; a hung
/// probe (and only the probe) is killed.
pub fn probe(exe: &Path, timeout: Duration) -> bool {
    let Ok(mut child) = Command::new(exe)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = (&mut stdout).take(MAX_HELP_BYTES).read_to_end(&mut out);
        let _ = tx.send(out);
        let _ = io::copy(&mut stdout, &mut io::sink());
    });
    let Some(status) = wait_for(&mut child, timeout) else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(out) => status.success() && help_has_interface(&String::from_utf8_lossy(&out)),
        Err(_) => false,
    }
}

fn wait_for(child: &mut std::process::Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => return None,
        }
    }
}

/// Closed argv: `[exe]` for a bare command, else `[exe, --page, page]`.
pub fn desktop_argv(exe: &Path, page: Option<&str>) -> Vec<OsString> {
    let mut argv = vec![exe.as_os_str().to_owned()];
    if let Some(page) = page {
        argv.extend([OsString::from("--page"), OsString::from(page)]);
    }
    argv
}

/// Python's `returncode`: negative signal numbers for a killed child.
fn returncode(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    status.code().unwrap_or(1)
}

/// Start the window detached and watch it for `wait`; exit 0 within the watch
/// is a hand-off. The window is never killed; stderr is inherited.
pub fn spawn(argv: &[OsString], wait: Duration) -> Result<(), String> {
    spawn_worded(argv, wait, false)
}

/// Python `handoff`: run `argv + [--handoff]` and return its exit status
/// (`None`: it didn't run, or hung and was killed). `--handoff` never opens a
/// window; only this run is ever killed. Its stderr is captured and replayed
/// only for an exit status other than 0 and [`HANDOFF_NOT_RUNNING`] (on 3 the
/// app says "nothing was started", untrue once the launcher starts it).
pub fn handoff(argv: &[OsString], timeout: Duration) -> Option<i32> {
    handoff_to(argv, timeout, &mut std::io::stderr().lock())
}

/// [`handoff`], replaying a failed hand-off's stderr to `replay`.
fn handoff_to(
    argv: &[OsString],
    timeout: Duration,
    replay: &mut dyn std::io::Write,
) -> Option<i32> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .arg(HANDOFF_FLAG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // Drained on a thread so a chatty child can't fill the pipe and stall.
    let reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stderr, &mut captured);
            captured
        })
    });
    match wait_for(&mut child, timeout) {
        Some(status) => {
            let code = returncode(status);
            let captured = reader
                .and_then(|reader| reader.join().ok())
                .unwrap_or_default();
            if code != 0 && code != HANDOFF_NOT_RUNNING && !captured.is_empty() {
                let _ = replay.write_all(&captured);
                let _ = replay.flush();
            }
            Some(code)
        }
        None => {
            // Killed: the reader thread ends when the pipe closes.
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// Python `open_argv`: LaunchServices start of `app`, as Finder does.
pub fn open_argv(open: &Path, app: &Path, args: &[OsString]) -> Vec<OsString> {
    let mut argv = vec![
        open.as_os_str().to_owned(),
        OsString::from("-a"),
        app.as_os_str().to_owned(),
    ];
    if !args.is_empty() {
        argv.push(OsString::from("--args"));
        argv.extend(args.iter().cloned());
    }
    argv
}

/// Python `open_main`: hand the request to the running macOS default app,
/// else start it through LaunchServices (so it isn't attributed to this
/// terminal).
pub fn open_main(
    argv: &[OsString],
    open: &Path,
    timeout: Duration,
    wait: Duration,
) -> Result<(), String> {
    match handoff(argv, timeout) {
        Some(0) => Ok(()),
        None => Err(NOTICE_MAIN_SPAWN.into()),
        Some(HANDOFF_NOT_RUNNING) => {
            // `<App>.app/Contents/MacOS/lf-desktop`.
            let Some(app) = Path::new(&argv[0]).ancestors().nth(3) else {
                return Err(NOTICE_MAIN_SPAWN.into());
            };
            spawn_worded(&open_argv(open, app, &argv[1..]), wait, true)
        }
        Some(code) => Err(notice_main_early_exit(code)),
    }
}

/// [`spawn`], its notices worded for the macOS default app when `main`.
fn spawn_worded(argv: &[OsString], wait: Duration, main: bool) -> Result<(), String> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    // Windows: its own process group, so a Ctrl+C typed in the console that
    // ran `lf` doesn't reach the window.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let Ok(mut child) = command.spawn() else {
        return Err(if main {
            NOTICE_MAIN_SPAWN
        } else {
            NOTICE_SPAWN
        }
        .into());
    };
    match wait_for(&mut child, wait) {
        None => Ok(()),
        Some(status) if status.success() => Ok(()),
        Some(status) if main => Err(notice_main_early_exit(returncode(status))),
        Some(status) => Err(notice_early_exit(returncode(status))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Cursor;

    use super::*;
    use crate::testing::FakeClipboard;

    #[test]
    fn plist_reader_accepts_a_utf8_bom_like_python() {
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
            <key>CFBundleExecutable</key><string>lf-desktop</string></dict></plist>";
        let mut with_bom = b"\xef\xbb\xbf".to_vec();
        with_bom.extend_from_slice(xml);
        for raw in [xml.as_slice(), with_bom.as_slice()] {
            let info = plist_dict(raw).expect("an XML Info.plist, with or without a BOM");
            assert_eq!(info_string(&info, "CFBundleExecutable"), Some("lf-desktop"));
        }
        assert!(plist_dict(b"\xef\xbb\xbfnot a plist").is_none());
    }

    const GOOD_HELP: &str = "lf-desktop — LocalFlow native desktop app (GPUI preview)\n\n\
        OPTIONS:\n    --page <PAGE>      Open a page\n    --setup            Open the setup wizard\n\n\
        EXIT STATUS (launch-status: 1):\n    0   closed or handed off\n";

    type Env = Box<dyn Fn(&str) -> Option<OsString>>;

    fn launcher<'a>(env: &'a Env, platform: Option<Platform>, home: Option<&Path>) -> Launcher<'a> {
        Launcher {
            env: &**env,
            platform,
            home: home.map(Path::to_path_buf),
            set_up: &set_up_yes,
            probe_timeout: PROBE_TIMEOUT,
            startup_wait: STARTUP_WAIT,
            configured: &configured_yes,
            mac_open: PathBuf::from(MAC_OPEN),
        }
    }

    // Most launch tests are about discovery on an already set-up machine.
    fn configured_yes() -> bool {
        true
    }

    fn configured_no() -> bool {
        false
    }

    fn must_not_read_config() -> bool {
        panic!("the configuration marker was read")
    }

    fn unconfigured<'a>(
        env: &'a Env,
        platform: Option<Platform>,
        home: Option<&Path>,
    ) -> Launcher<'a> {
        Launcher {
            configured: &configured_no,
            ..launcher(env, platform, home)
        }
    }

    fn set_up_yes() -> bool {
        true
    }

    #[cfg(unix)]
    fn set_up_no() -> bool {
        false
    }

    fn env_of(pairs: &[(&str, &str)]) -> Env {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        Box::new(move |name| map.get(name).cloned())
    }

    fn env_path(name: &'static str, path: &Path) -> Env {
        let value = path.as_os_str().to_owned();
        Box::new(move |key| (key == name).then(|| value.clone()))
    }

    #[test]
    fn shared_constants_match_lf_ui() {
        let ui = include_str!("../../lf-ui/src/desktop_launch.rs");
        for needle in [
            format!("LAUNCH_STATUS_MARKER: &str = \"{LAUNCH_STATUS_MARKER}\";"),
            format!("LINUX_MANIFEST_NAME: &str = \"{LINUX_MANIFEST_NAME}\";"),
            format!("BIN_ENV: &str = \"{BIN_ENV}\";"),
            format!("LINUX_ROOT: [&str; 3] = {LINUX_ROOT:?};"),
        ] {
            assert!(ui.contains(&needle), "{needle}");
        }
    }

    #[test]
    fn selection_is_flag_then_env_then_gpui_default() {
        assert_eq!(DEFAULT_UI, Ui::Gpui);
        assert!(flag_choice(true, true).is_err());
        assert_eq!(flag_choice(true, false).unwrap(), Some(Ui::Gpui));
        assert_eq!(flag_choice(false, true).unwrap(), Some(Ui::Legacy));
        assert_eq!(flag_choice(false, false).unwrap(), None);
        let pairs_for = |value: Option<&'static str>| -> Vec<(&'static str, &'static str)> {
            value.map(|v| (UI_ENV, v)).into_iter().collect()
        };
        let choose = |flag, value: Option<&'static str>| {
            launcher(&env_of(&pairs_for(value)), None, None).choose_ui(flag)
        };
        let implicit = |flag, value: Option<&'static str>| {
            launcher(&env_of(&pairs_for(value)), None, None).implicit_choice(flag)
        };
        assert_eq!(choose(None, None), (Ui::Gpui, None));
        assert_eq!(choose(None, Some(" GPUI\n")), (Ui::Gpui, None));
        assert_eq!(choose(None, Some("legacy")), (Ui::Legacy, None));
        assert_eq!(choose(None, Some("  ")), (Ui::Gpui, None));
        assert_eq!(
            choose(None, Some("bogus")),
            (Ui::Legacy, Some(NOTICE_INVALID_ENV))
        );
        assert_eq!(choose(Some(Ui::Gpui), Some("bogus")), (Ui::Gpui, None));
        assert_eq!(choose(Some(Ui::Legacy), Some("gpui")), (Ui::Legacy, None));
        // Only the default itself is implicit; an explicit choice never is.
        assert!(implicit(None, None) && implicit(None, Some(" \t\n")));
        assert!(!implicit(None, Some("gpui")) && !implicit(None, Some(" GPUI ")));
        assert!(!implicit(None, Some("legacy")) && !implicit(None, Some("bogus")));
        assert!(!implicit(Some(Ui::Gpui), None) && !implicit(Some(Ui::Legacy), None));
    }

    #[test]
    fn sandbox_is_exactly_one_or_true() {
        for (value, expected) in [
            ("1", true),
            ("true", true),
            ("TRUE", false),
            (" 1", false),
            ("0", false),
            ("", false),
        ] {
            let env = env_of(&[(SANDBOX_ENV, value)]);
            assert_eq!(
                launcher(&env, None, None).sandbox_requested(),
                expected,
                "{value:?}"
            );
        }
    }

    #[test]
    fn help_matches_the_python_probe_regexes() {
        assert!(help_has_interface(GOOD_HELP));
        let mark = format!("{LAUNCH_STATUS_MARKER}\n");
        for near in [
            "lf-desktop-other\n    --page <PAGE> x\n    --setup x\n",
            "lf-desktop\n    --page <PAGE> x\n    --setup-extra x\n",
            "lf-desktop\n    --page <PAGE>S x\n    --setup x\n",
            "lf-desktop_x\n    --page <PAGE> x\n    --setup x\n",
            "lf-desktop\n    --page <PAGE>\r\n    --setup x\n",
        ] {
            assert!(!help_has_interface(&format!("{near}{mark}")), "{near:?}");
        }
        assert!(!help_has_interface(&GOOD_HELP.replace("):", "): later")));
        assert!(!help_has_interface(
            &GOOD_HELP.replace("launch-status: 1", "launch-status: 0")
        ));
        assert!(help_has_interface(&format!(
            "\x1c lf-desktop\n\t--page <PAGE>\n\t--setup\n\t{LAUNCH_STATUS_MARKER} \n"
        )));
        assert!(!help_has_interface(""));
    }

    #[test]
    fn argv_is_closed() {
        let exe = Path::new("lf-desktop");
        assert_eq!(desktop_argv(exe, None), [OsString::from("lf-desktop")]);
        assert_eq!(
            desktop_argv(exe, Some("Hot Phrases")),
            ["lf-desktop", "--page", "Hot Phrases"].map(OsString::from)
        );
    }

    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    fn linux_install(home: &Path, manifest: Option<&[u8]>) -> PathBuf {
        let root = LINUX_ROOT.iter().fold(home.to_path_buf(), |p, s| p.join(s));
        std::fs::create_dir_all(root.join("bin")).unwrap();
        if let Some(manifest) = manifest {
            std::fs::write(root.join("MANIFEST.json"), manifest).unwrap();
        }
        let exe = root.join("bin").join("lf-desktop");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        make_executable(&exe);
        exe
    }

    /// A legacy `LocalFlow Preview.app`.
    fn mac_install(home: &Path, plist: &[u8]) -> PathBuf {
        let app = MAC_PREVIEW_APP
            .iter()
            .fold(home.to_path_buf(), |p, s| p.join(s));
        let macos = app.join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(app.join("Contents").join("Info.plist"), plist).unwrap();
        let exe = macos.join("lf-desktop");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        make_executable(&exe);
        exe
    }

    #[test]
    fn find_desktop_reports_each_problem() {
        let none = env_of(&[]);
        let home = tempfile::tempdir().unwrap();
        let linux = Some(Platform::Linux);
        let find =
            |env: &Env, platform, home: Option<&Path>| launcher(env, platform, home).find_desktop();
        assert_eq!(find(&none, None, Some(home.path())), Err(NOTICE_PLATFORM));
        assert_eq!(find(&none, linux, None), Err(NOTICE_NOT_INSTALLED));
        assert_eq!(
            find(&none, linux, Some(Path::new("relative"))),
            Err(NOTICE_NOT_INSTALLED)
        );
        assert_eq!(
            find(&none, linux, Some(home.path())),
            Err(NOTICE_NOT_INSTALLED)
        );
        let missing = home.path().join("missing");
        for value in [Path::new("lf-desktop"), &missing, home.path()] {
            assert_eq!(
                find(&env_path(BIN_ENV, value), linux, Some(home.path())),
                Err(NOTICE_BAD_OVERRIDE)
            );
        }
        let exe = linux_install(home.path(), Some(b"{\"name\": \"localflow-preview\"}"));
        assert_eq!(find(&none, linux, Some(home.path())), Ok(exe));
        for manifest in [
            &b"{\"name\": \"localflow\"}"[..],
            b"{\"name\": \"localflow-preview\"",
            b"[\"localflow-preview\"]",
            b"\xef\xbb\xbf{\"name\": \"localflow-preview\"}",
        ] {
            let other = tempfile::tempdir().unwrap();
            linux_install(other.path(), Some(manifest));
            assert_eq!(
                find(&none, linux, Some(other.path())),
                Err(NOTICE_NOT_OWNED)
            );
        }
        let bare = tempfile::tempdir().unwrap();
        linux_install(bare.path(), None);
        assert_eq!(find(&none, linux, Some(bare.path())), Err(NOTICE_NOT_OWNED));
    }

    fn main_info(pairs: &[(&str, &str)]) -> Vec<u8> {
        let mut dict = plist::Dictionary::new();
        for (key, value) in pairs {
            dict.insert((*key).into(), (*value).into());
        }
        let mut xml = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_xml(&mut xml)
            .unwrap();
        xml
    }

    const MAIN_INFO: [(&str, &str); 3] = [
        ("CFBundleIdentifier", MAC_BUNDLE_ID),
        ("CFBundleExecutable", MAC_EXECUTABLE),
        (MAC_RUNTIME_KEY, "rust"),
    ];

    /// `~/Applications/LocalFlow.app` with `plist`, holding `exe` (the path
    /// of its `lf-desktop` is returned).
    fn main_install(home: &Path, plist: &[u8], exe: &str) -> PathBuf {
        let app = MAC_APP.iter().fold(home.to_path_buf(), |p, s| p.join(s));
        let macos = app.join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(app.join("Contents").join("Info.plist"), plist).unwrap();
        std::fs::write(macos.join(exe), "#!/bin/sh\n").unwrap();
        make_executable(&macos.join(exe));
        macos.join(MAC_EXECUTABLE)
    }

    #[test]
    fn mac_constants_follow_the_shared_contract() {
        assert_eq!(MAC_APP, ["Applications", "LocalFlow.app"]);
        assert_eq!(MAC_BUNDLE_ID, "com.cortexrnd.localflow.app");
        assert_eq!(MAC_EXECUTABLE, "lf-desktop");
        assert_eq!(MAC_PREVIEW_APP, ["Applications", "LocalFlow Preview.app"]);
        assert_eq!(
            MAC_PREVIEW_BUNDLE_ID,
            "com.cortexrnd.localflow.desktop-preview"
        );
        assert_eq!((HANDOFF_FLAG, HANDOFF_NOT_RUNNING), ("--handoff", 3));
        assert_eq!(not_installed_notice(Platform::Linux), NOTICE_NOT_INSTALLED);
        assert_eq!(
            not_installed_notice(Platform::Macos),
            NOTICE_NOT_INSTALLED_MACOS
        );
        for notice in [
            NOTICE_NOT_INSTALLED_MACOS,
            NOTICE_MAIN_NOT_OWNED,
            NOTICE_MAIN_PROBE,
            NOTICE_MAIN_SPAWN,
            &notice_main_early_exit(2),
        ] {
            assert!(!notice.contains("Preview"), "{notice}");
        }
    }

    #[test]
    fn owned_main_app_is_found_before_a_legacy_preview() {
        let none = env_of(&[]);
        let mac = Some(Platform::Macos);
        let home = tempfile::tempdir().unwrap();
        let preview = mac_install(
            home.path(),
            &main_info(&[("CFBundleIdentifier", MAC_PREVIEW_BUNDLE_ID)]),
        );
        let exe = main_install(home.path(), &main_info(&MAIN_INFO), MAC_EXECUTABLE);
        let l = launcher(&none, mac, Some(home.path()));
        assert_eq!(l.find_desktop(), Ok(exe.clone()));
        assert!(l.native_owner() && !l.candidate_absent());
        for platform in [Some(Platform::Linux), Some(Platform::Windows), None] {
            assert!(!launcher(&none, platform, Some(home.path())).native_owner());
        }
        let over = env_path(BIN_ENV, &preview);
        assert!(!launcher(&over, mac, Some(home.path())).native_owner());
        assert!(!launcher(&none, mac, Some(Path::new("relative"))).native_owner());
        assert!(!launcher(&none, mac, None).native_owner());
        // A binary Info.plist is read as well.
        let mut dict = plist::Dictionary::new();
        for (key, value) in MAIN_INFO {
            dict.insert(key.into(), value.into());
        }
        let info = exe.parent().unwrap().parent().unwrap().join("Info.plist");
        plist::Value::Dictionary(dict)
            .to_file_binary(&info)
            .unwrap();
        assert_eq!(l.find_desktop(), Ok(exe.clone()));
        assert!(l.native_owner());
        // Without its executable: not installed, and not the owner (an
        // implicit setup goes quietly to the legacy wizard).
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(l.find_desktop(), Err(NOTICE_NOT_INSTALLED_MACOS));
        assert!(!l.native_owner());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_main_bundle_is_never_the_owner() {
        let none = env_of(&[]);
        let real = tempfile::tempdir().unwrap();
        let exe = main_install(real.path(), &main_info(&MAIN_INFO), MAC_EXECUTABLE);
        let app = exe.ancestors().nth(3).unwrap().to_path_buf();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("Applications")).unwrap();
        std::os::unix::fs::symlink(&app, home.path().join("Applications/LocalFlow.app")).unwrap();
        let l = launcher(&none, Some(Platform::Macos), Some(home.path()));
        assert!(!l.native_owner());
        assert_eq!(l.find_desktop(), Err(NOTICE_MAIN_NOT_OWNED));
    }

    #[test]
    fn main_path_without_lf_desktop_is_no_candidate() {
        let none = env_of(&[]);
        let mac = Some(Platform::Macos);
        let id = ("CFBundleIdentifier", MAC_BUNDLE_ID);
        let runtime = (MAC_RUNTIME_KEY, "rust");
        for (plist, exe) in [
            (
                main_info(&[id, ("CFBundleExecutable", "launcher"), runtime]),
                "launcher",
            ),
            (
                main_info(&[id, ("CFBundleExecutable", "lf-hub"), runtime]),
                "lf-hub",
            ),
            (
                main_info(&[id, ("CFBundleExecutable", "lf-desktop-x")]),
                "lf-desktop-x",
            ),
            (main_info(&[id, runtime]), "lf-desktop"),
            (
                b"<plist><dict><key>CFBundleExecutable".to_vec(),
                "lf-desktop",
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            main_install(home.path(), &plist, exe);
            let l = launcher(&none, mac, Some(home.path()));
            assert!(l.candidate_absent(), "{exe}");
            assert!(!l.native_owner());
            assert_eq!(l.find_desktop(), Err(NOTICE_NOT_INSTALLED_MACOS));
            // A legacy Preview is still found behind it.
            let preview = mac_install(
                home.path(),
                &main_info(&[("CFBundleIdentifier", MAC_PREVIEW_BUNDLE_ID)]),
            );
            assert!(!l.candidate_absent());
            assert_eq!(l.find_desktop(), Ok(preview));
            assert!(!l.native_owner());
        }
    }

    #[test]
    fn main_lf_desktop_bundle_that_is_not_ours_is_noticed() {
        let none = env_of(&[]);
        let mac = Some(Platform::Macos);
        let exe = ("CFBundleExecutable", MAC_EXECUTABLE);
        let runtime = (MAC_RUNTIME_KEY, "rust");
        for pairs in [
            vec![("CFBundleIdentifier", MAC_PREVIEW_BUNDLE_ID), exe, runtime],
            vec![("CFBundleIdentifier", "com.example.other"), exe, runtime],
            vec![
                ("CFBundleIdentifier", MAC_BUNDLE_ID),
                exe,
                (MAC_RUNTIME_KEY, "python"),
            ],
            vec![("CFBundleIdentifier", MAC_BUNDLE_ID), exe],
            vec![exe, runtime],
        ] {
            let home = tempfile::tempdir().unwrap();
            main_install(home.path(), &main_info(&pairs), MAC_EXECUTABLE);
            mac_install(
                home.path(),
                &main_info(&[("CFBundleIdentifier", MAC_PREVIEW_BUNDLE_ID)]),
            );
            let l = launcher(&none, mac, Some(home.path()));
            assert!(!l.candidate_absent() && !l.native_owner(), "{pairs:?}");
            assert_eq!(l.find_desktop(), Err(NOTICE_MAIN_NOT_OWNED), "{pairs:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_main_app_is_not_ours() {
        let none = env_of(&[]);
        let mac = Some(Platform::Macos);
        let real = tempfile::tempdir().unwrap();
        let exe = main_install(real.path(), &main_info(&MAIN_INFO), MAC_EXECUTABLE);
        let app = exe.ancestors().nth(3).unwrap().to_path_buf();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("Applications")).unwrap();
        std::os::unix::fs::symlink(&app, home.path().join("Applications").join("LocalFlow.app"))
            .unwrap();
        let l = launcher(&none, mac, Some(home.path()));
        assert!(!l.candidate_absent());
        assert_eq!(l.find_desktop(), Err(NOTICE_MAIN_NOT_OWNED));
        // A symlinked Info.plist makes no candidate at all.
        let other = tempfile::tempdir().unwrap();
        let own = main_install(other.path(), &main_info(&MAIN_INFO), MAC_EXECUTABLE);
        let info = own.parent().unwrap().parent().unwrap().join("Info.plist");
        std::fs::remove_file(&info).unwrap();
        std::os::unix::fs::symlink(app.join("Contents").join("Info.plist"), &info).unwrap();
        let l = launcher(&none, mac, Some(other.path()));
        assert!(l.candidate_absent());
        assert_eq!(l.find_desktop(), Err(NOTICE_NOT_INSTALLED_MACOS));
    }

    #[test]
    fn open_argv_uses_launchservices() {
        let open = Path::new(MAC_OPEN);
        let app = Path::new("/Users/a b/Applications/LocalFlow.app");
        assert_eq!(
            open_argv(open, app, &[]),
            [
                "/usr/bin/open",
                "-a",
                "/Users/a b/Applications/LocalFlow.app"
            ]
            .map(OsString::from)
        );
        assert_eq!(
            open_argv(open, app, &["--page", "Home"].map(OsString::from)),
            [
                "/usr/bin/open",
                "-a",
                "/Users/a b/Applications/LocalFlow.app",
                "--args",
                "--page",
                "Home"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn mac_bundle_needs_our_identifier_in_a_python_readable_plist() {
        let none = env_of(&[]);
        let mac = Some(Platform::Macos);
        let mut dict = plist::Dictionary::new();
        dict.insert("CFBundleIdentifier".into(), MAC_PREVIEW_BUNDLE_ID.into());
        let mut xml = Vec::new();
        plist::Value::Dictionary(dict.clone())
            .to_writer_xml(&mut xml)
            .unwrap();
        let mut binary = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_binary(&mut binary)
            .unwrap();
        for raw in [&xml, &binary] {
            let home = tempfile::tempdir().unwrap();
            let exe = mac_install(home.path(), raw);
            assert_eq!(
                launcher(&none, mac, Some(home.path())).find_desktop(),
                Ok(exe)
            );
        }
        let headless = b"<dict><key>CFBundleIdentifier</key>\
            <string>com.cortexrnd.localflow.desktop-preview</string></dict>";
        let other = String::from_utf8(xml.clone())
            .unwrap()
            .replace(MAC_PREVIEW_BUNDLE_ID, "com.example.other");
        let main_id = String::from_utf8(xml.clone())
            .unwrap()
            .replace(MAC_PREVIEW_BUNDLE_ID, MAC_BUNDLE_ID);
        for raw in [
            &headless[..],
            other.as_bytes(),
            main_id.as_bytes(),
            b"<plist><dict><key>CFBundleIdentifier",
        ] {
            let home = tempfile::tempdir().unwrap();
            mac_install(home.path(), raw);
            assert_eq!(
                launcher(&none, mac, Some(home.path())).find_desktop(),
                Err(NOTICE_NOT_OWNED)
            );
        }
    }

    fn windows_install(local: &Path, manifest: Option<&[u8]>) -> PathBuf {
        let root = WINDOWS_ROOT
            .iter()
            .fold(local.to_path_buf(), |p, s| p.join(s));
        std::fs::create_dir_all(&root).unwrap();
        if let Some(manifest) = manifest {
            std::fs::write(root.join("MANIFEST.json"), manifest).unwrap();
        }
        let exe = root.join("lf-desktop.exe");
        std::fs::write(&exe, "MZ").unwrap();
        make_executable(&exe);
        exe
    }

    #[test]
    fn runtime_python_is_between_the_flag_and_the_ui_env() {
        let choose = |pairs: &[(&str, &str)], flag| {
            let env = env_of(pairs);
            let l = launcher(&env, None, None);
            (l.choose_ui(flag), l.implicit_choice(flag))
        };
        let legacy = ((Ui::Legacy, None), false);
        for value in ["python", " Python\n", "PYTHON"] {
            assert_eq!(choose(&[(RUNTIME_ENV, value)], None), legacy, "{value:?}");
            let both = [(RUNTIME_ENV, value), (UI_ENV, "gpui")];
            assert_eq!(choose(&both, None), legacy, "{value:?}");
            // The flag still wins, and an explicit choice is never implicit.
            assert_eq!(
                choose(&both, Some(Ui::Gpui)),
                ((Ui::Gpui, None), false),
                "{value:?}"
            );
        }
        // Any other value is ignored: the default (implicit) or LOCALFLOW_UI decides.
        for value in ["", " ", "rust", "native", "pythons", "py"] {
            assert_eq!(
                choose(&[(RUNTIME_ENV, value)], None),
                ((Ui::Gpui, None), true),
                "{value:?}"
            );
            assert_eq!(
                choose(&[(RUNTIME_ENV, value), (UI_ENV, "legacy")], None),
                ((Ui::Legacy, None), false),
                "{value:?}"
            );
        }
        // An invalid LOCALFLOW_UI is not reported when the runtime decides.
        assert_eq!(
            choose(&[(RUNTIME_ENV, "python"), (UI_ENV, "bogus")], None),
            legacy
        );
    }

    #[test]
    fn runtime_python_never_looks_for_a_binary() {
        fn unused() -> bool {
            panic!("config read for a LOCALFLOW_RUNTIME=python launch")
        }
        let home = tempfile::tempdir().unwrap();
        linux_install(home.path(), Some(b"{\"name\": \"localflow-preview\"}"));
        let env = env_of(&[(RUNTIME_ENV, "Python"), (SANDBOX_ENV, "1")]);
        let mut l = launcher(&env, Some(Platform::Linux), Some(home.path()));
        l.set_up = &unused;
        l.configured = &unused;
        quiet_legacy(run_launch(&l, None, Some("Ask")));
    }

    #[test]
    fn windows_root_follows_an_absolute_localappdata() {
        let home = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let none = env_of(&[]);
        let windows = Some(Platform::Windows);
        let find = |env: &Env| launcher(env, windows, Some(home.path())).find_desktop();
        assert_eq!(find(&none), Err(NOTICE_NOT_INSTALLED_WINDOWS));
        let fallback = windows_install(
            &home.path().join("AppData").join("Local"),
            Some(b"{\"name\": \"localflow-preview\"}"),
        );
        assert_eq!(find(&none), Ok(fallback.clone()));
        // A relative or empty LOCALAPPDATA is ignored.
        for value in ["", "relative\\Local", "Local"] {
            assert_eq!(
                find(&env_of(&[("LOCALAPPDATA", value)])),
                Ok(fallback.clone())
            );
        }
        // An absolute one moves the root; nothing there means not installed.
        let env = env_path("LOCALAPPDATA", local.path());
        assert_eq!(find(&env), Err(NOTICE_NOT_INSTALLED_WINDOWS));
        let exe = windows_install(local.path(), Some(b"{\"name\": \"localflow-preview\"}"));
        assert_eq!(find(&env), Ok(exe));
        assert!(!launcher(&env, windows, Some(home.path())).candidate_absent());
        let empty = tempfile::tempdir().unwrap();
        let env = env_path("LOCALAPPDATA", empty.path());
        assert!(launcher(&env, windows, Some(home.path())).candidate_absent());
        assert!(!launcher(&none, windows, Some(home.path())).candidate_absent());
    }

    #[test]
    fn windows_package_needs_its_manifest_and_executable() {
        let find = |local: &Path| {
            let env = env_path("LOCALAPPDATA", local);
            let home = tempfile::tempdir().unwrap();
            launcher(&env, Some(Platform::Windows), Some(home.path())).find_desktop()
        };
        for manifest in [
            &b"{\"name\": \"localflow\"}"[..],
            b"[\"localflow-preview\"]",
            b"not json",
        ] {
            let local = tempfile::tempdir().unwrap();
            windows_install(local.path(), Some(manifest));
            assert_eq!(find(local.path()), Err(NOTICE_NOT_OWNED));
        }
        let bare = tempfile::tempdir().unwrap();
        windows_install(bare.path(), None);
        assert_eq!(find(bare.path()), Err(NOTICE_NOT_OWNED));
        let no_exe = tempfile::tempdir().unwrap();
        let exe = windows_install(no_exe.path(), Some(b"{\"name\": \"localflow-preview\"}"));
        std::fs::remove_file(exe).unwrap();
        assert_eq!(find(no_exe.path()), Err(NOTICE_NOT_INSTALLED_WINDOWS));
    }

    #[cfg(unix)]
    #[test]
    fn windows_symlinked_root_is_not_ours() {
        let local = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        windows_install(target.path(), Some(b"{\"name\": \"localflow-preview\"}"));
        let real = WINDOWS_ROOT
            .iter()
            .fold(target.path().to_path_buf(), |p, s| p.join(s));
        let programs = local.path().join(WINDOWS_ROOT[0]);
        std::fs::create_dir_all(&programs).unwrap();
        std::os::unix::fs::symlink(real, programs.join(WINDOWS_ROOT[1])).unwrap();
        let env = env_path("LOCALAPPDATA", local.path());
        let home = tempfile::tempdir().unwrap();
        let l = launcher(&env, Some(Platform::Windows), Some(home.path()));
        assert!(!l.candidate_absent());
        assert_eq!(l.find_desktop(), Err(NOTICE_NOT_OWNED));
    }

    #[test]
    fn windows_override_and_notices() {
        let home = tempfile::tempdir().unwrap();
        let windows = Some(Platform::Windows);
        // An explicit GPUI choice with nothing installed names the Windows folder.
        let none = env_of(&[]);
        let run = run_launch(
            &launcher(&none, windows, Some(home.path())),
            Some(Ui::Gpui),
            None,
        );
        assert_eq!(
            (run.err, run.legacy),
            (format!("{NOTICE_NOT_INSTALLED_WINDOWS}\n"), 1)
        );
        // The implicit default is quiet legacy.
        quiet_legacy(run_launch(
            &launcher(&none, windows, Some(home.path())),
            None,
            None,
        ));
        // An absolute override works on Windows too (any executable file here).
        let exe = home.path().join("lf-desktop.exe");
        std::fs::write(&exe, "MZ").unwrap();
        make_executable(&exe);
        let env = env_path(BIN_ENV, &exe);
        assert_eq!(
            launcher(&env, windows, Some(home.path())).find_desktop(),
            Ok(exe)
        );
        assert!(!launcher(&env, windows, None).candidate_absent());
    }

    #[test]
    fn platform_key_matches_the_build_target() {
        let expected = if cfg!(target_os = "linux") {
            Some(Platform::Linux)
        } else if cfg!(target_os = "macos") {
            Some(Platform::Macos)
        } else if cfg!(windows) {
            Some(Platform::Windows)
        } else {
            None
        };
        assert_eq!(platform_key(), expected);
    }

    struct Run {
        result: Result<()>,
        err: String,
        legacy: usize,
    }

    fn run_launch(launcher: &Launcher<'_>, flag: Option<Ui>, page: Option<&str>) -> Run {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = Cursor::new(Vec::new());
        let mut clipboard = FakeClipboard::default();
        let mut io = Io {
            out: &mut out,
            err: &mut err,
            input: &mut input,
            clipboard: &mut clipboard,
            server_url: None,
            terminal: false,
        };
        let mut legacy = 0;
        let result = launcher.launch(
            flag,
            page,
            &mut |_| {
                legacy += 1;
                Ok(())
            },
            &mut io,
        );
        assert!(out.is_empty());
        Run {
            result,
            err: String::from_utf8(err).unwrap(),
            legacy,
        }
    }

    #[test]
    fn legacy_and_refusals_never_look_for_a_binary() {
        let none = env_of(&[]);
        let run = run_launch(&launcher(&none, None, None), None, None);
        assert!(run.result.is_ok() && run.err.is_empty() && run.legacy == 1);

        let bogus = env_of(&[(UI_ENV, "bogus")]);
        let run = run_launch(&launcher(&bogus, None, None), None, None);
        assert_eq!(
            (run.err, run.legacy),
            (format!("{NOTICE_INVALID_ENV}\n"), 1)
        );

        let sandbox = env_of(&[(SANDBOX_ENV, "1")]);
        let run = run_launch(&launcher(&sandbox, None, None), Some(Ui::Gpui), None);
        let err = run.result.unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(crate::CliError::Failed(m)) if m == SANDBOX_REFUSAL)
        );
        assert_eq!(run.legacy, 0);

        let run = run_launch(&launcher(&none, None, None), Some(Ui::Gpui), None);
        assert_eq!((run.err, run.legacy), (format!("{NOTICE_PLATFORM}\n"), 1));

        // The set-up check comes after the refusals and a missing preview.
        fn set_up_unused() -> bool {
            panic!("asked whether LocalFlow is set up without a preview to open")
        }
        for (env, flag) in [(&none, None), (&bogus, None), (&sandbox, Some(Ui::Gpui))] {
            let mut l = launcher(env, Some(Platform::Linux), None);
            l.set_up = &set_up_unused;
            run_launch(&l, flag, None);
        }
        let mut l = launcher(&none, None, None);
        l.set_up = &set_up_unused;
        let run = run_launch(&l, Some(Ui::Gpui), None);
        assert_eq!((run.err, run.legacy), (format!("{NOTICE_PLATFORM}\n"), 1));
    }

    fn quiet_legacy(run: Run) {
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_eq!((run.err.as_str(), run.legacy), ("", 1));
    }

    #[test]
    fn implicit_default_without_a_candidate_is_quiet_legacy() {
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join("missing-lf-desktop");
        let linux = Some(Platform::Linux);
        let mac = Some(Platform::Macos);
        // Unsupported platform: quiet, even with an override (explicit --gpui
        // still reports NOTICE_PLATFORM, above).
        let over = env_path(BIN_ENV, &missing);
        assert!(launcher(&over, None, Some(home.path())).candidate_absent());
        quiet_legacy(run_launch(
            &launcher(&over, None, Some(home.path())),
            None,
            None,
        ));
        let blank_ui = env_of(&[(UI_ENV, "  ")]);
        let none = env_of(&[]);
        for env in [&none, &blank_ui] {
            for platform in [linux, mac] {
                for dir in [None, Some(Path::new("relative")), Some(home.path())] {
                    assert!(launcher(env, platform, dir).candidate_absent());
                    quiet_legacy(run_launch(&launcher(env, platform, dir), None, None));
                }
            }
        }
        // Explicit GPUI keeps reporting the same absence.
        let run = run_launch(
            &launcher(&none, linux, Some(home.path())),
            Some(Ui::Gpui),
            None,
        );
        assert_eq!(
            (run.err, run.legacy),
            (format!("{NOTICE_NOT_INSTALLED}\n"), 1)
        );
        // A sandbox request with nothing installed keeps its legacy semantics.
        let sandbox = env_of(&[(SANDBOX_ENV, "1")]);
        quiet_legacy(run_launch(
            &launcher(&sandbox, linux, Some(home.path())),
            None,
            None,
        ));
    }

    #[test]
    fn implicit_candidate_problems_are_noticed_once() {
        let none = env_of(&[]);
        let linux = Some(Platform::Linux);
        let mac = Some(Platform::Macos);
        let once = |selected: &Launcher<'_>, notice: &str| {
            let run = run_launch(selected, None, None);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!((run.err, run.legacy), (format!("{notice}\n"), 1));
        };
        // A bare root without our manifest, and a plain file at the root.
        let bare = tempfile::tempdir().unwrap();
        linux_install(bare.path(), None);
        assert!(!launcher(&none, linux, Some(bare.path())).candidate_absent());
        once(&launcher(&none, linux, Some(bare.path())), NOTICE_NOT_OWNED);
        let file = tempfile::tempdir().unwrap();
        let root = LINUX_ROOT
            .iter()
            .fold(file.path().to_path_buf(), |p, s| p.join(s));
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        std::fs::write(&root, "not a package").unwrap();
        once(&launcher(&none, linux, Some(file.path())), NOTICE_NOT_OWNED);
        // An owned package without its executable.
        let owned = tempfile::tempdir().unwrap();
        let exe = linux_install(owned.path(), Some(b"{\"name\": \"localflow-preview\"}"));
        std::fs::remove_file(exe).unwrap();
        once(
            &launcher(&none, linux, Some(owned.path())),
            NOTICE_NOT_INSTALLED,
        );
        // A macOS bundle with someone else's identifier.
        let other = tempfile::tempdir().unwrap();
        mac_install(
            other.path(),
            b"<plist><dict><key>CFBundleIdentifier</key><string>x</string></dict></plist>",
        );
        once(&launcher(&none, mac, Some(other.path())), NOTICE_NOT_OWNED);
        // A bad override alone now takes effect, so it is noticed.
        let missing = bare.path().join("missing");
        for value in [Path::new("lf-desktop"), missing.as_path()] {
            let env = env_path(BIN_ENV, value);
            once(&launcher(&env, linux, None), NOTICE_BAD_OVERRIDE);
        }
        // A sandbox request with a candidate is refused before any probe.
        let sandbox: Env = Box::new(|name: &str| match name {
            SANDBOX_ENV => Some("true".into()),
            BIN_ENV => Some("lf-desktop".into()),
            _ => None,
        });
        let run = run_launch(&launcher(&sandbox, linux, None), None, None);
        let err = run.result.unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(crate::CliError::Failed(m)) if m == SANDBOX_REFUSAL)
        );
        assert_eq!((run.err.as_str(), run.legacy), ("", 0));
        let sandbox = env_of(&[(SANDBOX_ENV, "1")]);
        let run = run_launch(&launcher(&sandbox, linux, Some(bare.path())), None, None);
        assert!(run.result.is_err() && run.legacy == 0);
        // An explicit rollback never looks at the candidate.
        for (flag, env) in [
            (Some(Ui::Legacy), env_of(&[])),
            (None, env_of(&[(UI_ENV, "legacy")])),
            (None, env_of(&[(UI_ENV, " Legacy "), (SANDBOX_ENV, "1")])),
        ] {
            quiet_legacy(run_launch(
                &launcher(&env, linux, Some(bare.path())),
                flag,
                None,
            ));
        }
    }

    #[test]
    fn configuration_marker_matches_python_is_configured() {
        let marker = |text: &str| {
            lf_core::config::configuration_marker(&lf_core::config::parse_toml_str(text).unwrap())
        };
        for configured in [
            "[setup]\nversion = 1\n",
            "[setup]\nversion = 3\n",
            "[stt]\nprovider = \"faster-whisper\"\n",
            "[stt]\nmodel = \" base \"\n",
        ] {
            assert!(marker(configured), "{configured:?}");
        }
        for not_configured in [
            "",
            "config_version = 2\n",
            "[setup]\nversion = 0\n",
            "[setup]\nversion = true\n",
            "[setup]\nversion = 1.0\n",
            "[setup]\nversion = \"1\"\n",
            "setup = 1\n",
            "[stt]\nprovider = \" \\t\"\nmodel = \"\"\n",
            "[stt]\nmodel = 1\n",
            "stt = \"faster-whisper\"\n",
        ] {
            assert!(!marker(not_configured), "{not_configured:?}");
        }
    }

    #[test]
    fn implicit_setup_page_and_first_run_stay_quietly_legacy() {
        let linux = Some(Platform::Linux);
        let bare = tempfile::tempdir().unwrap();
        linux_install(bare.path(), None); // a candidate that would be noticed
        let bad: Env = Box::new(|name: &str| (name == BIN_ENV).then(|| "lf-desktop".into()));
        let sandboxed: Env = Box::new(|name: &str| match name {
            BIN_ENV => Some("lf-desktop".into()),
            SANDBOX_ENV => Some("1".into()),
            _ => None,
        });
        let none = env_of(&[]);
        // The Setup page never reads the marker or looks for a binary, even
        // with a candidate and a sandbox request.
        for (env, home) in [(&bad, None), (&sandboxed, None), (&none, Some(bare.path()))] {
            for page in ["Setup", " Setup "] {
                let selected = Launcher {
                    configured: &must_not_read_config,
                    ..launcher(env, linux, home)
                };
                quiet_legacy(run_launch(&selected, None, Some(page)));
            }
        }
        // Nothing installed: quiet before the marker is read.
        let selected = Launcher {
            configured: &must_not_read_config,
            ..launcher(&none, linux, None)
        };
        quiet_legacy(run_launch(&selected, None, Some("Hot Phrases")));
        // First run (no setup marker): every page, even with a candidate.
        for (env, home) in [(&bad, None), (&sandboxed, None), (&none, Some(bare.path()))] {
            for page in [None, Some("Home"), Some("Hot Phrases"), Some("Settings")] {
                quiet_legacy(run_launch(&unconfigured(env, linux, home), None, page));
            }
        }
        // The same candidates once configured: the original notices and refusal.
        let run = run_launch(&launcher(&bad, linux, None), None, Some("Home"));
        assert_eq!(
            (run.err, run.legacy),
            (format!("{NOTICE_BAD_OVERRIDE}\n"), 1)
        );
        let run = run_launch(&launcher(&none, linux, Some(bare.path())), None, None);
        assert_eq!((run.err, run.legacy), (format!("{NOTICE_NOT_OWNED}\n"), 1));
        let run = run_launch(&launcher(&sandboxed, linux, None), None, None);
        assert!(run.result.is_err() && run.legacy == 0);
    }

    #[test]
    fn explicit_choices_never_read_the_setup_marker() {
        let linux = Some(Platform::Linux);
        let bad: Env = Box::new(|name: &str| (name == BIN_ENV).then(|| "lf-desktop".into()));
        let explicit = |env: &Env, flag, page| {
            let selected = Launcher {
                configured: &must_not_read_config,
                ..launcher(env, linux, None)
            };
            run_launch(&selected, flag, page)
        };
        // Explicit GPUI never reads the early (implicit) marker; the late
        // set-up guard is covered by `not_set_up_never_spawns_the_preview`.
        for page in [None, Some("Setup"), Some("Home")] {
            let run = explicit(&bad, Some(Ui::Gpui), page);
            assert_eq!(
                (run.err, run.legacy),
                (format!("{NOTICE_BAD_OVERRIDE}\n"), 1),
                "{page:?}"
            );
        }
        let gpui_env: Env = Box::new(|name: &str| match name {
            BIN_ENV => Some("lf-desktop".into()),
            UI_ENV => Some(" gpui ".into()),
            _ => None,
        });
        let run = explicit(&gpui_env, None, Some("Setup"));
        assert_eq!(
            (run.err, run.legacy),
            (format!("{NOTICE_BAD_OVERRIDE}\n"), 1)
        );
        let sandbox = env_of(&[(SANDBOX_ENV, "1")]);
        let run = explicit(&sandbox, Some(Ui::Gpui), Some("Setup"));
        assert!(run.result.is_err() && run.legacy == 0);
        // Explicit legacy reads nothing at all.
        quiet_legacy(explicit(&bad, Some(Ui::Legacy), Some("Setup")));
        let ui_legacy: Env = Box::new(|name: &str| match name {
            BIN_ENV => Some("lf-desktop".into()),
            UI_ENV => Some("legacy".into()),
            SANDBOX_ENV => Some("1".into()),
            _ => None,
        });
        quiet_legacy(explicit(&ui_legacy, None, None));
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::PermissionsExt as _;

        use super::*;

        // A script written while another test forks can fail to exec with
        // ETXTBSY, so the tests that write and run scripts take turns.
        static SCRIPTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

        fn serial() -> std::sync::MutexGuard<'static, ()> {
            SCRIPTS.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// A fake `lf-desktop` appending each argv to `record`.
        fn fake(dir: &Path, help: &str, launch_code: i32) -> (PathBuf, PathBuf) {
            let record = dir.join("record");
            let exe = dir.join("lf-desktop");
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = --help ]; then\n\
                 cat <<'HELP'\n{help}HELP\nexit 0\nfi\nexit {launch_code}\n",
                record.display()
            );
            std::fs::write(&exe, script).unwrap();
            make_executable(&exe);
            (exe, record)
        }

        fn wait_lines(record: &Path, count: usize) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let text = std::fs::read_to_string(record).unwrap_or_default();
                let lines: Vec<String> = text.lines().map(String::from).collect();
                if lines.len() >= count || Instant::now() > deadline {
                    return lines;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        #[test]
        fn hand_off_opens_no_legacy_window() {
            let _serial = serial();
            let dir = tempfile::tempdir().unwrap();
            let (exe, record) = fake(dir.path(), GOOD_HELP, 0);
            let env = env_path(BIN_ENV, &exe);
            let linux = Some(Platform::Linux);
            let run = run_launch(&launcher(&env, linux, None), Some(Ui::Gpui), None);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!((run.err.as_str(), run.legacy), ("", 0));
            // Under the GPUI default, a binary override alone takes effect.
            let run = run_launch(&launcher(&env, linux, None), None, Some("Hot Phrases"));
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!((run.err.as_str(), run.legacy), ("", 0));
            let run = run_launch(&launcher(&env, linux, None), Some(Ui::Gpui), Some("Home"));
            assert!(run.result.is_ok() && run.legacy == 0);
            assert_eq!(
                wait_lines(&record, 6),
                [
                    "--help",
                    "",
                    "--help",
                    "--page Hot Phrases",
                    "--help",
                    "--page Home"
                ]
            );
            // An explicit rollback never runs it, and an unsupported platform
            // ignores it quietly under the default.
            for (flag, env, platform) in [
                (Some(Ui::Legacy), env_path(BIN_ENV, &exe), linux),
                (None, env_path(BIN_ENV, &exe), None),
            ] {
                quiet_legacy(run_launch(&launcher(&env, platform, None), flag, None));
            }
            let ui_legacy: Env = {
                let exe = exe.clone().into_os_string();
                Box::new(move |name: &str| match name {
                    UI_ENV => Some("legacy".into()),
                    BIN_ENV => Some(exe.clone()),
                    _ => None,
                })
            };
            quiet_legacy(run_launch(&launcher(&ui_legacy, linux, None), None, None));
            assert_eq!(wait_lines(&record, 6).len(), 6);
        }

        #[test]
        fn implicit_default_opens_the_owned_package_or_falls_back_once() {
            let _serial = serial();
            let none = env_of(&[]);
            let linux = Some(Platform::Linux);
            let install = |help: &str, code: i32| {
                let home = tempfile::tempdir().unwrap();
                let exe = linux_install(home.path(), Some(b"{\"name\": \"localflow-preview\"}"));
                let (_, record) = fake(exe.parent().unwrap(), help, code);
                (home, record)
            };
            let (home, record) = install(GOOD_HELP, 0);
            let run = run_launch(
                &launcher(&none, linux, Some(home.path())),
                None,
                Some("Models"),
            );
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!((run.err.as_str(), run.legacy), ("", 0));
            assert_eq!(wait_lines(&record, 2), ["--help", "--page Models"]);

            let (home, record) = install(&GOOD_HELP.replace("    --setup", ""), 0);
            let run = run_launch(&launcher(&none, linux, Some(home.path())), None, None);
            assert_eq!((run.err, run.legacy), (format!("{NOTICE_PROBE}\n"), 1));
            assert_eq!(wait_lines(&record, 1), ["--help"]);

            let (home, record) = install(GOOD_HELP, 2);
            let run = run_launch(&launcher(&none, linux, Some(home.path())), None, None);
            assert_eq!(
                (run.err, run.legacy),
                (format!("{}\n", notice_early_exit(2)), 1)
            );
            assert_eq!(wait_lines(&record, 2), ["--help", ""]);

            // A symlinked package root is a candidate, then refused.
            let (real, record) = install(GOOD_HELP, 0);
            let link = tempfile::tempdir().unwrap();
            let root = LINUX_ROOT
                .iter()
                .fold(link.path().to_path_buf(), |p, s| p.join(s));
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            let target = LINUX_ROOT
                .iter()
                .fold(real.path().to_path_buf(), |p, s| p.join(s));
            std::os::unix::fs::symlink(target, &root).unwrap();
            let run = run_launch(&launcher(&none, linux, Some(link.path())), None, None);
            assert_eq!((run.err, run.legacy), (format!("{NOTICE_NOT_OWNED}\n"), 1));
            assert!(wait_lines(&record, 0).is_empty());

            // A good owned package on first run, or for the Setup page, is
            // never probed by the default; explicit GPUI probes it, then
            // reports not set up.
            let (home, record) = install(GOOD_HELP, 0);
            for (selected, page) in [
                (unconfigured(&none, linux, Some(home.path())), None),
                (
                    unconfigured(&none, linux, Some(home.path())),
                    Some("Models"),
                ),
                (launcher(&none, linux, Some(home.path())), Some("Setup")),
            ] {
                quiet_legacy(run_launch(&selected, None, page));
            }
            assert!(wait_lines(&record, 0).is_empty());
            let mut first_run = unconfigured(&none, linux, Some(home.path()));
            first_run.set_up = &set_up_no;
            let run = run_launch(&first_run, Some(Ui::Gpui), None);
            assert_eq!((run.err, run.legacy), (format!("{NOTICE_NOT_SET_UP}\n"), 1));
            assert_eq!(wait_lines(&record, 1), ["--help"]);
        }

        #[test]
        fn early_exit_bad_probe_and_bad_package_fall_back_once() {
            let _serial = serial();
            let linux = Some(Platform::Linux);
            let dir = tempfile::tempdir().unwrap();
            let (exe, record) = fake(dir.path(), GOOD_HELP, 3);
            let env = env_path(BIN_ENV, &exe);
            let run = run_launch(&launcher(&env, linux, None), Some(Ui::Gpui), Some("Ask"));
            assert_eq!(
                (run.err, run.legacy),
                (format!("{}\n", notice_early_exit(3)), 1)
            );
            assert_eq!(wait_lines(&record, 2), ["--help", "--page Ask"]);

            let old = tempfile::tempdir().unwrap();
            let (exe, record) = fake(old.path(), &GOOD_HELP.replace("    --setup", ""), 0);
            let env = env_path(BIN_ENV, &exe);
            let run = run_launch(&launcher(&env, linux, None), Some(Ui::Gpui), None);
            assert_eq!((run.err, run.legacy), (format!("{NOTICE_PROBE}\n"), 1));
            assert_eq!(wait_lines(&record, 1), ["--help"]);

            let none = env_of(&[]);
            let home = tempfile::tempdir().unwrap();
            let exe = linux_install(home.path(), Some(b"{\"name\": \"localflow-preview\"}"));
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
            let run = run_launch(
                &launcher(&none, linux, Some(home.path())),
                Some(Ui::Gpui),
                None,
            );
            assert_eq!(
                (run.err, run.legacy),
                (format!("{NOTICE_NOT_INSTALLED}\n"), 1)
            );
        }

        #[test]
        fn not_set_up_never_spawns_the_preview() {
            let _serial = serial();
            let linux = Some(Platform::Linux);
            let dir = tempfile::tempdir().unwrap();
            let (exe, record) = fake(dir.path(), GOOD_HELP, 0);
            let env = env_path(BIN_ENV, &exe);
            let mut not_set_up = launcher(&env, linux, None);
            not_set_up.set_up = &set_up_no;
            for page in [None, Some("Home"), Some("Hot Phrases")] {
                let run = run_launch(&not_set_up, Some(Ui::Gpui), page);
                assert!(run.result.is_ok(), "{:?}", run.result);
                assert_eq!(
                    (run.err, run.legacy),
                    (format!("{NOTICE_NOT_SET_UP}\n"), 1),
                    "{page:?}"
                );
            }
            // The probe is waited for; nothing else ever ran.
            assert_eq!(
                std::fs::read_to_string(&record).unwrap(),
                "--help\n--help\n--help\n"
            );

            // LOCALFLOW_UI=gpui is the same selection.
            let gpui_env: Env = {
                let exe = exe.clone().into_os_string();
                Box::new(move |name| match name {
                    BIN_ENV => Some(exe.clone()),
                    UI_ENV => Some("gpui".into()),
                    _ => None,
                })
            };
            let mut by_env = launcher(&gpui_env, linux, None);
            by_env.set_up = &set_up_no;
            let run = run_launch(&by_env, None, None);
            assert_eq!((run.err, run.legacy), (format!("{NOTICE_NOT_SET_UP}\n"), 1));

            // Earlier notices keep their precedence.
            let old = tempfile::tempdir().unwrap();
            let (old_exe, _) = fake(old.path(), &GOOD_HELP.replace("    --setup", ""), 0);
            let old_env = env_path(BIN_ENV, &old_exe);
            let mut too_old = launcher(&old_env, linux, None);
            too_old.set_up = &set_up_no;
            let run = run_launch(&too_old, Some(Ui::Gpui), None);
            assert_eq!((run.err, run.legacy), (format!("{NOTICE_PROBE}\n"), 1));

            let none = env_of(&[]);
            let home = tempfile::tempdir().unwrap();
            let mut missing = launcher(&none, linux, Some(home.path()));
            missing.set_up = &set_up_no;
            let run = run_launch(&missing, Some(Ui::Gpui), None);
            assert_eq!(
                (run.err, run.legacy),
                (format!("{NOTICE_NOT_INSTALLED}\n"), 1)
            );
        }

        /// The macOS default app with a fake `lf-desktop` (its `--handoff`
        /// exits `handoff`, `None` = like a window that stays) and a fake
        /// `open` exiting `open_code`; both append their argv to `record`.
        fn mac_app(
            home: &Path,
            help: &str,
            handoff: Option<i32>,
            open_code: i32,
        ) -> (PathBuf, PathBuf, PathBuf) {
            let exe = main_install(home, &main_info(&MAIN_INFO), MAC_EXECUTABLE);
            let record = home.join("record");
            let handoff = match handoff {
                Some(code) => format!("exit {code}"),
                None => "sleep 60".into(),
            };
            let script = format!(
                "#!/bin/sh\necho \"lf-desktop $*\" >> '{rec}'\nif [ \"$1\" = --help ]; then\n\
                 cat <<'HELP'\n{help}HELP\nexit 0\nfi\n\
                 for last; do :; done\nif [ \"$last\" = --handoff ]; then {handoff}; fi\nexit 0\n",
                rec = record.display()
            );
            std::fs::write(&exe, script).unwrap();
            make_executable(&exe);
            let open = home.join("open");
            std::fs::write(
                &open,
                format!(
                    "#!/bin/sh\necho \"open $*\" >> '{}'\nexit {open_code}\n",
                    record.display()
                ),
            )
            .unwrap();
            make_executable(&open);
            let app = exe.ancestors().nth(3).unwrap().to_path_buf();
            (app, open, record)
        }

        fn never() -> bool {
            panic!("the setup marker was read for the macOS default app")
        }

        #[test]
        fn handoff_stderr_is_replayed_only_when_the_handoff_failed() {
            // On 3 the app says "isn't open; nothing was started", untrue
            // once the launcher starts it; 0 is a quiet hand-off.
            let dir = tempfile::tempdir().unwrap();
            for (code, shown) in [
                (0, false),
                (HANDOFF_NOT_RUNNING, false),
                (1, true),
                (2, true),
            ] {
                let exe = dir.path().join(format!("lf-desktop-{code}"));
                std::fs::write(
                    &exe,
                    format!("#!/bin/sh\necho 'stdout never shown'\necho \"handoff said $1\" >&2\nexit {code}\n"),
                )
                .unwrap();
                make_executable(&exe);
                let mut replay = Vec::new();
                let argv = [exe.into_os_string(), OsString::from("--page")];
                assert_eq!(
                    handoff_to(&argv, Duration::from_secs(10), &mut replay),
                    Some(code)
                );
                let replay = String::from_utf8(replay).unwrap();
                if shown {
                    assert_eq!(replay, "handoff said --page\n", "code {code}");
                } else {
                    assert_eq!(replay, "", "code {code}");
                }
            }
        }

        #[test]
        fn default_mac_app_hands_off_then_opens_through_launchservices() {
            let _serial = serial();
            let none = env_of(&[]);
            let mac = Some(Platform::Macos);
            for (page, args) in [
                (None, ""),
                (Some("Hot Phrases"), " --page Hot Phrases"),
                (Some("Setup"), " --page Setup"),
            ] {
                let home = tempfile::tempdir().unwrap();
                let (app, open, record) = mac_app(home.path(), GOOD_HELP, Some(3), 0);
                // First run: the default app owns dictation and runs its own
                // wizard, so neither set-up check is asked.
                let selected = Launcher {
                    configured: &never,
                    set_up: &never,
                    mac_open: open,
                    ..launcher(&none, mac, Some(home.path()))
                };
                quiet_launch(run_launch(&selected, None, page));
                let opened = if args.is_empty() {
                    format!("open -a {}", app.display())
                } else {
                    format!("open -a {} --args{args}", app.display())
                };
                assert_eq!(
                    wait_lines(&record, 3),
                    [
                        "lf-desktop --help".to_string(),
                        format!("lf-desktop{args} --handoff"),
                        opened
                    ]
                );
            }
        }

        fn quiet_launch(run: Run) {
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!((run.err.as_str(), run.legacy), ("", 0));
        }

        #[test]
        fn default_mac_app_already_running_takes_the_request() {
            let _serial = serial();
            let none = env_of(&[]);
            let home = tempfile::tempdir().unwrap();
            let (_, open, record) = mac_app(home.path(), GOOD_HELP, Some(0), 0);
            for flag in [None, Some(Ui::Gpui)] {
                let selected = Launcher {
                    mac_open: open.clone(),
                    ..launcher(&none, Some(Platform::Macos), Some(home.path()))
                };
                quiet_launch(run_launch(&selected, flag, Some("Home")));
            }
            assert_eq!(
                wait_lines(&record, 4),
                [
                    "lf-desktop --help",
                    "lf-desktop --page Home --handoff",
                    "lf-desktop --help",
                    "lf-desktop --page Home --handoff"
                ]
            );
        }

        #[test]
        fn default_mac_app_failures_notice_once_then_legacy_once() {
            let _serial = serial();
            let none = env_of(&[]);
            let old = GOOD_HELP.replace("    --setup", "");
            let probe_line = "lf-desktop --help".to_string();
            let handoff_line = "lf-desktop --page Ask --handoff".to_string();
            for (help, handoff, open_code, notice, lines) in [
                (
                    GOOD_HELP,
                    Some(1),
                    0,
                    notice_main_early_exit(1),
                    vec![probe_line.clone(), handoff_line.clone()],
                ),
                (
                    GOOD_HELP,
                    Some(2),
                    0,
                    notice_main_early_exit(2),
                    vec![probe_line.clone(), handoff_line.clone()],
                ),
                (
                    old.as_str(),
                    Some(3),
                    0,
                    NOTICE_MAIN_PROBE.to_string(),
                    vec![probe_line.clone()],
                ),
                (
                    GOOD_HELP,
                    None,
                    0,
                    NOTICE_MAIN_SPAWN.to_string(),
                    vec![probe_line.clone(), handoff_line.clone()],
                ),
            ] {
                let home = tempfile::tempdir().unwrap();
                let (_, open, record) = mac_app(home.path(), help, handoff, open_code);
                let selected = Launcher {
                    mac_open: open,
                    probe_timeout: Duration::from_secs(1),
                    ..launcher(&none, Some(Platform::Macos), Some(home.path()))
                };
                let run = run_launch(&selected, None, Some("Ask"));
                assert!(run.result.is_ok(), "{:?}", run.result);
                assert_eq!((run.err, run.legacy), (format!("{notice}\n"), 1));
                assert_eq!(wait_lines(&record, lines.len()), lines);
            }
            // `open` itself fails.
            let home = tempfile::tempdir().unwrap();
            let (app, open, record) = mac_app(home.path(), GOOD_HELP, Some(3), 1);
            let selected = Launcher {
                mac_open: open,
                ..launcher(&none, Some(Platform::Macos), Some(home.path()))
            };
            let run = run_launch(&selected, None, Some("Ask"));
            assert_eq!(
                (run.err, run.legacy),
                (format!("{}\n", notice_main_early_exit(1)), 1)
            );
            assert_eq!(
                wait_lines(&record, 3),
                [
                    probe_line,
                    handoff_line,
                    format!("open -a {} --args --page Ask", app.display())
                ]
            );
        }

        #[test]
        fn mac_app_is_not_the_owner_with_an_override_or_the_python_runtime() {
            let _serial = serial();
            let home = tempfile::tempdir().unwrap();
            let (_, open, record) = mac_app(home.path(), GOOD_HELP, Some(3), 0);
            let dir = tempfile::tempdir().unwrap();
            let (exe, over_record) = fake(dir.path(), GOOD_HELP, 0);
            let mac = Some(Platform::Macos);
            let python = env_of(&[(RUNTIME_ENV, "python")]);
            let over = env_path(BIN_ENV, &exe);
            for env in [&python, &over] {
                for page in [None, Some("Setup")] {
                    let selected = Launcher {
                        mac_open: open.clone(),
                        ..unconfigured(env, mac, Some(home.path()))
                    };
                    quiet_legacy(run_launch(&selected, None, page));
                }
            }
            assert!(wait_lines(&record, 0).is_empty());
            assert!(wait_lines(&over_record, 0).is_empty());
            // A sandbox request with the owner is refused, never downgraded.
            let sandbox = env_of(&[(SANDBOX_ENV, "1")]);
            for page in [None, Some("Setup")] {
                let selected = Launcher {
                    mac_open: open.clone(),
                    ..unconfigured(&sandbox, mac, Some(home.path()))
                };
                let run = run_launch(&selected, None, page);
                assert!(run.result.is_err() && run.legacy == 0);
            }
            assert!(wait_lines(&record, 0).is_empty());
        }

        #[test]
        fn python_or_lf_hub_main_bundle_keeps_the_default_quiet() {
            let none = env_of(&[]);
            for exe in ["launcher", "lf-hub"] {
                let home = tempfile::tempdir().unwrap();
                main_install(
                    home.path(),
                    &main_info(&[
                        ("CFBundleIdentifier", MAC_BUNDLE_ID),
                        ("CFBundleExecutable", exe),
                        (MAC_RUNTIME_KEY, "rust"),
                    ]),
                    exe,
                );
                for page in [None, Some("Setup"), Some("Home")] {
                    let selected = Launcher {
                        set_up: &never,
                        ..launcher(&none, Some(Platform::Macos), Some(home.path()))
                    };
                    quiet_legacy(run_launch(&selected, None, page));
                }
            }
            // A foreign lf-desktop bundle there is noticed once (not on the
            // Setup page: not the owner, so the legacy wizard).
            let home = tempfile::tempdir().unwrap();
            main_install(
                home.path(),
                &main_info(&[
                    ("CFBundleIdentifier", "com.example.other"),
                    ("CFBundleExecutable", MAC_EXECUTABLE),
                ]),
                MAC_EXECUTABLE,
            );
            let l = launcher(&none, Some(Platform::Macos), Some(home.path()));
            let run = run_launch(&l, None, None);
            assert_eq!(
                (run.err, run.legacy),
                (format!("{NOTICE_MAIN_NOT_OWNED}\n"), 1)
            );
            quiet_legacy(run_launch(&l, None, Some("Setup")));
        }

        #[test]
        fn killed_child_reports_a_negative_code_like_python() {
            let _serial = serial();
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("die");
            std::fs::write(&exe, "#!/bin/sh\nkill -9 $$\n").unwrap();
            make_executable(&exe);
            assert_eq!(
                spawn(&[exe.into_os_string()], STARTUP_WAIT),
                Err(notice_early_exit(-9))
            );
            assert_eq!(
                spawn(&[dir.path().join("missing").into_os_string()], STARTUP_WAIT),
                Err(NOTICE_SPAWN.to_string())
            );
        }
    }
}
