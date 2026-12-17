//! Launches the native desktop app (`lf-desktop`) for `lf hub` / `lf-rs hub`.
//!
//! Discovery checks an explicit `LOCALFLOW_DESKTOP_BIN` override (must be an
//! absolute path to an executable), or the platform's owned install location:
//! - macOS: `~/Applications/LocalFlow.app` (when its `Info.plist` identifies
//!   `lf-desktop` with `LocalFlowRuntime = rust`), else
//!   `~/Applications/LocalFlow Preview.app`
//! - Linux: `~/.local/share/localflow-preview` (`MANIFEST.json`)
//! - Windows: `%LOCALAPPDATA%\Programs\LocalFlow Preview` (`MANIFEST.json`)
//!
//! Before launching, `exe --help` is probed with a bounded timeout. On macOS
//! with the default `LocalFlow.app` (the dictation owner), requests go to an
//! open window via `--handoff` first (exit 3 when none is open) and then
//! through LaunchServices (`/usr/bin/open -a <bundle> --args ...`).

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{fail, Io};

pub const BIN_ENV: &str = "LOCALFLOW_DESKTOP_BIN";
pub const SANDBOX_ENV: &str = "LOCALFLOW_SANDBOX";

pub const LINUX_ROOT: [&str; 3] = [".local", "share", "localflow-preview"];
/// Also the `MANIFEST.json` name in the Windows folder.
pub const LINUX_MANIFEST_NAME: &str = "localflow-preview";
/// Under `%LOCALAPPDATA%` (installed by `install.ps1`).
pub const WINDOWS_MAIN_ROOT: [&str; 2] = ["Programs", "LocalFlow"];
/// Legacy preview folder under `%LOCALAPPDATA%`.
pub const WINDOWS_ROOT: [&str; 2] = ["Programs", "LocalFlow Preview"];
/// The default macOS app `install.sh` installs.
pub const MAC_APP: [&str; 2] = ["Applications", "LocalFlow.app"];
pub const MAC_BUNDLE_ID: &str = "com.cortexrnd.localflow.app";
pub const MAC_EXECUTABLE: &str = "lf-desktop";
/// `= "rust"` in the bundle `install.sh` installs.
pub const MAC_RUNTIME_KEY: &str = "LocalFlowRuntime";
/// A LocalFlow Preview bundle installed by `scripts/install_gpui_preview.sh`.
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

pub const NOTICE_PLATFORM: &str = "LocalFlow desktop has no package for this platform.";
pub const NOTICE_NOT_INSTALLED: &str =
    "LocalFlow Preview isn't installed (see scripts/install_gpui_preview.sh).";
pub const NOTICE_NOT_INSTALLED_WINDOWS: &str =
    "LocalFlow Preview isn't installed (unzip the LocalFlow Preview folder into %LOCALAPPDATA%\\Programs).";
pub const NOTICE_NOT_OWNED: &str =
    "the LocalFlow Preview install location holds something the preview installer didn't install.";
pub const NOTICE_BAD_OVERRIDE: &str =
    "LOCALFLOW_DESKTOP_BIN must be an absolute path to an executable lf-desktop.";
pub const NOTICE_PROBE: &str =
    "that lf-desktop is too old (update LocalFlow Preview) or isn't LocalFlow Preview.";
pub const NOTICE_SPAWN: &str = "couldn't start LocalFlow Preview.";
pub const SANDBOX_REFUSAL: &str = "LOCALFLOW_SANDBOX is set, and `lf` opens LocalFlow \
     only on your real data. Run the desktop app directly instead: lf-desktop --sandbox \
     (Linux: localflow-preview --sandbox; macOS: open -a \"LocalFlow\" --args --sandbox).";

// The macOS default app (`~/Applications/LocalFlow.app`) says "LocalFlow".
pub const NOTICE_NOT_INSTALLED_MACOS: &str = "LocalFlow isn't installed (run install.sh).";
pub const NOTICE_MAIN_NOT_OWNED: &str =
    "~/Applications/LocalFlow.app runs lf-desktop but isn't the LocalFlow app install.sh installs.";
pub const NOTICE_MAIN_PROBE: &str =
    "that lf-desktop is too old (update LocalFlow) or isn't LocalFlow.";
pub const NOTICE_MAIN_SPAWN: &str = "couldn't start LocalFlow.";

pub fn notice_early_exit(code: i32) -> String {
    format!("LocalFlow Preview exited during startup (code {code}).")
}

pub fn notice_main_early_exit(code: i32) -> String {
    format!("LocalFlow exited during startup (code {code}).")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

/// Supported desktop package platforms.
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

pub fn not_installed_notice(key: Platform) -> &'static str {
    match key {
        Platform::Windows => NOTICE_NOT_INSTALLED_WINDOWS,
        Platform::Macos => NOTICE_NOT_INSTALLED_MACOS,
        Platform::Linux => NOTICE_NOT_INSTALLED,
    }
}

/// What a launch reads from the outside world; [`Launcher::system`] in production.
pub struct Launcher<'a> {
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    pub platform: Option<Platform>,
    pub home: Option<PathBuf>,
    pub probe_timeout: Duration,
    pub startup_wait: Duration,
    /// [`MAC_OPEN`] in production: LaunchServices for the macOS default app.
    pub mac_open: PathBuf,
}

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

impl Launcher<'static> {
    pub fn system() -> Self {
        Launcher {
            env: &process_env,
            platform: platform_key(),
            home: lf_core::home::python_home().ok(),
            probe_timeout: PROBE_TIMEOUT,
            startup_wait: STARTUP_WAIT,
            mac_open: PathBuf::from(MAC_OPEN),
        }
    }
}

impl Launcher<'_> {
    /// `LOCALAPPDATA` when it's an absolute path, else `<home>/AppData/Local`.
    pub fn local_appdata(&self, home: &Path) -> PathBuf {
        match (self.env)("LOCALAPPDATA").map(PathBuf::from) {
            Some(path) if path.is_absolute() => path,
            _ => home.join("AppData").join("Local"),
        }
    }

    fn package_root(&self, key: Platform, home: &Path) -> PathBuf {
        match key {
            Platform::Linux => LINUX_ROOT.iter().fold(home.to_path_buf(), |p, s| p.join(s)),
            Platform::Macos => mac_root(home).0,
            Platform::Windows => {
                let appdata = self.local_appdata(home);
                let main = WINDOWS_MAIN_ROOT
                    .iter()
                    .fold(appdata.clone(), |p, s| p.join(s));
                if main.symlink_metadata().is_ok() {
                    main
                } else {
                    WINDOWS_ROOT.iter().fold(appdata, |p, s| p.join(s))
                }
            }
        }
    }

    /// True when the selected candidate is the macOS default app installed by
    /// `install.sh` (`~/Applications/LocalFlow.app`), never with an override.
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
                let main = MAC_APP.iter().fold(home.to_path_buf(), |p, s| p.join(s));
                main_candidate(&main) && owned_install(Platform::Macos, &main, true).is_ok()
            })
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

    /// Launch `lf-desktop` directly, or return an actionable error if it is
    /// missing, invalid, or fails to start.
    pub fn launch(&self, page: Option<&str>, _io: &mut Io<'_>) -> Result<()> {
        if self.sandbox_requested() {
            return fail(SANDBOX_REFUSAL);
        }
        let owner = self.native_owner();
        let exe = match self.find_desktop() {
            Ok(exe) => exe,
            Err(notice) => return fail(notice),
        };
        if !probe(&exe, self.probe_timeout) {
            return fail(if owner {
                NOTICE_MAIN_PROBE
            } else {
                NOTICE_PROBE
            });
        }
        let argv = desktop_argv(&exe, page);
        let started = if owner {
            open_main(&argv, &self.mac_open, self.probe_timeout, self.startup_wait)
        } else {
            spawn(&argv, self.startup_wait)
        };
        match started {
            Ok(()) => Ok(()),
            Err(notice) => fail(notice),
        }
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

/// A regular file the user may execute (`access(X_OK)` on Unix).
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

/// Binary (`bplist00`) or XML starting `<?xml`/`<plist`.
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

/// A bundle's non-symlink, bounded `Info.plist`.
fn mac_info(app: &Path) -> Option<plist::Dictionary> {
    small_regular_file(&app.join("Contents").join("Info.plist")).and_then(|raw| plist_dict(&raw))
}

fn info_string<'a>(info: &'a plist::Dictionary, key: &str) -> Option<&'a str> {
    info.get(key).and_then(|v| v.as_string())
}

/// A LocalFlow Preview bundle: the preview bundle id.
fn mac_owned(app: &Path) -> bool {
    mac_info(app)
        .is_some_and(|info| info_string(&info, "CFBundleIdentifier") == Some(MAC_PREVIEW_BUNDLE_ID))
}

/// True when `~/Applications/LocalFlow.app` holds an `lf-desktop` bundle.
fn main_candidate(app: &Path) -> bool {
    mac_info(app)
        .is_some_and(|info| info_string(&info, "CFBundleExecutable") == Some(MAC_EXECUTABLE))
}

/// Owned macOS default app: our bundle id, `lf-desktop`, and `LocalFlowRuntime=rust`.
fn main_owned(app: &Path) -> bool {
    mac_info(app).is_some_and(|info| {
        info_string(&info, "CFBundleExecutable") == Some(MAC_EXECUTABLE)
            && info_string(&info, "CFBundleIdentifier") == Some(MAC_BUNDLE_ID)
            && info_string(&info, MAC_RUNTIME_KEY) == Some("rust")
    })
}

/// `(root, main)`: the default app when it's an `lf-desktop` candidate, else
/// the Preview path.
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

/// The package's `lf-desktop` under its `root`, only if its metadata says it's
/// ours; `main` is the macOS default app (else a Preview bundle there).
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

/// Verify `lf-desktop --help` advertises `--page <PAGE>`, `--setup`, and the
/// launch-status marker.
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

/// Negative signal numbers for a killed child on Unix, else exit code.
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

/// Run `argv + [--handoff]` and return its exit status (`None`: it didn't run,
/// or hung and was killed). `--handoff` never opens a window; only this run is
/// ever killed.
pub fn handoff(argv: &[OsString], timeout: Duration) -> Option<i32> {
    handoff_to(argv, timeout, &mut std::io::stderr().lock())
}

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
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// LaunchServices start of `app`, as Finder does.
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

/// Hand the request to the running macOS default app, else start it through
/// LaunchServices (so it isn't attributed to this terminal).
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

fn spawn_worded(argv: &[OsString], wait: Duration, main: bool) -> Result<(), String> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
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

    const GOOD_HELP: &str = "lf-desktop — LocalFlow native desktop app\n\n\
        OPTIONS:\n    --page <PAGE>      Open a page\n    --setup            Open the setup wizard\n\n\
        EXIT STATUS (launch-status: 1):\n    0   closed or handed off\n";

    type Env = Box<dyn Fn(&str) -> Option<OsString>>;

    fn env_of(pairs: &[(&str, &str)]) -> Env {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), OsString::from(v)))
            .collect();
        Box::new(move |name| map.get(name).cloned())
    }

    fn launcher<'a>(env: &'a Env, platform: Option<Platform>, home: Option<&Path>) -> Launcher<'a> {
        Launcher {
            env: &**env,
            platform,
            home: home.map(Path::to_path_buf),
            probe_timeout: PROBE_TIMEOUT,
            startup_wait: STARTUP_WAIT,
            mac_open: PathBuf::from(MAC_OPEN),
        }
    }

    fn run_launch(launcher: &Launcher<'_>, page: Option<&str>) -> Result<()> {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut clipboard = FakeClipboard::default();
        let mut io = Io {
            out: &mut out,
            err: &mut err,
            input: &mut input,
            clipboard: &mut clipboard,
            server_url: None,
            terminal: false,
        };
        launcher.launch(page, &mut io)
    }

    #[test]
    fn plist_reader_accepts_a_utf8_bom_and_binary_plists() {
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
            <key>CFBundleExecutable</key><string>lf-desktop</string></dict></plist>";
        let mut with_bom = b"\xef\xbb\xbf".to_vec();
        with_bom.extend_from_slice(xml);
        for raw in [xml.as_slice(), with_bom.as_slice()] {
            let info = plist_dict(raw).expect("XML Info.plist, with or without BOM");
            assert_eq!(info_string(&info, "CFBundleExecutable"), Some("lf-desktop"));
        }
        assert!(plist_dict(b"\xef\xbb\xbfnot a plist").is_none());
    }

    #[test]
    fn help_interface_requires_identity_flags_and_marker() {
        assert!(help_has_interface(GOOD_HELP));
        assert!(!help_has_interface(
            "lf-desktop-extra\n    --page <PAGE>\n    --setup\nEXIT STATUS (launch-status: 1):\n"
        ));
        assert!(!help_has_interface(
            "lf-desktop\n    --page <PAGE>\nEXIT STATUS (launch-status: 1):\n"
        ));
        assert!(!help_has_interface(
            "lf-desktop\n    --page <PAGE>\n    --setup\n"
        ));
    }

    #[test]
    fn discovery_checks_platform_override_and_owned_installs() {
        let dir = tempfile::tempdir().unwrap();
        let empty = env_of(&[]);

        // Unsupported platform.
        assert_eq!(
            launcher(&empty, None, Some(dir.path())).find_desktop(),
            Err(NOTICE_PLATFORM)
        );
        // Missing installs report platform-specific instructions.
        assert_eq!(
            launcher(&empty, Some(Platform::Linux), Some(dir.path())).find_desktop(),
            Err(NOTICE_NOT_INSTALLED)
        );
        assert_eq!(
            launcher(&empty, Some(Platform::Macos), Some(dir.path())).find_desktop(),
            Err(NOTICE_NOT_INSTALLED_MACOS)
        );
        assert_eq!(
            launcher(&empty, Some(Platform::Windows), Some(dir.path())).find_desktop(),
            Err(NOTICE_NOT_INSTALLED_WINDOWS)
        );
        // Relative override is rejected.
        let rel = env_of(&[(BIN_ENV, "lf-desktop")]);
        assert_eq!(
            launcher(&rel, Some(Platform::Linux), Some(dir.path())).find_desktop(),
            Err(NOTICE_BAD_OVERRIDE)
        );
        // Unowned install directory is rejected.
        let linux_root = dir.path().join(".local/share/localflow-preview");
        std::fs::create_dir_all(linux_root.join("bin")).unwrap();
        assert_eq!(
            launcher(&empty, Some(Platform::Linux), Some(dir.path())).find_desktop(),
            Err(NOTICE_NOT_OWNED)
        );
        // Sandbox env refuses launch before probing.
        let sandbox = env_of(&[(SANDBOX_ENV, "1")]);
        let err = run_launch(
            &launcher(&sandbox, Some(Platform::Linux), Some(dir.path())),
            None,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, SANDBOX_REFUSAL);
    }

    #[test]
    fn mac_owner_recognizes_installed_default_app_and_rejects_unowned_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Applications/LocalFlow.app");
        let contents = app.join("Contents");
        let exe = contents.join("MacOS/lf-desktop");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let write_plist = |pairs: &[(&str, &str)]| {
            let mut dict = plist::Dictionary::new();
            for (k, v) in pairs {
                dict.insert((*k).into(), plist::Value::String((*v).into()));
            }
            plist::to_file_xml(contents.join("Info.plist"), &plist::Value::Dictionary(dict))
                .unwrap();
        };

        let empty = env_of(&[]);
        // Missing LocalFlowRuntime=rust: candidate is seen, but ownership check fails.
        write_plist(&[
            ("CFBundleIdentifier", MAC_BUNDLE_ID),
            ("CFBundleExecutable", MAC_EXECUTABLE),
        ]);
        let l = launcher(&empty, Some(Platform::Macos), Some(dir.path()));
        assert!(!l.native_owner());
        assert_eq!(l.find_desktop(), Err(NOTICE_MAIN_NOT_OWNED));

        // Full owned default macOS app.
        write_plist(&[
            ("CFBundleIdentifier", MAC_BUNDLE_ID),
            ("CFBundleExecutable", MAC_EXECUTABLE),
            (MAC_RUNTIME_KEY, "rust"),
        ]);
        assert!(l.native_owner());
        assert_eq!(l.find_desktop(), Ok(exe.clone()));

        // Explicit LOCALFLOW_DESKTOP_BIN disables owner mode.
        let over = env_of(&[(BIN_ENV, exe.to_str().unwrap())]);
        let l_over = launcher(&over, Some(Platform::Macos), Some(dir.path()));
        assert!(!l_over.native_owner());
        assert_eq!(l_over.find_desktop(), Ok(exe));
    }

    #[cfg(unix)]
    #[test]
    fn launch_probes_and_spawns_or_hands_off_on_macos() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("calls.txt");
        let open_record = dir.path().join("open.txt");
        let app = dir.path().join("Applications/LocalFlow.app");
        let exe = app.join("Contents/MacOS/lf-desktop");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let mut dict = plist::Dictionary::new();
        dict.insert("CFBundleIdentifier".into(), MAC_BUNDLE_ID.into());
        dict.insert("CFBundleExecutable".into(), MAC_EXECUTABLE.into());
        dict.insert(MAC_RUNTIME_KEY.into(), "rust".into());
        plist::to_file_xml(
            app.join("Contents/Info.plist"),
            &plist::Value::Dictionary(dict),
        )
        .unwrap();
        // Returns 3 for --handoff (not running), so open_main invokes mac_open.
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n\
                 if [ \"$1\" = --help ]; then printf '%s' '{GOOD_HELP}'; exit 0; fi\n\
                 for a in \"$@\"; do if [ \"$a\" = --handoff ]; then exit 3; fi; done\n\
                 exit 0\n",
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_open = dir.path().join("fake-open");
        std::fs::write(
            &fake_open,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nexit 0\n",
                open_record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_open, std::fs::Permissions::from_mode(0o755)).unwrap();

        let empty = env_of(&[]);
        let mut l = launcher(&empty, Some(Platform::Macos), Some(dir.path()));
        l.mac_open = fake_open;
        run_launch(&l, Some("History")).unwrap();

        let calls: Vec<String> = std::fs::read_to_string(&record)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(calls, ["--help", "--page History --handoff"]);
        let opened = std::fs::read_to_string(&open_record).unwrap();
        assert!(opened.contains("-a "));
        assert!(opened.contains("--args --page History"));
    }
}
