//! The three launch facts that decide what may run in this window.
//!
//! - `sandbox`: `--sandbox`. Every backend is an in-memory fake; nothing
//!   native (microphone, keyboard listener, engine, HTTP server, keyring)
//!   is ever started, whatever else was requested.
//! - `runtime_compiled`: the `runtime` cargo feature (forwards to
//!   `lf-ui/runtime`): speech-model inspection/download/delete, the setup
//!   trial and the in-window engine exist in this binary.
//! - `engine_requested`: `--engine`. Even then the engine only starts when
//!   the user presses Start on Home.
//! - `owner`: this process is the default macOS app (see [`owns_dictation`]).
//!   It owns dictation like `lf-hub` did: the engine exists without
//!   `--engine` and starts by itself once LocalFlow is set up, closing the
//!   window hides the app, and setup manages start at login.
//!
//! Any other launch is a front end only: no capture outside an explicit
//! setup microphone test, no global keys, no engine, no embedded server.

use std::path::Path;

/// How to get a runtime-enabled build.
pub const REBUILD: &str =
    "cargo build --manifest-path rust/lf-desktop/Cargo.toml --release --features runtime";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub sandbox: bool,
    pub runtime_compiled: bool,
    pub engine_requested: bool,
    /// The default macOS app, which owns dictation. Never in the sandbox or
    /// without the runtime feature (see [`Capabilities::with_owner`]).
    pub owner: bool,
}

/// Whether the executable at `exe` is the default macOS app: `lf-desktop`
/// inside `<App>.app/Contents/MacOS/` of a bundle that ships the login-agent
/// helper (`Contents/Resources/macos_launchagent.sh`). Only `install.sh`'s
/// bundle does; a `LocalFlow Preview.app`, a Linux/Windows build and a
/// `cargo run` binary are not owners.
pub fn owns_dictation(exe: &Path, macos: bool) -> bool {
    macos
        && exe.file_name().is_some_and(|name| name == "lf-desktop")
        && lf_ui::launch_agent::bundled_helper(exe).is_some()
}

/// [`owns_dictation`] for this process.
pub fn this_process_owns_dictation() -> bool {
    std::env::current_exe().is_ok_and(|exe| owns_dictation(&exe, cfg!(target_os = "macos")))
}

/// Start dictation by itself after launch: only the owner, only once
/// LocalFlow is set up, and not while the window opens setup.
pub fn autostart(owner: bool, configured: bool, opens_setup: bool) -> bool {
    owner && configured && !opens_setup
}

/// The configured owner launched into setup (`lf setup`, `--page setup`)
/// starts dictation when the wizard closes without Apply (Apply starts it
/// itself), so closing setup never leaves the owner idle.
pub fn autostart_after_setup(owner: bool, configured: bool, opens_setup: bool) -> bool {
    owner && configured && opens_setup
}

/// How a stop (close, quit or a termination signal) ends once its bounded
/// waits are over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopEnd {
    /// Close the window or quit.
    Finish,
    /// Keep the window open and explain what didn't stop.
    Problem,
}

/// A SIGTERM (upgrade, `launchctl bootout`, logout) always finishes after
/// the bounded stop; nobody is there to answer a dialog.
pub fn stop_end(
    terminating: bool,
    jobs_stopped: bool,
    engine_done: bool,
    late_work: bool,
) -> StopEnd {
    if terminating || (jobs_stopped && engine_done && !late_work) {
        StopEnd::Finish
    } else {
        StopEnd::Problem
    }
}

/// What closing the window (titlebar, Cmd+W) or quitting does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// Hide the app; the window, menu bar item and engine keep running.
    Hide,
    /// Today's path: check for unsaved work, stop what this window
    /// started, then close the window (or quit).
    Stop,
}

/// The owner hides on a window close; Quit (and every non-owner close)
/// stops as before. While a stop is running nothing hides: the window
/// stays up for the stop (and any "hasn't finished stopping" dialog), and
/// the stop path refuses the close itself.
pub fn close_action(owner: bool, quit: bool, stopping: bool) -> CloseAction {
    if owner && !quit && !stopping {
        CloseAction::Hide
    } else {
        CloseAction::Stop
    }
}

/// Whether this process can be running with no visible window -- the owner
/// after a close (it hides), or a `--background` start -- so a reopen or a
/// hand-off must activate the app itself, not only raise the window.
pub fn resident(owner: bool, background: bool) -> bool {
    owner || background
}

impl Capabilities {
    pub fn new(sandbox: bool, engine_requested: bool) -> Self {
        Capabilities {
            sandbox,
            runtime_compiled: cfg!(feature = "runtime"),
            engine_requested,
            owner: false,
        }
    }

    /// Mark the owner (the default macOS app). Ignored in the sandbox and
    /// in a build without the runtime feature.
    pub fn with_owner(self, owner: bool) -> Self {
        Capabilities {
            owner: owner && self.runtime_compiled && !self.sandbox,
            ..self
        }
    }

    /// Engine controls are shown (Start/Stop on Home).
    pub fn engine_allowed(&self) -> bool {
        self.runtime_compiled && !self.sandbox && (self.engine_requested || self.owner)
    }

    /// This app manages start at login (setup's choice, the Settings switch).
    pub fn manages_login(&self) -> bool {
        self.owner && self.runtime_compiled && !self.sandbox
    }

    /// Native speech operations (inspect/download/delete/trial) are real.
    pub fn native_speech(&self) -> bool {
        self.runtime_compiled && !self.sandbox
    }

    /// The real microphone may be opened (only after an explicit click).
    pub fn real_microphone(&self) -> bool {
        !self.sandbox
    }

    /// One line explaining what this window does about dictation.
    pub fn engine_note(&self) -> &'static str {
        if self.sandbox {
            "Sandbox: no microphone, shortcut listener or engine is used; runtime states are simulated."
        } else if self.engine_allowed() && self.owner {
            "LocalFlow runs dictation in this app. It starts by itself once LocalFlow is set up."
        } else if self.engine_allowed() {
            "This window can run dictation itself. Press Start to begin; nothing starts on its own."
        } else if self.runtime_compiled {
            "This window isn't handling dictation. Relaunch with `--engine` to run it here."
        } else {
            "This build can't run dictation itself; it shows the status of the LocalFlow runtime."
        }
    }

    /// Why native speech work isn't possible here, with the next step.
    pub fn native_speech_reason(&self) -> Option<String> {
        if self.sandbox || self.runtime_compiled {
            None
        } else {
            Some(format!(
                "This build has no speech engine or model downloader. Rebuild with `--features runtime` ({REBUILD}) or use `lf setup`."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_controls_need_compiled_requested_and_not_sandbox() {
        for sandbox in [false, true] {
            for compiled in [false, true] {
                for requested in [false, true] {
                    let caps = Capabilities {
                        sandbox,
                        runtime_compiled: compiled,
                        engine_requested: requested,
                        owner: false,
                    };
                    assert_eq!(
                        caps.engine_allowed(),
                        compiled && requested && !sandbox,
                        "{caps:?}"
                    );
                    assert!(!caps.manages_login(), "{caps:?}");
                    if sandbox {
                        assert!(!caps.native_speech() && !caps.real_microphone());
                        assert!(caps.engine_note().contains("Sandbox"));
                    }
                    if !compiled && !sandbox {
                        assert!(caps
                            .native_speech_reason()
                            .unwrap()
                            .contains("--features runtime"));
                    }
                }
            }
        }
        assert_eq!(
            Capabilities::new(false, false).runtime_compiled,
            cfg!(feature = "runtime")
        );
        assert!(!Capabilities::new(false, true).owner, "never implied");
    }

    #[test]
    fn the_owner_runs_the_engine_without_engine_but_never_in_the_sandbox() {
        for sandbox in [false, true] {
            for compiled in [false, true] {
                for requested in [false, true] {
                    let caps = Capabilities {
                        sandbox,
                        runtime_compiled: compiled,
                        engine_requested: requested,
                        owner: false,
                    }
                    .with_owner(true);
                    assert_eq!(caps.owner, compiled && !sandbox, "{caps:?}");
                    assert_eq!(caps.engine_allowed(), compiled && !sandbox, "{caps:?}");
                    assert_eq!(caps.manages_login(), compiled && !sandbox, "{caps:?}");
                    if caps.owner {
                        assert!(caps.engine_note().contains("starts by itself"));
                    }
                }
            }
        }
        // `with_owner(false)` leaves a non-owner exactly as it was.
        for requested in [false, true] {
            let before = Capabilities::new(false, requested);
            assert_eq!(before.with_owner(false), before);
        }
        // A non-owner's notes are unchanged.
        let plain = Capabilities {
            sandbox: false,
            runtime_compiled: true,
            engine_requested: true,
            owner: false,
        };
        assert_eq!(
            plain.engine_note(),
            "This window can run dictation itself. Press Start to begin; nothing starts on its own."
        );
    }

    #[test]
    fn only_lf_desktop_in_a_bundle_with_the_helper_owns_dictation() {
        let root = tempfile::tempdir().unwrap();
        let bundle = |name: &str, exe: &str, plist: bool, helper: bool| {
            let contents = root.path().join(name).join("Contents");
            std::fs::create_dir_all(contents.join("MacOS")).unwrap();
            std::fs::create_dir_all(contents.join("Resources")).unwrap();
            if plist {
                std::fs::write(contents.join("Info.plist"), "plist").unwrap();
            }
            if helper {
                std::fs::write(
                    contents.join("Resources/macos_launchagent.sh"),
                    "#!/bin/bash\n",
                )
                .unwrap();
            }
            let exe = contents.join("MacOS").join(exe);
            std::fs::write(&exe, "").unwrap();
            exe
        };
        let main = bundle("LocalFlow.app", "lf-desktop", true, true);
        let preview = bundle("LocalFlow Preview.app", "lf-desktop", true, false);
        let hub = bundle("Hub.app", "lf-hub", true, true);
        let no_plist = bundle("Bare.app", "lf-desktop", false, true);
        let not_app = bundle("Folder", "lf-desktop", true, true);
        let table: [(&Path, bool, bool); 8] = [
            (&main, true, true),
            (&main, false, false),
            (&preview, true, false),
            (&hub, true, false),
            (&no_plist, true, false),
            (&not_app, true, false),
            (Path::new("lf-desktop"), true, false),
            (Path::new("/usr/local/bin/lf-desktop"), true, false),
        ];
        for (exe, macos, want) in table {
            assert_eq!(
                owns_dictation(exe, macos),
                want,
                "{} macos={macos}",
                exe.display()
            );
        }
        // The test binary itself is never an owner.
        assert!(!this_process_owns_dictation());
    }

    #[test]
    fn only_a_configured_owner_starts_dictation_by_itself() {
        for owner in [false, true] {
            for configured in [false, true] {
                for setup in [false, true] {
                    assert_eq!(
                        autostart(owner, configured, setup),
                        owner && configured && !setup,
                        "owner={owner} configured={configured} setup={setup}"
                    );
                }
            }
        }
        // No implicit start for anyone but the owner.
        assert!(!autostart(false, true, false));
    }

    #[test]
    fn a_configured_owner_opened_on_setup_starts_when_setup_closes() {
        for owner in [false, true] {
            for configured in [false, true] {
                for setup in [false, true] {
                    let now = autostart(owner, configured, setup);
                    let later = autostart_after_setup(owner, configured, setup);
                    assert_eq!(later, owner && configured && setup);
                    // Never both: one start per launch.
                    assert!(!(now && later));
                    // A configured owner always gets exactly one of them.
                    assert_eq!(now || later, owner && configured);
                }
            }
        }
    }

    #[test]
    fn a_termination_signal_always_finishes_the_stop() {
        for jobs in [false, true] {
            for engine in [false, true] {
                for late in [false, true] {
                    assert_eq!(stop_end(true, jobs, engine, late), StopEnd::Finish);
                    let want = if jobs && engine && !late {
                        StopEnd::Finish
                    } else {
                        StopEnd::Problem
                    };
                    assert_eq!(stop_end(false, jobs, engine, late), want);
                }
            }
        }
    }

    #[test]
    fn the_owner_hides_on_close_and_everyone_stops_on_quit() {
        assert_eq!(close_action(true, false, false), CloseAction::Hide);
        assert_eq!(close_action(true, true, false), CloseAction::Stop);
        assert_eq!(close_action(false, false, false), CloseAction::Stop);
        assert_eq!(close_action(false, true, false), CloseAction::Stop);
    }

    #[test]
    fn nothing_hides_while_a_stop_is_running() {
        // Cmd+W or the titlebar close during Quit's stop must not hide the
        // window (or a "hasn't finished stopping" dialog in it).
        for owner in [false, true] {
            for quit in [false, true] {
                assert_eq!(close_action(owner, quit, true), CloseAction::Stop);
            }
        }
    }

    #[test]
    fn a_hidden_app_comes_forward_on_reopen_and_hand_off() {
        // The owner (closed = hidden) and any `--background` start (created
        // hidden) can be hidden; a plain non-owner window never is.
        assert!(resident(true, false));
        assert!(resident(true, true));
        assert!(resident(false, true));
        assert!(!resident(false, false));
    }
}
