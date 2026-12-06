//! Resolve the login-agent helper only for an installed native bundle.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub fn uninstall(path: &Path, bootout: impl FnOnce()) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    bootout();
    Ok(())
}

/// Opt out of start on login without stopping the running job: remove the
/// agent file, then `disable` its label so launchd skips it at the next login.
/// Unlike [`uninstall`] this never boots the job out, because the job may be
/// the calling app. A failed `disable` is reported, but the file is gone.
pub fn disable_autostart(
    path: &Path,
    disable: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    disable()
}

/// Arguments for the bundled helper enabling start on login from the running
/// app. Passing its PID makes the helper keep that process running and defer
/// loading the agent to the next login, so no second copy starts now.
pub fn install_rust_args(helper: &Path, exe: &Path, running_pid: u32) -> Vec<OsString> {
    vec![
        helper.into(),
        "install-rust".into(),
        exe.into(),
        running_pid.to_string().into(),
    ]
}

/// Arguments for the bundled helper's non-stopping opt-out.
pub fn disable_autostart_args(helper: &Path) -> Vec<OsString> {
    vec![helper.into(), "disable-autostart".into()]
}

/// The executable names of the native app bundle: the legacy AppKit Hub
/// (`lf-hub`) and the GPUI app (`lf-desktop`).
pub const NATIVE_EXECUTABLES: [&str; 2] = ["lf-hub", "lf-desktop"];

/// The login-agent helper of the native bundle `exe` runs from, if any:
/// `<App>.app/Contents/MacOS/<exe>` with `Contents/Info.plist`. For `lf-hub`
/// that layout is enough (the installer always bundles the helper). For
/// `lf-desktop` the helper file must exist too: only the default macOS app
/// ships it, so a `LocalFlow Preview.app` or a `cargo run` build never
/// manages the login agent.
pub fn bundled_helper(exe: &Path) -> Option<PathBuf> {
    let name = exe.file_name()?;
    if !NATIVE_EXECUTABLES.iter().any(|known| name == *known)
        || exe.parent()?.file_name()? != "MacOS"
    {
        return None;
    }
    let contents = exe.parent()?.parent()?;
    if contents.file_name()? != "Contents" || contents.parent()?.extension()? != "app" {
        return None;
    }
    if !contents.join("Info.plist").is_file() {
        return None;
    }
    let helper = contents.join("Resources/macos_launchagent.sh");
    if name == "lf-desktop" && !helper.is_file() {
        return None;
    }
    Some(helper)
}

/// After setup saved: make start on login match `wanted`, with the rule of
/// [`crate::setup_flow::apply`] — install when wanted, otherwise opt out
/// (never a stopping uninstall) only when an agent is there.
pub fn sync_start_on_login(
    wanted: bool,
    agent: &dyn crate::setup_flow::LaunchAgent,
) -> Result<(), String> {
    if wanted {
        agent.install()
    } else if agent.status()? != "not installed" {
        agent.disable_autostart()
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub use native::NativeLaunchAgent;

/// The real macOS login agent (`~/Library/LaunchAgents/com.cortexrnd.localflow.plist`).
#[cfg(target_os = "macos")]
mod native {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use anyhow::Result;

    use crate::setup_flow::LaunchAgent;

    const AGENT_LABEL: &str = "com.cortexrnd.localflow";

    /// `launchctl` for this user's login agent. From a native bundle it goes
    /// through the bundled helper (which handles both executables); otherwise
    /// it writes an agent for the `localflow` runtime executable.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct NativeLaunchAgent;

    impl NativeLaunchAgent {
        fn plist_path() -> Result<std::path::PathBuf> {
            Ok(lf_core::home::python_home()?
                .join("Library/LaunchAgents")
                .join(format!("{AGENT_LABEL}.plist")))
        }

        fn target() -> String {
            // SAFETY: getuid only reads the process's real user id.
            let uid = unsafe { libc::getuid() };
            format!("gui/{uid}/{AGENT_LABEL}")
        }

        fn xml(text: &str) -> String {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        }
    }

    impl LaunchAgent for NativeLaunchAgent {
        fn status(&self) -> std::result::Result<String, String> {
            let path = Self::plist_path().map_err(|error| error.to_string())?;
            if !path.exists() {
                return Ok("not installed".into());
            }
            let result = Command::new("launchctl")
                .args(["print", &Self::target()])
                .output()
                .map_err(|error| error.to_string())?;
            if !result.status.success() {
                return Ok(format!("not loaded ({AGENT_LABEL})"));
            }
            let output = String::from_utf8_lossy(&result.stdout);
            if output.contains("state = running") {
                Ok(format!("running ({AGENT_LABEL})"))
            } else {
                Ok(format!("loaded, not running ({AGENT_LABEL})"))
            }
        }

        fn install(&self) -> std::result::Result<(), String> {
            let current = std::env::current_exe().map_err(|error| error.to_string())?;
            if let Some(helper) = super::bundled_helper(&current) {
                // Called from this running app: the helper keeps this process
                // running and defers loading the agent to the next login.
                let result = Command::new("/bin/bash")
                    .args(super::install_rust_args(
                        &helper,
                        &current,
                        std::process::id(),
                    ))
                    .output()
                    .map_err(|error| error.to_string())?;
                return if result.status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "Rust LaunchAgent install failed: {}",
                        String::from_utf8_lossy(&result.stderr).trim()
                    ))
                };
            }
            let path = Self::plist_path().map_err(|error| error.to_string())?;
            let parent = path
                .parent()
                .ok_or("launch agent has no parent directory")?;
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            let logs = lf_core::home::localflow_dir();
            std::fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
            let sibling = std::env::current_exe()
                .map_err(|error| error.to_string())?
                .with_file_name("localflow");
            let exe = std::iter::once(sibling)
                .chain(
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                        .map(|directory| directory.join("localflow")),
                )
                .find(|path| {
                    path.metadata().is_ok_and(|metadata| {
                        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                    })
                })
                .ok_or(
                    "The localflow runtime executable is not installed; cannot enable start on login.",
                )?;
            let plist = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{AGENT_LABEL}</string><key>ProgramArguments</key><array><string>{}</string></array><key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>LimitLoadToSessionType</key><string>Aqua</string><key>StandardOutPath</key><string>{}</string><key>StandardErrorPath</key><string>{}</string></dict></plist>\n",
                Self::xml(&exe.to_string_lossy()),
                Self::xml(&logs.join("agent.out.log").to_string_lossy()),
                Self::xml(&logs.join("agent.err.log").to_string_lossy()),
            );
            std::fs::write(&path, plist).map_err(|error| error.to_string())?;
            let _ = Command::new("launchctl")
                .args(["bootout", &Self::target()])
                .output();
            // Clear a disable override left by `disable_autostart`.
            let _ = Command::new("launchctl")
                .args(["enable", &Self::target()])
                .output();
            // SAFETY: getuid only reads the process's real user id.
            let domain = format!("gui/{}", unsafe { libc::getuid() });
            let result = Command::new("launchctl")
                .arg("bootstrap")
                .arg(domain)
                .arg(&path)
                .output()
                .map_err(|error| error.to_string())?;
            if result.status.success() {
                return Ok(());
            }
            let bootstrap_error = String::from_utf8_lossy(&result.stderr).trim().to_string();
            let fallback = Command::new("launchctl")
                .arg("load")
                .arg("-w")
                .arg(&path)
                .output()
                .map_err(|error| error.to_string())?;
            if fallback.status.success() {
                Ok(())
            } else {
                let load_error = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
                Err(format!(
                    "launchctl bootstrap failed: {bootstrap_error}; launchctl load fallback also failed: {load_error}"
                ))
            }
        }

        fn uninstall(&self) -> std::result::Result<(), String> {
            let path = Self::plist_path().map_err(|error| error.to_string())?;
            super::uninstall(&path, || {
                let _ = Command::new("launchctl")
                    .args(["bootout", &Self::target()])
                    .output();
            })
            .map_err(|error| error.to_string())
        }

        fn disable_autostart(&self) -> std::result::Result<(), String> {
            let current = std::env::current_exe().map_err(|error| error.to_string())?;
            if let Some(helper) = super::bundled_helper(&current) {
                let result = Command::new("/bin/bash")
                    .args(super::disable_autostart_args(&helper))
                    .output()
                    .map_err(|error| error.to_string())?;
                return if result.status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "Disabling start on login failed: {}",
                        String::from_utf8_lossy(&result.stderr).trim()
                    ))
                };
            }
            let path = Self::plist_path().map_err(|error| error.to_string())?;
            super::disable_autostart(&path, || {
                let result = Command::new("launchctl")
                    .args(["disable", &Self::target()])
                    .output()
                    .map_err(|error| error.to_string())?;
                if result.status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "launchctl disable failed: {}",
                        String::from_utf8_lossy(&result.stderr).trim()
                    ))
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_removes_plist_before_bootout_and_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agent.plist");
        std::fs::write(&path, "plist").unwrap();
        for _ in 0..2 {
            let called = std::cell::Cell::new(false);
            uninstall(&path, || {
                assert!(!path.exists());
                called.set(true);
            })
            .unwrap();
            assert!(called.get());
        }
    }

    #[test]
    fn uninstall_does_not_bootout_when_plist_removal_fails() {
        let root = tempfile::tempdir().unwrap();
        assert!(uninstall(root.path(), || panic!("bootout before successful removal")).is_err());
    }

    #[test]
    fn disable_autostart_removes_plist_then_disables_without_bootout() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agent.plist");
        std::fs::write(&path, "plist").unwrap();
        for _ in 0..2 {
            let disabled = std::cell::Cell::new(false);
            disable_autostart(&path, || {
                assert!(!path.exists(), "the agent file goes first");
                disabled.set(true);
                Ok(())
            })
            .unwrap();
            assert!(disabled.get());
        }
    }

    #[test]
    fn disable_autostart_reports_failures_and_skips_disable_when_removal_fails() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agent.plist");
        std::fs::write(&path, "plist").unwrap();
        let error = disable_autostart(&path, || Err("launchctl denied".into())).unwrap_err();
        assert_eq!(error, "launchctl denied");
        assert!(!path.exists());
        // A directory cannot be removed as a file: nothing is disabled.
        assert!(disable_autostart(root.path(), || panic!("disabled before removal")).is_err());
    }

    #[test]
    fn helper_arguments_keep_the_running_app_alive() {
        let helper = Path::new("/A.app/Contents/Resources/macos_launchagent.sh");
        let exe = Path::new("/A.app/Contents/MacOS/lf-hub");
        assert_eq!(
            install_rust_args(helper, exe, 4242),
            vec![
                OsString::from(helper),
                "install-rust".into(),
                exe.into(),
                "4242".into()
            ]
        );
        assert_eq!(
            disable_autostart_args(helper),
            vec![OsString::from(helper), "disable-autostart".into()]
        );
    }

    #[test]
    fn only_native_bundle_layout_selects_the_bundled_helper() {
        let root = tempfile::tempdir().unwrap();
        let contents = root.path().join("Application & Test.app/Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        let exe = contents.join("MacOS/lf-hub");
        assert_eq!(bundled_helper(&exe), None);
        std::fs::write(contents.join("Info.plist"), "plist").unwrap();
        assert_eq!(
            bundled_helper(&exe),
            Some(contents.join("Resources/macos_launchagent.sh"))
        );
        assert_eq!(bundled_helper(&contents.join("MacOS/localflow")), None);
        assert_eq!(bundled_helper(&root.path().join("release/lf-hub")), None);
        assert_eq!(bundled_helper(Path::new("lf-hub")), None);
    }

    #[test]
    fn the_gpui_app_selects_the_helper_only_when_its_bundle_ships_it() {
        let root = tempfile::tempdir().unwrap();
        let contents = root.path().join("LocalFlow.app/Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        let exe = contents.join("MacOS/lf-desktop");
        assert_eq!(bundled_helper(&exe), None, "no Info.plist");
        std::fs::write(contents.join("Info.plist"), "plist").unwrap();
        // A Preview bundle (or any bundle without the helper) never manages
        // the login agent.
        assert_eq!(bundled_helper(&exe), None, "helper absent");
        std::fs::create_dir_all(contents.join("Resources")).unwrap();
        let helper = contents.join("Resources/macos_launchagent.sh");
        std::fs::write(&helper, "#!/bin/bash\n").unwrap();
        assert_eq!(bundled_helper(&exe), Some(helper.clone()));
        // A directory named like the helper is not the helper.
        std::fs::remove_file(&helper).unwrap();
        std::fs::create_dir(&helper).unwrap();
        assert_eq!(bundled_helper(&exe), None);
        // The rest of the layout rules are the same as for `lf-hub`.
        assert_eq!(bundled_helper(&contents.join("MacOS/localflow")), None);
        assert_eq!(
            bundled_helper(&root.path().join("release/lf-desktop")),
            None
        );
        assert_eq!(bundled_helper(Path::new("lf-desktop")), None);
        let not_app = root.path().join("LocalFlow/Contents");
        std::fs::create_dir_all(not_app.join("MacOS")).unwrap();
        std::fs::create_dir_all(not_app.join("Resources")).unwrap();
        std::fs::write(not_app.join("Info.plist"), "plist").unwrap();
        std::fs::write(not_app.join("Resources/macos_launchagent.sh"), "").unwrap();
        assert_eq!(bundled_helper(&not_app.join("MacOS/lf-desktop")), None);
    }

    #[test]
    fn login_sync_follows_the_setup_apply_rule() {
        use crate::setup_flow::FakeLaunchAgent;
        let agent = FakeLaunchAgent::new("not installed");
        sync_start_on_login(true, &agent).unwrap();
        assert_eq!(agent.calls(), vec!["install"]);
        let agent = FakeLaunchAgent::new("not installed");
        sync_start_on_login(false, &agent).unwrap();
        assert_eq!(agent.calls(), vec!["status"], "nothing to opt out of");
        let agent = FakeLaunchAgent::new("running (com.cortexrnd.localflow)");
        sync_start_on_login(false, &agent).unwrap();
        assert_eq!(
            agent.calls(),
            vec!["status", "disable_autostart"],
            "opting out never stops the running app"
        );
        let agent = FakeLaunchAgent::failing("launchctl missing");
        assert_eq!(
            sync_start_on_login(false, &agent).unwrap_err(),
            "launchctl missing"
        );
        assert_eq!(agent.calls(), vec!["status"]);
    }
}
