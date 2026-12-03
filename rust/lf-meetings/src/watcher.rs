use anyhow::Result;
use std::{
    process::Command,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

pub trait MicUsageProbe: Send + Sync {
    fn mic_in_use(&self) -> Result<bool>;
}
pub type ProbeFactory = Arc<dyn Fn() -> Result<Box<dyn MicUsageProbe>> + Send + Sync>;
pub type DetectionCallback = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;
pub type NotifyCallback = Arc<dyn Fn(&str, &str) -> Result<()> + Send + Sync>;
pub type PlatformDetector = Arc<dyn Fn() -> String + Send + Sync>;
pub const PLATFORM_PROCESSES: &[(&str, &str, &str)] = &[
    ("Zoom", "-x", "zoom.us"),
    ("Teams", "-f", "Microsoft Teams"),
    ("FaceTime", "-x", "FaceTime"),
    ("Webex", "-f", "Webex"),
    ("Slack", "-x", "Slack"),
    ("Discord", "-x", "Discord"),
];
pub fn detect_platform_with(mut running: impl FnMut(&str, &str) -> bool) -> String {
    PLATFORM_PROCESSES
        .iter()
        .find(|(_, flag, process)| running(flag, process))
        .map(|(name, _, _)| *name)
        .unwrap_or("Other")
        .into()
}
pub fn detect_platform() -> String {
    detect_platform_with(|flag, process| {
        Command::new("pgrep")
            .args([flag, process])
            .output()
            .is_ok_and(|output| output.status.success())
    })
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatcherStatus {
    pub detected: bool,
    pub platform: String,
    pub mic_busy: bool,
    pub error: String,
}
#[derive(Default)]
struct State {
    status: WatcherStatus,
    busy_since: Option<Duration>,
    notified: bool,
    paused: bool,
    stopped: bool,
    running: bool,
    /// Set by a dismissal or a user Stop: busy input is not detected again
    /// until the mic has been observed idle, which is the only thing that
    /// clears it.
    quiet: bool,
}
impl State {
    fn observe(&mut self, busy: bool, now: Duration, min_busy: Duration) -> bool {
        self.status.mic_busy = busy;
        if !busy {
            self.busy_since = None;
            self.status.detected = false;
            self.notified = false;
            self.quiet = false;
            return false;
        }
        if self.quiet {
            return false;
        }
        let since = *self.busy_since.get_or_insert(now);
        if now.saturating_sub(since) >= min_busy && !self.status.detected {
            self.status.detected = true;
            return true;
        }
        false
    }
    fn dismiss(&mut self) {
        self.status.detected = false;
        self.busy_since = None;
        self.quiet = true;
    }
    fn resume_quiet(&mut self) {
        self.busy_since = None;
        self.status.detected = false;
        self.notified = false;
        self.quiet = true;
        self.paused = false;
    }
}
#[derive(Default)]
struct Control {
    state: Mutex<State>,
    wake: Condvar,
}
pub struct MeetingWatcher {
    control: Arc<Control>,
    min_busy_seconds: Duration,
    poll_seconds: Duration,
    factory: ProbeFactory,
    on_detect: Option<DetectionCallback>,
    notifier: Option<NotifyCallback>,
    platform_detector: PlatformDetector,
}
impl Default for MeetingWatcher {
    fn default() -> Self {
        Self::new(Duration::from_secs(12), Duration::from_secs(3), None)
            .expect("positive default poll interval")
    }
}
fn default_probe() -> Result<Box<dyn MicUsageProbe>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(crate::macos_audio::CoreAudioMicUsageProbe))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(anyhow::anyhow!("CoreAudio not found"))
    }
}
fn call_safely(callback: impl FnOnce() -> Result<()>) {
    if !matches!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)),
        Ok(Ok(()))
    ) {
        log::warn!("meeting watcher callback failed");
    }
}
impl MeetingWatcher {
    pub fn new(
        min_busy_seconds: Duration,
        poll_seconds: Duration,
        on_detect: Option<DetectionCallback>,
    ) -> Result<Self> {
        anyhow::ensure!(!poll_seconds.is_zero(), "poll_seconds must be positive");
        Ok(Self {
            control: Arc::default(),
            min_busy_seconds,
            poll_seconds,
            factory: Arc::new(default_probe),
            on_detect,
            notifier: None,
            platform_detector: Arc::new(detect_platform),
        })
    }
    pub fn with_probe_factory(mut self, factory: ProbeFactory) -> Self {
        self.factory = factory;
        self
    }
    pub fn with_notifier(mut self, notifier: NotifyCallback) -> Self {
        self.notifier = Some(notifier);
        self
    }
    pub fn with_platform_detector(mut self, detector: PlatformDetector) -> Self {
        self.platform_detector = detector;
        self
    }
    pub fn status(&self) -> WatcherStatus {
        self.control
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }
    pub fn start(&self) {
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.running {
            state.stopped = false;
            return;
        }
        let probe = match (self.factory)() {
            Ok(probe) => probe,
            Err(error) => {
                state.status.error = format!("mic watcher unavailable: {error}");
                return;
            }
        };
        state.status.error.clear();
        state.stopped = false;
        state.running = true;
        let control = self.control.clone();
        let min_busy = self.min_busy_seconds;
        let poll = self.poll_seconds;
        let on_detect = self.on_detect.clone();
        let notifier = self.notifier.clone();
        let detector = self.platform_detector.clone();
        thread::spawn(move || {
            let epoch = Instant::now();
            loop {
                let state = control.state.lock().unwrap_or_else(|e| e.into_inner());
                let (mut state, _) = control
                    .wake
                    .wait_timeout_while(state, poll, |state| !state.stopped)
                    .unwrap_or_else(|e| e.into_inner());
                if state.stopped {
                    state.running = false;
                    return;
                }
                if state.paused {
                    continue;
                }
                drop(state);
                let busy = match probe.mic_in_use() {
                    Ok(busy) => busy,
                    Err(_) => {
                        log::warn!("mic probe failed");
                        continue;
                    }
                };
                let mut state = control.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.stopped || state.paused {
                    continue;
                }
                if !state.observe(busy, epoch.elapsed(), min_busy) {
                    continue;
                }
                state.status.platform = detector();
                let platform = state.status.platform.clone();
                let notify = !state.notified;
                state.notified = true;
                drop(state);
                if notify {
                    if let Some(callback) = &notifier {
                        call_safely(|| {
                            callback(
                                "localflow: meeting detected",
                                &format!(
                                    "Mic in use ({platform}). Open the localflow UI to transcribe."
                                ),
                            )
                        });
                    }
                }
                if let Some(callback) = &on_detect {
                    call_safely(|| callback(&platform));
                }
            }
        });
    }
    pub fn stop(&self) {
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        state.status.detected = false;
        state.status.mic_busy = false;
        state.busy_since = None;
        state.notified = false;
        self.control.wake.notify_all();
    }
    pub fn pause(&self) {
        self.control
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paused = true;
    }
    pub fn resume(&self) {
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        state.busy_since = None;
        state.status.detected = false;
        state.notified = false;
        state.paused = false;
    }
    /// Unpause after the user stopped a recording. Unlike [`Self::resume`]
    /// (a start that failed), busy input is not detected again until the mic
    /// has been idle, so a call that still holds the mic does not start
    /// another recording.
    pub fn resume_quiet(&self) {
        self.control
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resume_quiet();
    }
    /// Clear the detection and stay quiet until the mic goes idle.
    pub fn dismiss(&self) {
        self.control
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dismiss();
    }
}
impl Drop for MeetingWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_busy_blips_dismiss_and_idle_reset() {
        let mut state = State::default();
        let min = Duration::from_secs(12);
        let observe = |state: &mut State, busy, seconds| {
            state.observe(busy, Duration::from_secs(seconds), min)
        };
        assert!(!observe(&mut state, true, 0));
        assert!(!observe(&mut state, false, 11));
        assert!(!observe(&mut state, true, 12));
        assert!(!observe(&mut state, true, 23));
        assert!(observe(&mut state, true, 24));
        assert!(!observe(&mut state, true, 25));
        state.dismiss();
        assert!(!observe(&mut state, true, 26));
        assert!(!observe(&mut state, true, 60));
        assert!(!observe(&mut state, false, 61));
        assert!(!observe(&mut state, true, 62));
        assert!(observe(&mut state, true, 74));
        assert!(!observe(&mut state, false, 27));
        assert!(!state.notified);
    }

    #[test]
    fn dismiss_and_resume_quiet_forget_the_detection_and_stay_quiet() {
        let detected = || {
            let mut state = State::default();
            state.observe(true, Duration::ZERO, Duration::ZERO);
            state.notified = true;
            state.paused = true;
            state
        };
        let mut state = detected();
        state.dismiss();
        assert!(state.quiet && !state.status.detected && state.busy_since.is_none());
        // A dismissal keeps the notification and the pause.
        assert!(state.notified && state.paused && state.status.mic_busy);
        let mut state = detected();
        state.resume_quiet();
        assert!(state.quiet && !state.status.detected && state.busy_since.is_none());
        assert!(!state.notified && !state.paused && state.status.mic_busy);
    }

    /// A watcher whose thread never probes (an hour between polls): each
    /// scenario feeds the observations itself, with synthetic timestamps,
    /// while the public control methods act on the same state.
    fn scripted() -> MeetingWatcher {
        struct Unused;
        impl MicUsageProbe for Unused {
            fn mic_in_use(&self) -> Result<bool> {
                Err(anyhow::anyhow!("scripted watchers never probe"))
            }
        }
        MeetingWatcher::new(Duration::from_secs(12), Duration::from_secs(3600), None)
            .unwrap()
            .with_probe_factory(Arc::new(|| Ok(Box::new(Unused) as Box<dyn MicUsageProbe>)))
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        /// `o(busy, t)`: an observation at `t` seconds, and whether it detects.
        O(bool, u64, bool),
        Dismiss,
        Pause,
        Resume,
        ResumeQuiet,
        Stop,
        Start,
        /// Whether the watcher is quiet (a check, not a call).
        Quiet(bool),
    }
    use Step::{Dismiss, Pause, Quiet, Resume, ResumeQuiet, Start, Stop, O};

    /// One quiet-until-idle (P1) scenario with min_busy = 12 s.
    fn scenario(steps: &[Step]) {
        let watcher = scripted();
        for (index, step) in steps.iter().enumerate() {
            match *step {
                O(busy, seconds, expected) => {
                    let mut state = watcher.control.state.lock().unwrap();
                    let now = Duration::from_secs(seconds);
                    let detected = state.observe(busy, now, watcher.min_busy_seconds);
                    assert_eq!(detected, expected, "step {index} {step:?} of {steps:?}");
                    assert_eq!(state.status.mic_busy, busy, "step {index}");
                    assert!(!(state.quiet && state.status.detected), "step {index}");
                }
                Dismiss => watcher.dismiss(),
                Pause => watcher.pause(),
                Resume => watcher.resume(),
                ResumeQuiet => {
                    watcher.resume_quiet();
                    assert!(!watcher.control.state.lock().unwrap().paused);
                }
                Stop => watcher.stop(),
                Start => watcher.start(),
                Quiet(quiet) => {
                    let state = watcher.control.state.lock().unwrap();
                    assert_eq!(state.quiet, quiet, "step {index} of {steps:?}");
                }
            }
        }
    }

    #[test]
    fn p1_s1_dismiss_stays_quiet_until_the_mic_goes_idle() {
        scenario(&[
            O(true, 0, false),
            O(true, 12, true),
            Dismiss,
            Quiet(true),
            O(true, 15, false),
            O(true, 40, false),
            O(false, 41, false),
            Quiet(false),
            O(true, 42, false),
            O(true, 54, true),
        ]);
    }

    #[test]
    fn p1_s2_resume_quiet_after_a_user_stop_waits_for_idle() {
        scenario(&[
            O(true, 0, false),
            O(true, 12, true),
            Pause,
            ResumeQuiet,
            Quiet(true),
            O(true, 100, false),
            O(true, 200, false),
            O(false, 201, false),
            Quiet(false),
            O(true, 202, false),
            O(true, 214, true),
        ]);
    }

    #[test]
    fn p1_s3_resume_after_a_failed_start_detects_again() {
        scenario(&[
            O(true, 0, false),
            O(true, 12, true),
            Pause,
            Resume,
            Quiet(false),
            O(true, 13, false),
            O(true, 25, true),
        ]);
    }

    #[test]
    fn p1_s4_plain_resume_keeps_a_dismissal_quiet() {
        scenario(&[
            O(true, 0, false),
            O(true, 12, true),
            Dismiss,
            Pause,
            Resume,
            Quiet(true),
            O(true, 30, false),
            O(true, 60, false),
            O(false, 61, false),
            O(true, 62, false),
            O(true, 74, true),
        ]);
    }

    #[test]
    fn p1_s5_stop_and_start_keep_a_dismissal_quiet() {
        scenario(&[
            O(true, 0, false),
            O(true, 12, true),
            Dismiss,
            Stop,
            Quiet(true),
            Start,
            // The vectors below alone cannot tell a kept quiet from a cleared
            // one (o(b,30) is under min_busy either way); the flag can.
            Quiet(true),
            O(true, 30, false),
            O(false, 31, false),
            O(true, 32, false),
            O(true, 44, true),
        ]);
    }

    #[test]
    fn p1_s7_dismiss_before_any_detection() {
        scenario(&[
            Dismiss,
            Quiet(true),
            O(false, 1, false),
            Quiet(false),
            O(true, 2, false),
            O(true, 14, true),
        ]);
    }

    #[test]
    fn p1_s8_idle_blips_restart_the_busy_stretch() {
        scenario(&[
            O(true, 0, false),
            O(false, 11, false),
            O(true, 12, false),
            O(true, 23, false),
            O(true, 24, true),
        ]);
    }
}
