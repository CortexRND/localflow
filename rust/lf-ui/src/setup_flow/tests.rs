use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn cfg(fields: &[(&str, Value)]) -> Config {
    let mut config = Config::defaults_for(false);
    for (key, value) in fields {
        config.set_field(key, value.clone());
    }
    config
}

fn linux(ram: f64) -> HardwareInfo {
    HardwareInfo::new("Linux", "x86_64", ram, false, 50.0)
}

fn platform() -> FakeSetupPlatform {
    FakeSetupPlatform::default()
}

fn no_agent() -> FakeLaunchAgent {
    FakeLaunchAgent::new("not installed")
}

// ------------------------------------------------------- initial_choices ---

#[test]
fn setup_apply_and_home_dictation_writes_both_survive() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    struct PausingStore {
        path: PathBuf,
        ready: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl SetupConfigStore for PausingStore {
        fn load(&self) -> Result<Config> {
            FileConfigStore::at(&self.path).load()
        }
        fn save(&self, config: &Config) -> Result<PathBuf> {
            self.ready.send(()).unwrap();
            self.resume.lock().unwrap().recv().unwrap();
            FileConfigStore::at(&self.path).save(config)
        }
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    save_config(&Config::defaults_for(false), Some(&path)).unwrap();
    let (ready, loaded) = mpsc::channel();
    let (resume, continue_save) = mpsc::channel();
    let store = Arc::new(PausingStore {
        path: path.clone(),
        ready,
        resume: Mutex::new(continue_save),
    });
    let setup = std::thread::spawn(move || {
        let choices =
            SetupChoices::new_for(false, "fw-small", None, "Test Mic", "f19", None, false);
        apply(&choices, store.as_ref(), &platform(), &no_agent()).unwrap();
    });
    loaded.recv_timeout(Duration::from_secs(5)).unwrap();
    let home_path = path.clone();
    let (started, starting) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let home = std::thread::spawn(move || {
        started.send(()).unwrap();
        crate::config_write::update(Some(&home_path), |latest| {
            let mut updated = latest.clone();
            updated.set_field("dictation_enabled", json!(false));
            Ok(updated)
        })
        .unwrap();
        finished.send(()).unwrap();
    });
    starting.recv_timeout(Duration::from_secs(5)).unwrap();
    let wrote_while_setup_was_saving = done.recv_timeout(Duration::from_millis(50)).is_ok();
    resume.send(()).unwrap();
    setup.join().unwrap();
    home.join().unwrap();
    assert!(!wrote_while_setup_was_saving);
    let saved = load_from(&path).unwrap();
    assert_eq!(saved.field_bool("dictation_enabled"), Some(false));
    assert_eq!(saved.field_str("model_size"), Some("small"));
    assert_eq!(saved.field_str("input_device"), Some("Test Mic"));
}

#[test]
fn initial_choices_use_hardware_recommendations_before_setup() {
    let choices = initial_choices(&cfg(&[]), &linux(4.0), &platform(), &no_agent()).unwrap();
    assert_eq!(choices.stt_id, "fw-tiny");
    assert_eq!(choices.llm_id, None);
    assert_eq!(choices.hotkey, "alt_l");
    assert!(!choices.start_on_login);
}

#[test]
fn first_run_checks_start_on_login_by_default_on_macos_only() {
    let mac = HardwareInfo::new("Darwin", "arm64", 16.0, true, 50.0);
    // Even with the installer's agent already loaded, the first-run default
    // is on, so finishing setup never turns autostart off by accident.
    for status in ["not installed", "running (com.cortexrnd.localflow)"] {
        let agent = FakeLaunchAgent::new(status);
        let choices = initial_choices(&cfg(&[]), &mac, &platform(), &agent).unwrap();
        assert!(choices.start_on_login, "{status}");
        assert!(agent.calls().is_empty());
    }
    let broken = FakeLaunchAgent::failing("launchctl missing");
    assert!(
        initial_choices(&cfg(&[]), &mac, &platform(), &broken)
            .unwrap()
            .start_on_login
    );
    assert!(
        !initial_choices(&cfg(&[]), &linux(16.0), &platform(), &no_agent())
            .unwrap()
            .start_on_login
    );
}

#[test]
fn initial_choices_reuse_existing_config_after_setup() {
    let config = cfg(&[
        ("setup_version", json!(1)),
        ("model_size", json!("small")),
        ("stt_backend", json!("faster-whisper")),
        ("llm_model", json!("qwen2.5:3b")),
        ("input_device", json!("Studio Mic")),
        ("hotkey", json!("f19")),
        ("language", json!("fr")),
        ("paste_last_hotkey", json!("<ctrl>+<shift>+v")),
        ("command_hotkey", json!("f18")),
        ("polish_hotkey", json!("f16")),
        ("prompt_hotkey", json!("f17")),
        ("pause_media_while_dictating", json!(true)),
        ("max_recording_seconds", json!(600)),
    ]);
    let choices = initial_choices(&config, &linux(16.0), &platform(), &no_agent()).unwrap();
    assert_eq!(
        (
            choices.stt_id.as_str(),
            choices.llm_id.as_deref(),
            choices.input_device.as_str(),
            choices.hotkey.as_str(),
            choices.language.as_deref(),
            choices.start_on_login
        ),
        (
            "fw-small",
            Some("qwen2.5:3b"),
            "Studio Mic",
            "f19",
            Some("fr"),
            false
        )
    );
    assert_eq!(choices.paste_last_hotkey, "<ctrl>+<shift>+v");
    assert_eq!(choices.command_hotkey, "f18");
    assert_eq!(choices.polish_hotkey, "f16");
    assert_eq!(choices.prompt_hotkey, "f17");
    assert!(choices.pause_media_while_dictating);
    assert_eq!(choices.max_recording_seconds, 600);
}

#[test]
fn initial_choices_replaces_models_unavailable_on_current_hardware() {
    let config = cfg(&[
        ("setup_version", json!(1)),
        ("stt_backend", json!("mlx")),
        ("model_size", json!("small")),
    ]);
    // The saved Whisper size is kept on a runtime that can run it.
    let choices = initial_choices(&config, &linux(8.0), &platform(), &no_agent()).unwrap();
    assert_eq!(choices.stt_id, "fw-small");
    // Without a same-size equivalent the recommendation is used.
    let parakeet = cfg(&[
        ("setup_version", json!(1)),
        ("stt_backend", json!("parakeet")),
    ]);
    let choices = initial_choices(&parakeet, &linux(8.0), &platform(), &no_agent()).unwrap();
    assert_eq!(choices.stt_id, "fw-base");
}

fn native_rust_platform(whisper_cpp: bool, parakeet_onnx: bool) -> FakeSetupPlatform {
    FakeSetupPlatform {
        system: "Darwin".into(),
        machine: "aarch64".into(),
        runtimes: ["faster-whisper", "mlx-whisper", "parakeet"]
            .into_iter()
            .filter(|backend| native_backend_available(backend, whisper_cpp, parakeet_onnx))
            .map(str::to_string)
            .collect(),
        ..FakeSetupPlatform::default()
    }
}

#[test]
fn native_backend_availability_never_claims_mlx() {
    assert!(native_backend_available("faster-whisper", true, false));
    assert!(!native_backend_available("faster-whisper", false, true));
    assert!(native_backend_available("parakeet", false, true));
    assert!(!native_backend_available("parakeet", true, false));
    for (whisper, parakeet) in [(true, true), (true, false), (false, true)] {
        assert!(!native_backend_available("mlx-whisper", whisper, parakeet));
    }
    assert!(!native_backend_available("unknown", true, true));
}

#[test]
fn rust_first_run_preselects_a_supported_recommended_model() {
    let p = native_rust_platform(true, true);
    for (ram, expected) in [(16.0, "fw-base"), (8.0, "fw-base"), (4.0, "fw-tiny")] {
        let mac = HardwareInfo::new("Darwin", "aarch64", ram, true, 50.0);
        let choices = initial_choices(&cfg(&[]), &mac, &p, &no_agent()).unwrap();
        let available: Vec<String> = available_stt_models(&mac, &p)
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(choices.stt_id, expected, "{ram} GB");
        assert!(available.contains(&choices.stt_id));
        assert!(
            available.iter().all(|id| !id.starts_with("mlx-")),
            "{available:?}"
        );
        assert!(available.contains(&"parakeet-v2".to_string()));
    }
}

#[test]
fn rust_setup_keeps_a_saved_mlx_size_through_whisper_cpp() {
    let mac = HardwareInfo::new("Darwin", "aarch64", 16.0, true, 50.0);
    let p = native_rust_platform(true, true);
    for (backend, size, expected) in [
        ("mlx-whisper", "small", "fw-small"),
        ("mlx", "large-v3-turbo", "fw-large-v3-turbo"),
        ("auto", "medium", "fw-medium"),
        ("parakeet", "large-v3", "parakeet-v2"),
    ] {
        let config = cfg(&[
            ("setup_version", json!(1)),
            ("stt_backend", json!(backend)),
            ("model_size", json!(size)),
        ]);
        let choices = initial_choices(&config, &mac, &p, &no_agent()).unwrap();
        assert_eq!(choices.stt_id, expected, "{backend}/{size}");
    }
    // Without the whisper.cpp engine, no faster-whisper model exists: a clear
    // error instead of an unsupported MLX default.
    let err = initial_choices(
        &cfg(&[]),
        &mac,
        &native_rust_platform(false, true),
        &no_agent(),
    )
    .unwrap_err();
    assert!(err.0.contains("faster-whisper"));
}

#[test]
fn initial_choices_skips_ollama_recommendation_for_other_provider() {
    let mut p = platform();
    p.forbid_ollama_probe = true;
    let config = cfg(&[("llm_provider", json!("openai-compatible"))]);
    let choices = initial_choices(&config, &linux(8.0), &p, &no_agent()).unwrap();
    assert_eq!(choices.llm_id, None);
    assert_eq!(choices.llm_provider, "openai-compatible");
}

#[test]
fn initial_choices_skips_ollama_default_when_not_installed() {
    let choices = initial_choices(&cfg(&[]), &linux(16.0), &platform(), &no_agent()).unwrap();
    assert_eq!(choices.llm_id, None);
}

#[test]
fn initial_choices_uses_ollama_recommendation_when_installed() {
    let mut p = platform();
    p.ollama_installed = true;
    let choices = initial_choices(&cfg(&[]), &linux(16.0), &p, &no_agent()).unwrap();
    assert_eq!(choices.llm_id.as_deref(), Some("llama3.2:3b"));
}

#[test]
fn after_setup_llm_is_kept_only_for_enabled_ollama_catalog_models() {
    let base = [("setup_version", json!(1))];
    let with = |extra: &[(&str, Value)]| {
        let mut fields = base.to_vec();
        fields.extend(extra.iter().cloned());
        initial_choices(&cfg(&fields), &linux(16.0), &platform(), &no_agent())
            .unwrap()
            .llm_id
    };
    assert_eq!(with(&[]).as_deref(), Some("llama3.2:3b"));
    assert_eq!(with(&[("cleanup_enabled", json!(false))]), None);
    assert_eq!(with(&[("llm_model", json!("custom:model"))]), None);
    assert_eq!(with(&[("llm_provider", json!("openai-compatible"))]), None);
}

#[test]
fn start_on_login_follows_the_launch_agent_on_darwin_only() {
    let config = cfg(&[("setup_version", json!(1))]);
    let mac = HardwareInfo::new("Darwin", "x86_64", 16.0, false, 50.0);
    for (status, expected) in [
        ("running", true),
        ("loaded, not running", true),
        ("not loaded (com.cortexrnd.localflow)", true),
        ("not installed", false),
    ] {
        let agent = FakeLaunchAgent::new(status);
        let choices = initial_choices(&config, &mac, &platform(), &agent).unwrap();
        assert_eq!(choices.start_on_login, expected, "{status}");
    }
    // A failing launch agent is "not on login", not an error.
    let broken = FakeLaunchAgent::failing("launchctl missing");
    assert!(
        !initial_choices(&config, &mac, &platform(), &broken)
            .unwrap()
            .start_on_login
    );
    // Other systems never ask it.
    let agent = FakeLaunchAgent::new("running");
    initial_choices(&config, &linux(16.0), &platform(), &agent).unwrap();
    assert!(agent.calls().is_empty());
}

#[test]
fn initial_choices_fail_clearly_when_no_speech_runtime_exists() {
    let mut p = platform();
    p.runtimes.clear();
    let err = initial_choices(&cfg(&[]), &linux(16.0), &p, &no_agent()).unwrap_err();
    assert!(err.0.contains("faster-whisper"));
}

// ------------------------------------------------------------ run_checks ---

#[test]
fn run_checks_reports_all_cross_platform_requirements() {
    let mut p = platform();
    p.commands = vec!["ffmpeg".into()];
    p.ollama_installed = true;
    p.ollama_running = Some(false);
    p.input_devices = Ok(vec!["USB mic".into()]);
    let checks = run_checks(&cfg(&[]), &p);
    assert_eq!(
        checks.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),
        vec![
            "ffmpeg",
            "ollama-installed",
            "ollama-running",
            "microphone-device"
        ]
    );
    assert_eq!(
        checks.iter().map(|c| c.ok).collect::<Vec<_>>(),
        vec![Some(true), Some(true), Some(false), Some(true)]
    );
    assert_eq!(checks[0].fix_url, "https://ffmpeg.org/download.html");
    assert_eq!(checks[2].detail, "Not running");
    assert_eq!(checks[3].detail, "1 input device(s) found");
}

#[test]
fn run_checks_uses_provider_info_without_ollama_checks() {
    let mut p = platform();
    p.system = "Darwin".into();
    p.forbid_ollama_probe = true;
    let config = cfg(&[
        ("llm_provider", json!("openai-compatible")),
        ("llm_model", json!("gpt-local")),
    ]);
    let checks = run_checks(&config, &p);
    assert_eq!(
        checks.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),
        vec![
            "ffmpeg",
            "llm-provider",
            "microphone-device",
            "microphone",
            "accessibility",
            "input-monitoring"
        ]
    );
    assert_eq!(checks[0].detail, "Not found — run: brew install ffmpeg");
    assert_eq!(
        checks[1],
        Check::new(
            "llm-provider",
            "Cleanup model",
            None,
            "Using openai-compatible (gpt-local)",
            "Open settings",
            ""
        )
    );
    assert_eq!(checks[2].detail, "No input devices found");
    assert_eq!(checks[2].ok, Some(false));
}

#[test]
fn run_checks_gives_a_platform_specific_ffmpeg_install_hint() {
    let cases = [
        (
            "Darwin",
            "Not found — run: brew install ffmpeg",
            "https://formulae.brew.sh/formula/ffmpeg",
        ),
        (
            "Windows",
            "Not found — run: winget install Gyan.FFmpeg",
            "https://ffmpeg.org/download.html",
        ),
        (
            "Linux",
            "Not found — install it with your package manager (e.g. sudo apt install ffmpeg)",
            "https://ffmpeg.org/download.html",
        ),
    ];
    for (system, detail, url) in cases {
        let mut p = platform();
        p.system = system.into();
        let ffmpeg = run_checks(&cfg(&[]), &p).remove(0);
        assert_eq!(
            ffmpeg,
            Check::new(
                "ffmpeg",
                "ffmpeg",
                Some(false),
                detail,
                "Install ffmpeg",
                url
            )
        );
    }
}

#[test]
fn run_checks_reports_unlistable_devices_and_unprobed_ollama_as_unknown() {
    let mut p = platform();
    p.input_devices = Err("no audio backend".into());
    p.ollama_running = None;
    let checks = run_checks(&cfg(&[]), &p);
    let running = checks.iter().find(|c| c.key == "ollama-running").unwrap();
    assert_eq!((running.ok, running.detail.as_str()), (None, "Unknown"));
    let device = checks
        .iter()
        .find(|c| c.key == "microphone-device")
        .unwrap();
    assert_eq!(device.ok, None);
    assert!(device.detail.contains("no audio backend"));
}

#[test]
fn windows_machine_names_match_python_platform_machine() {
    assert_eq!(windows_machine_name(0x8664), Some("AMD64"));
    assert_eq!(windows_machine_name(0xaa64), Some("ARM64"));
    assert_eq!(windows_machine_name(0x014c), Some("x86"));
    assert_eq!(windows_machine_name(0x01c4), Some("ARM"));
    assert_eq!(windows_machine_name(0), None);
}

#[test]
fn windows_hardware_reports_python_system_and_host_units() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let hw = windows_hardware("AMD64", 16 * GIB, 250 * GIB + GIB / 2);
    assert_eq!(
        hw,
        HardwareInfo::new("Windows", "AMD64", 16.0, false, 250.5)
    );
    let hw = windows_hardware("ARM64", 8 * GIB, GIB);
    assert!(!hw.apple_silicon);
    assert_eq!(
        recommend(&hw, &platform()),
        ("fw-base".to_string(), Some("qwen2.5:1.5b".to_string()))
    );
    // 17.07e9 bytes is 15.9 GiB: Python's 4-15 GB tier, not the 16 GB one.
    let hw = windows_hardware("AMD64", 17_070_000_000, GIB);
    assert_eq!(
        recommend(&hw, &platform()),
        ("fw-base".to_string(), Some("qwen2.5:1.5b".to_string()))
    );
}

#[test]
fn windows_hardware_ram_tier_boundary_is_binary_gb() {
    const GIB: u64 = 1024 * 1024 * 1024;
    assert!(windows_hardware("AMD64", 16 * GIB - 1, 0).ram_gb < 16.0);
    assert!(windows_hardware("AMD64", 16 * GIB, 0).ram_gb >= 16.0);
    assert!(windows_hardware("AMD64", 8 * GIB - 1, 0).ram_gb < 8.0);
    assert!(windows_hardware("AMD64", 8 * GIB, 0).ram_gb >= 8.0);
}

#[test]
fn windows_directory_name_is_nul_terminated_with_trailing_backslash() {
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }
    fn terminated(s: &str) -> Vec<u16> {
        let mut units = wide(s);
        units.push(0);
        units
    }
    assert_eq!(
        windows_directory_name(&wide(r"C:\Users\me")),
        Ok(terminated(r"C:\Users\me\"))
    );
    assert_eq!(
        windows_directory_name(&wide(r"\\server\share")),
        Ok(terminated(r"\\server\share\"))
    );
    assert_eq!(
        windows_directory_name(&wide(r"C:\")),
        Ok(terminated(r"C:\"))
    );
    assert_eq!(
        windows_directory_name(&wide("C:/Users/me/")),
        Ok(terminated("C:/Users/me/"))
    );
    assert_eq!(
        windows_directory_name(&wide("C:\\Users\0me")),
        Err("the home path contains a NUL character".to_string())
    );
}

#[cfg(windows)]
#[test]
fn windows_host_detects_hardware() {
    use windows_sys::Win32::System::SystemInformation::{
        IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_ARMNT,
        IMAGE_FILE_MACHINE_I386,
    };
    assert_eq!(
        windows_machine_name(IMAGE_FILE_MACHINE_AMD64),
        Some("AMD64")
    );
    assert_eq!(
        windows_machine_name(IMAGE_FILE_MACHINE_ARM64),
        Some("ARM64")
    );
    assert_eq!(windows_machine_name(IMAGE_FILE_MACHINE_I386), Some("x86"));
    assert_eq!(windows_machine_name(IMAGE_FILE_MACHINE_ARMNT), Some("ARM"));

    let hardware = HostPlatform.detect_hardware().unwrap();
    assert_eq!(hardware.system, "Windows");
    assert!(!hardware.machine.is_empty());
    assert!(!hardware.apple_silicon);
    assert!(hardware.ram_gb > 0.0);
    assert!(hardware.free_disk_gb > 0.0);
}

#[test]
fn host_platform_never_claims_what_it_did_not_check() {
    let host = HostPlatform;
    let checks = run_checks(&cfg(&[("llm_provider", json!("x"))]), &host);
    let device = checks
        .iter()
        .find(|c| c.key == "microphone-device")
        .unwrap();
    assert_eq!(device.ok, None);
    assert_eq!(host.ollama_running("http://localhost:11434"), None);
    assert!(host.runtime_available("faster-whisper"));
    assert!(!host.runtime_available("unlinked-test-runtime"));
    #[cfg(unix)]
    {
        let hardware = host.detect_hardware().unwrap();
        assert!(hardware.ram_gb > 0.0);
        assert!(hardware.free_disk_gb > 0.0);
    }
    #[cfg(not(any(unix, windows)))]
    assert!(host.detect_hardware().is_err());
    assert_eq!(host.mic_authorization(), None);
    assert!(!host.which("definitely-not-a-real-command-xyz"));
}

#[test]
fn mac_permission_checks_map_status_like_python() {
    let cases = [
        (None, None, "Unknown (permission status unavailable)"),
        (Some(MicAuthorization::NotDetermined), None, "Unknown"),
        (Some(MicAuthorization::Authorized), Some(true), "Granted"),
        (Some(MicAuthorization::Denied), Some(false), "Not granted"),
        (
            Some(MicAuthorization::Restricted),
            Some(false),
            "Not granted",
        ),
    ];
    for (status, ok, detail) in cases {
        let check = microphone_check(status);
        assert_eq!((check.ok, check.detail.as_str()), (ok, detail));
        assert_eq!(check.key, "microphone");
        assert!(check.fix_url.ends_with("Privacy_Microphone"));
    }
    let mut p = platform();
    p.accessibility = Some(true);
    p.input_monitoring = Some(false);
    let checks = mac_permission_checks(&p);
    assert_eq!(checks[1].detail, "Granted");
    assert!(checks[1].fix_url.ends_with("Privacy_Accessibility"));
    assert_eq!(
        (checks[2].ok, checks[2].detail.as_str()),
        (Some(false), "Not granted")
    );
    assert!(checks[2].fix_url.ends_with("Privacy_ListenEvent"));
    p.accessibility = None;
    assert_eq!(mac_permission_checks(&p)[1].detail, "Unknown");
}

// ------------------------------------------------------------ models ---

#[test]
fn catalog_matches_the_python_models() {
    let models = stt_models();
    assert_eq!(models.len(), 14);
    assert_eq!(models[0].id, "fw-tiny");
    assert_eq!(models[0].repo, "Systran/faster-whisper-tiny");
    assert_eq!(models[0].size_mb, 78);
    let distil = stt_model_by_id("fw-distil-large-v3").unwrap();
    assert!(distil.english_only && !distil.apple_silicon_only);
    assert_eq!(distil.repo, "Systran/faster-distil-whisper-large-v3");
    assert_eq!(
        stt_model_by_id("fw-large-v3-turbo").unwrap().repo,
        "mobiuslabsgmbh/faster-whisper-large-v3-turbo"
    );
    let parakeet = stt_model_by_id("parakeet-v2").unwrap();
    assert_eq!(
        (parakeet.backend, parakeet.model_size, parakeet.size_mb),
        ("parakeet", "large-v3", 2472)
    );
    assert!(parakeet.english_only && parakeet.apple_silicon_only);
    assert_eq!(stt_model_by_id("mlx-large-v3-turbo").unwrap().size_mb, 1614);
    assert!(models.iter().all(|m| m.size_mb > 0 && !m.repo.is_empty()));
    let small: Vec<_> = LLM_MODELS[..3]
        .iter()
        .map(|m| (m.id, m.label, m.size_mb, m.min_ram_gb))
        .collect();
    assert_eq!(
        small,
        vec![
            ("qwen2.5:0.5b", "Qwen 2.5 · 0.5B", 398, 4),
            ("gemma3:1b", "Gemma 3 · 1B", 806, 4),
            ("qwen2.5:1.5b", "Qwen 2.5 · 1.5B", 986, 4),
        ]
    );
    assert_eq!(
        LLM_MODELS[2].blurb,
        "Fast, accurate default for local dictation cleanup."
    );
    assert_eq!(LLM_MODELS[4].id, "llama3.2:3b");
    assert_eq!(LLM_MODELS[4].min_ram_gb, 16);
    assert_eq!(LLM_MODELS.len(), 10);
    assert_eq!(FAST_CLEANUP_MODEL, "qwen2.5:1.5b");
    assert!(stt_model_by_id("nope").is_none());
}

#[test]
fn recommend_follows_ram_and_apple_silicon() {
    let mut p = platform();
    assert_eq!(recommend(&linux(3.9), &p), ("fw-tiny".to_string(), None));
    assert_eq!(
        recommend(&linux(4.0), &p),
        ("fw-tiny".to_string(), Some("qwen2.5:1.5b".to_string()))
    );
    assert_eq!(
        recommend(&linux(8.0), &p),
        ("fw-base".to_string(), Some("qwen2.5:1.5b".to_string()))
    );
    assert_eq!(
        recommend(&linux(16.0), &p),
        ("fw-base".to_string(), Some("llama3.2:3b".to_string()))
    );
    let mac = HardwareInfo::new("Darwin", "arm64", 16.0, true, 50.0);
    // Apple Silicon without the MLX runtime falls back to faster-whisper.
    assert_eq!(recommend(&mac, &p).0, "fw-base");
    p.runtimes.push("mlx-whisper".into());
    assert_eq!(recommend(&mac, &p).0, "mlx-small");
    let small = HardwareInfo::new("Darwin", "arm64", 8.0, true, 50.0);
    assert_eq!(recommend(&small, &p).0, "mlx-base");
}

#[test]
fn fast_llm_is_recommended_for_a_larger_primary_on_16_gb() {
    assert_eq!(
        recommend_fast_llm(16.0, Some("llama3.2:3b")),
        "qwen2.5:1.5b"
    );
    assert_eq!(
        recommend_fast_llm(32.0, Some("llama3.1:8b")),
        "qwen2.5:1.5b"
    );
    assert_eq!(recommend_fast_llm(15.9, Some("llama3.2:3b")), "");
    assert_eq!(recommend_fast_llm(16.0, Some("qwen2.5:1.5b")), "");
    assert_eq!(recommend_fast_llm(16.0, Some("gemma3:1b")), "");
    assert_eq!(recommend_fast_llm(16.0, Some("custom:model")), "");
    assert_eq!(recommend_fast_llm(16.0, None), "");

    assert!(fast_llm_fits("llama3.2:3b", "qwen2.5:1.5b"));
    assert!(!fast_llm_fits("qwen2.5:1.5b", "qwen2.5:1.5b"));
    assert!(!fast_llm_fits("gemma3:1b", "qwen2.5:1.5b"));
    assert!(!fast_llm_fits("llama3.2:3b", ""));
    assert!(fast_llm_fits("custom:model", "qwen2.5:1.5b"));
}

#[test]
fn first_run_choices_carry_the_recommended_fast_model() {
    let mut p = platform();
    p.ollama_installed = true;
    let big = initial_choices(&cfg(&[]), &linux(16.0), &p, &no_agent()).unwrap();
    assert_eq!(
        (big.llm_id.as_deref(), big.llm_fast_id.as_str()),
        (Some("llama3.2:3b"), "qwen2.5:1.5b")
    );
    let mid = initial_choices(&cfg(&[]), &linux(8.0), &p, &no_agent()).unwrap();
    assert_eq!(
        (mid.llm_id.as_deref(), mid.llm_fast_id.as_str()),
        (Some("qwen2.5:1.5b"), "")
    );
    let other = cfg(&[("llm_provider", json!("openai-compatible"))]);
    p.forbid_ollama_probe = true;
    let cloud = initial_choices(&other, &linux(16.0), &p, &no_agent()).unwrap();
    assert_eq!(cloud.llm_fast_id, "");
    // After setup the configured fast model is kept.
    let saved = cfg(&[
        ("setup_version", json!(1)),
        ("llm_fast_model", json!("my-fast")),
    ]);
    let again = initial_choices(&saved, &linux(16.0), &platform(), &no_agent()).unwrap();
    assert_eq!(again.llm_fast_id, "my-fast");
}

#[test]
fn config_update_writes_the_fast_model_only_when_it_fits() {
    let current = Config::defaults_for(false);
    let mut choices = SetupChoices::new_for(
        false,
        "fw-base",
        Some("llama3.2:3b"),
        "",
        "alt_l",
        None,
        false,
    );
    choices.llm_fast_id = "qwen2.5:1.5b".into();
    let update = config_update(&choices, &current).unwrap();
    assert_eq!(update["llm"]["fast_model"], json!("qwen2.5:1.5b"));
    // The user switched the primary to the fast model itself.
    choices.llm_id = Some("qwen2.5:1.5b".into());
    let update = config_update(&choices, &current).unwrap();
    assert_eq!(update["llm"]["fast_model"], json!(""));
    // Cleanup off: the fast model is left as configured.
    choices.llm_id = None;
    let update = config_update(&choices, &current).unwrap();
    assert!(update["llm"].get("fast_model").is_none());
}

#[test]
fn apply_pulls_a_new_fast_model_or_drops_it() {
    let mut choices = SetupChoices::new_for(
        false,
        "fw-base",
        Some("llama3.2:3b"),
        "",
        "alt_l",
        None,
        false,
    );
    choices.llm_fast_id = "qwen2.5:1.5b".into();

    let mut ready = platform();
    ready.ensure_ollama = Ok(());
    let store = memory_store(Config::defaults_for(false));
    apply(&choices, &store, &ready, &no_agent()).unwrap();
    assert_eq!(
        *ready.ensured.lock().unwrap(),
        vec!["qwen2.5:1.5b".to_string()]
    );
    assert_eq!(
        store.saved()[0].field_str("llm_fast_model"),
        Some("qwen2.5:1.5b")
    );

    // Ollama unavailable (the default fake): never route light dictation to a
    // model that is not there.
    let offline = platform();
    let store = memory_store(Config::defaults_for(false));
    apply(&choices, &store, &offline, &no_agent()).unwrap();
    assert_eq!(offline.ensured.lock().unwrap().len(), 1);
    assert_eq!(store.saved()[0].field_str("llm_fast_model"), Some(""));
    assert_eq!(store.saved()[0].field_str("llm_model"), Some("llama3.2:3b"));

    // Already configured: kept without asking Ollama.
    let mut kept = platform();
    kept.forbid_ollama_probe = true;
    let store = memory_store(cfg(&[("llm_fast_model", json!("qwen2.5:1.5b"))]));
    apply(&choices, &store, &kept, &no_agent()).unwrap();
    assert_eq!(
        store.saved()[0].field_str("llm_fast_model"),
        Some("qwen2.5:1.5b")
    );
}

#[test]
fn available_models_respect_hardware_and_runtime() {
    let mut p = platform();
    p.runtimes = vec!["faster-whisper".into(), "mlx-whisper".into()];
    let ids = |hw: &HardwareInfo| -> Vec<String> {
        available_stt_models(hw, &p)
            .into_iter()
            .map(|m| m.id)
            .collect()
    };
    assert_eq!(ids(&linux(8.0)).len(), 7);
    let mac = HardwareInfo::new("Darwin", "arm64", 8.0, true, 50.0);
    let all = ids(&mac);
    assert_eq!(all.len(), 7 + 6);
    assert!(all.contains(&"mlx-small".to_string()));
    assert!(
        !all.contains(&"parakeet-v2".to_string()),
        "parakeet runtime missing"
    );
}

#[test]
fn current_stt_id_maps_backends() {
    let mut p = platform();
    let id = |backend: &str, size: &str, p: &FakeSetupPlatform| {
        current_stt_id(
            &cfg(&[("stt_backend", json!(backend)), ("model_size", json!(size))]),
            p,
        )
    };
    assert_eq!(id("parakeet", "small", &p), "parakeet-v2");
    assert_eq!(id("mlx-whisper", "small", &p), "mlx-small");
    assert_eq!(id("mlx", "base", &p), "mlx-base");
    assert_eq!(id("faster-whisper", "medium", &p), "fw-medium");
    assert_eq!(id("something-else", "tiny", &p), "fw-tiny");
    assert_eq!(id("faster-whisper", "huge", &p), "fw-base");
    assert_eq!(id("auto", "small", &p), "fw-small");
    p.system = "Darwin".into();
    p.machine = "arm64".into();
    p.runtimes.push("mlx-whisper".into());
    assert_eq!(id("auto", "small", &p), "mlx-small");
    assert_eq!(id("auto", "large-v3-turbo", &p), "mlx-large-v3-turbo");
}

#[test]
fn stt_config_from_id_builds_the_provider_update_or_rejects_unknown_ids() {
    assert_eq!(
        stt_config_from_id("fw-small").unwrap(),
        json!({"stt": {"provider": "faster-whisper", "model": "small"}})
    );
    assert_eq!(
        stt_config_from_id("mlx-medium").unwrap(),
        json!({"stt": {"provider": "mlx-whisper", "model": "medium", "device": "auto"}})
    );
    assert_eq!(
        stt_config_from_id("parakeet-v2").unwrap()["stt"]["device"],
        "auto"
    );
    let err = stt_config_from_id("bogus").unwrap_err();
    assert_eq!(err.to_string(), "unknown speech model: bogus");
    assert_eq!(
        stt_config_from_id("").unwrap_err().0,
        "unknown speech model: "
    );
}

// ---------------------------------------------------------------- apply ---

fn memory_store(current: Config) -> MemoryConfigStore {
    MemoryConfigStore::new(current, "/tmp/never-written/config.toml")
}

#[test]
fn apply_writes_configuration_and_can_install_launchagent() {
    let store = memory_store(Config::defaults_for(false));
    let mut choices = SetupChoices::new_for(
        false,
        "fw-small",
        Some("qwen2.5:3b"),
        "USB mic",
        "f19",
        Some("en"),
        true,
    );
    choices.cleanup_level = "medium".into();
    choices.pause_media_while_dictating = true;
    choices.max_recording_seconds = 600;
    let mut p = platform();
    p.system = "Darwin".into();
    let agent = no_agent();
    let path = apply(&choices, &store, &p, &agent).unwrap();
    assert_eq!(path, PathBuf::from("/tmp/never-written/config.toml"));
    let saved = &store.saved()[0];
    assert_eq!(saved.field_str("stt_backend"), Some("faster-whisper"));
    assert_eq!(saved.field_str("model_size"), Some("small"));
    assert_eq!(saved.field_str("llm_model"), Some("qwen2.5:3b"));
    assert_eq!(saved.field_bool("cleanup_enabled"), Some(true));
    assert_eq!(saved.field_str("input_device"), Some("USB mic"));
    assert_eq!(saved.field_str("hotkey"), Some("f19"));
    assert_eq!(saved.field_str("language"), Some("en"));
    assert_eq!(saved.field_i64("setup_version"), Some(1));
    assert_eq!(saved.field_str("cleanup_level"), Some("medium"));
    assert_eq!(
        saved.field_str("paste_last_hotkey"),
        Config::defaults_for(false).field_str("paste_last_hotkey")
    );
    assert_eq!(saved.field_str("command_hotkey"), Some("alt_r"));
    assert_eq!(saved.field_bool("pause_media_while_dictating"), Some(true));
    assert_eq!(saved.field_i64("max_recording_seconds"), Some(600));
    assert_eq!(agent.calls(), vec!["install"]);
}

#[test]
fn apply_disables_autostart_without_stopping_the_running_app() {
    for status in [
        "running (com.cortexrnd.localflow)",
        "loaded, not running (com.cortexrnd.localflow)",
        "not loaded (com.cortexrnd.localflow)",
    ] {
        let store = memory_store(Config::defaults_for(false));
        let choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
        let mut p = platform();
        p.system = "Darwin".into();
        let agent = FakeLaunchAgent::new(status);
        apply(&choices, &store, &p, &agent).unwrap();
        // Never the stopping `uninstall`: the agent may be running this app.
        assert_eq!(
            agent.calls(),
            vec!["status", "disable_autostart"],
            "{status}"
        );
        assert_eq!(store.saved().len(), 1);
    }
}

#[test]
fn apply_reports_autostart_status_errors_after_saving() {
    let store = memory_store(Config::defaults_for(false));
    let choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    let mut p = platform();
    p.system = "Darwin".into();
    let agent = FakeLaunchAgent::failing("launchctl missing");
    let err = apply(&choices, &store, &p, &agent).unwrap_err();
    assert!(err.to_string().contains("launchctl missing"));
    assert_eq!(agent.calls(), vec!["status"]);
    assert_eq!(store.saved().len(), 1);
}

#[test]
fn apply_does_not_uninstall_missing_launchagent() {
    let store = memory_store(Config::defaults_for(false));
    let choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    let mut p = platform();
    p.system = "Darwin".into();
    let agent = no_agent();
    apply(&choices, &store, &p, &agent).unwrap();
    assert_eq!(agent.calls(), vec!["status"]);
}

#[test]
fn apply_never_touches_the_launch_agent_off_macos() {
    let store = memory_store(Config::defaults_for(false));
    let choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, true);
    let agent = no_agent();
    apply(&choices, &store, &platform(), &agent).unwrap();
    assert!(agent.calls().is_empty());
}

#[test]
fn apply_disables_cleanup_when_no_model_is_selected() {
    let store = memory_store(Config::defaults_for(false));
    let choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    apply(&choices, &store, &platform(), &no_agent()).unwrap();
    let saved = &store.saved()[0];
    assert_eq!(saved.field_bool("cleanup_enabled"), Some(false));
    assert_eq!(
        saved.field_str("llm_model"),
        Config::defaults_for(false).field_str("llm_model")
    );
    assert_eq!(saved.field("language"), Some(&Value::Null));
}

#[test]
fn apply_keeps_non_ollama_provider_configuration() {
    let current = cfg(&[
        ("llm_provider", json!("openai-compatible")),
        ("llm_base_url", json!("https://example.test/v1")),
        ("llm_model", json!("configured-model")),
    ]);
    let store = memory_store(current);
    let mut choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    choices.llm_provider = "openai-compatible".into();
    apply(&choices, &store, &platform(), &no_agent()).unwrap();
    let saved = &store.saved()[0];
    assert_eq!(saved.field_str("llm_provider"), Some("openai-compatible"));
    assert_eq!(
        saved.field_str("llm_base_url"),
        Some("https://example.test/v1")
    );
    assert_eq!(saved.field_str("llm_model"), Some("configured-model"));
    assert_eq!(saved.field_bool("cleanup_enabled"), Some(true));
}

#[test]
fn apply_rejects_an_unknown_speech_model_without_saving() {
    let store = memory_store(Config::defaults_for(false));
    let choices = SetupChoices::new_for(false, "bogus", None, "", "alt_l", None, false);
    let err = apply(&choices, &store, &platform(), &no_agent()).unwrap_err();
    assert!(err.to_string().contains("unknown speech model: bogus"));
    assert!(store.saved().is_empty());
}

#[test]
fn apply_rejects_invalid_values_without_saving() {
    let store = memory_store(Config::defaults_for(false));
    let mut choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    choices.max_recording_seconds = -5;
    assert!(apply(&choices, &store, &platform(), &no_agent()).is_err());
    assert!(store.saved().is_empty());
}

#[test]
fn launch_agent_failures_surface_after_the_config_was_written() {
    let store = memory_store(Config::defaults_for(false));
    let choices = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    let mut p = platform();
    p.system = "Darwin".into();
    let err = apply(&choices, &store, &p, &FakeLaunchAgent::failing("launchctl")).unwrap_err();
    assert!(err.to_string().contains("launchctl"));
    assert_eq!(store.saved().len(), 1);
    let err = apply(&choices, &store, &p, &UnavailableLaunchAgent).unwrap_err();
    assert!(err.to_string().contains("not available"));
}

#[test]
fn file_store_round_trips_in_a_temp_dir_and_missing_file_loads_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("config.toml");
    let store = FileConfigStore::at(&path);
    assert_eq!(store.load().unwrap(), Config::default());
    let mut choices = SetupChoices::new_for(
        false,
        "fw-small",
        Some("llama3.2:1b"),
        "Mic é 日本",
        "f19",
        Some("fr"),
        false,
    );
    choices.cleanup_level = "medium".into();
    let written = apply(&choices, &store, &platform(), &no_agent()).unwrap();
    assert_eq!(written, path);
    let loaded = store.load().unwrap();
    assert_eq!(loaded.field_str("model_size"), Some("small"));
    assert_eq!(loaded.field_str("input_device"), Some("Mic é 日本"));
    assert_eq!(loaded.field_str("language"), Some("fr"));
    assert_eq!(loaded.field_i64("setup_version"), Some(1));
    assert_eq!(loaded.field_str("llm_model"), Some("llama3.2:1b"));
    assert_eq!(loaded.field_str("cleanup_level"), Some("medium"));
}

#[test]
fn setup_choices_defaults_match_python() {
    let mac = SetupChoices::new_for(true, "fw-base", None, "", "alt_l", None, false);
    assert_eq!(mac.paste_last_hotkey, "<ctrl>+<cmd>+v");
    let other = SetupChoices::new_for(false, "fw-base", None, "", "alt_l", None, false);
    assert_eq!(other.paste_last_hotkey, "<ctrl>+<shift>+v");
    assert_eq!(
        (
            other.llm_provider.as_str(),
            other.cleanup_level.as_str(),
            other.command_hotkey.as_str()
        ),
        ("ollama", "light", "alt_r")
    );
    assert_eq!(
        (other.polish_hotkey.as_str(), other.prompt_hotkey.as_str()),
        ("<ctrl>+<alt>+1", "<ctrl>+<alt>+2")
    );
    assert!(!other.pause_media_while_dictating);
    assert_eq!(other.max_recording_seconds, 1200);
    assert_eq!(HOTKEY_OPTIONS.len(), 6);
    assert_eq!(
        HOTKEY_OPTIONS[5],
        ("<cmd>+<shift>+<space>", "Press ⌘⇧Space to start/stop")
    );
}

// ---------------------------------------------------------------- audio ---

#[test]
fn block_level_is_the_capped_rms() {
    assert_eq!(block_level(&[]), 0.0);
    assert_eq!(block_level(&[0.0, 0.0]), 0.0);
    assert!((block_level(&[0.5, -0.5, 0.5, -0.5]) - 0.5).abs() < 1e-9);
    assert_eq!(block_level(&[3.0, -3.0]), 1.0);
}

struct FakeStream(Arc<AtomicUsize>);

#[test]
fn cancelled_meter_cannot_start_after_stop() {
    let mic = FakeMic::default();
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut monitor = MicLevelMonitor::new(None);
    monitor.stop();
    cancelled.store(true, Ordering::Release);
    let result = start_cancellable_capture(
        &cancelled,
        || {
            monitor.start(&mic)?;
            Ok(monitor)
        },
        |mut monitor| monitor.stop(),
    );
    assert!(result.is_err());
    assert!(mic.opened.lock().unwrap().is_empty());
}

#[test]
fn meter_cancelled_during_open_closes_before_returning() {
    let mic = FakeMic::default();
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let result = start_cancellable_capture(
        &cancelled,
        || {
            let mut monitor = MicLevelMonitor::new(None);
            monitor.start(&mic)?;
            cancelled.store(true, Ordering::Release);
            Ok(monitor)
        },
        |mut monitor| monitor.stop(),
    );
    assert!(result.is_err());
    assert_eq!(mic.stops.load(Ordering::SeqCst), 1);
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut monitor = start_cancellable_capture(
        &cancelled,
        || {
            let mut monitor = MicLevelMonitor::new(None);
            monitor.start(&mic)?;
            Ok(monitor)
        },
        |mut monitor| monitor.stop(),
    )
    .unwrap();
    monitor.stop();
    assert_eq!(mic.stops.load(Ordering::SeqCst), 2);
    assert!(start_cancellable_capture::<()>(
        &cancelled,
        || Err("denied".into()),
        |_| panic!("no capture to close")
    )
    .is_err());
}

impl MicInputStream for FakeStream {
    fn stop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeMic {
    opened: Mutex<Vec<(Option<String>, u32)>>,
    stops: Arc<AtomicUsize>,
    callback: Mutex<Option<BlockCallback>>,
    fail: bool,
}

impl MicInput for FakeMic {
    fn open(
        &self,
        device: Option<&str>,
        sample_rate: u32,
        on_block: BlockCallback,
    ) -> std::result::Result<Box<dyn MicInputStream>, String> {
        if self.fail {
            return Err("Permission denied".into());
        }
        self.opened
            .lock()
            .unwrap()
            .push((device.map(str::to_string), sample_rate));
        *self.callback.lock().unwrap() = Some(on_block);
        Ok(Box::new(FakeStream(self.stops.clone())))
    }
}

#[test]
fn mic_level_monitor_tracks_blocks_and_resets_on_stop() {
    let mic = FakeMic::default();
    let mut monitor = MicLevelMonitor::new(Some(""));
    assert_eq!(monitor.device, None);
    assert_eq!(monitor.level(), 0.0);
    monitor.start(&mic).unwrap();
    assert_eq!(mic.opened.lock().unwrap()[0], (None, 16000));
    let feed = |block: &[f32]| (mic.callback.lock().unwrap().as_ref().unwrap())(block);
    feed(&[0.25, -0.25]);
    assert!((monitor.level() - 0.25).abs() < 1e-9);
    feed(&[2.0]);
    assert_eq!(monitor.level(), 1.0);
    monitor.stop();
    assert_eq!(monitor.level(), 0.0);
    assert_eq!(mic.stops.load(Ordering::SeqCst), 1);
    monitor.stop();
    assert_eq!(mic.stops.load(Ordering::SeqCst), 1, "stop is idempotent");
}

#[test]
fn mic_level_monitor_reports_open_failures() {
    let mic = FakeMic {
        fail: true,
        ..FakeMic::default()
    };
    let mut monitor = MicLevelMonitor::new(Some("USB mic"));
    assert_eq!(monitor.device.as_deref(), Some("USB mic"));
    assert_eq!(monitor.start(&mic).unwrap_err(), "Permission denied");
    assert_eq!(monitor.level(), 0.0);
}

type Log = Arc<Mutex<Vec<String>>>;

struct FakeRecorder(Log);
impl AudioRecorder for FakeRecorder {
    fn start(&mut self) -> std::result::Result<(), String> {
        self.0.lock().unwrap().push("start".into());
        Ok(())
    }
    fn stop(&mut self) -> Vec<f32> {
        self.0.lock().unwrap().push("stop".into());
        vec![0.1, 0.2]
    }
}

struct FakeFactory(Log);
impl RecorderFactory for FakeFactory {
    fn create(&self, sample_rate: u32, device: Option<&str>) -> Box<dyn AudioRecorder> {
        self.0
            .lock()
            .unwrap()
            .push(format!("init {sample_rate} {device:?}"));
        Box::new(FakeRecorder(self.0.clone()))
    }
}

struct FakeTranscriber(Log);
impl Transcriber for FakeTranscriber {
    fn transcribe(&self, audio: &[f32]) -> std::result::Result<String, String> {
        self.0
            .lock()
            .unwrap()
            .push(format!("transcribe {}", audio.len()));
        Ok("hello".into())
    }
}

#[test]
fn try_dictation_records_and_transcribes() {
    let log: Log = Arc::default();
    let sleeps = Mutex::new(Vec::new());
    let result = try_dictation(
        0.0,
        Some("USB mic"),
        &FakeFactory(log.clone()),
        &FakeTranscriber(log.clone()),
        &|s| sleeps.lock().unwrap().push(s),
    );
    assert_eq!(result.unwrap(), "hello");
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "init 16000 Some(\"USB mic\")",
            "start",
            "stop",
            "transcribe 2"
        ]
    );
    assert_eq!(*sleeps.lock().unwrap(), vec![0.0]);
    // An empty device name means the default device.
    let log2: Log = Arc::default();
    try_dictation(
        1.0,
        Some(""),
        &FakeFactory(log2.clone()),
        &FakeTranscriber(log2.clone()),
        &|_| {},
    )
    .unwrap();
    assert_eq!(log2.lock().unwrap()[0], "init 16000 None");
}

#[test]
fn try_dictation_stops_the_recorder_even_if_waiting_panics() {
    let log: Log = Arc::default();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = try_dictation(
            1.0,
            None,
            &FakeFactory(log.clone()),
            &FakeTranscriber(log.clone()),
            &|_| panic!("interrupted"),
        );
    }));
    assert!(outcome.is_err());
    let entries = log.lock().unwrap().clone();
    assert_eq!(entries.last().map(String::as_str), Some("stop"));
    assert!(!entries.iter().any(|e| e.starts_with("transcribe")));
}

// ------------------------------------------------- setup footer and errors ---

const OLLAMA_DOWN: &str = "Could not reach Ollama at http://127.0.0.1:11434: connection refused";

/// Deterministic stand-in for 13pt semibold / 11pt regular AppKit text.
fn wide_chars(text: &str) -> f64 {
    text.chars().count() as f64 * 7.5
}

fn caption_chars(text: &str) -> f64 {
    text.chars().count() as f64 * 6.0
}

#[test]
fn cleanup_off_never_shows_an_ollama_error() {
    assert!(!cleanup_requires_ollama("ollama", None));
    assert_eq!(
        visible_ollama_error(SETUP_CLEANUP_STEP, "ollama", None, Some(OLLAMA_DOWN)),
        None
    );
    let status = footer_status(SETUP_CLEANUP_STEP, "", None, "");
    assert_eq!(status.text, "");
    assert!(!status.error);
}

#[test]
fn selected_ollama_model_shows_the_unavailable_error() {
    assert!(cleanup_requires_ollama("ollama", Some("llama3.2:1b")));
    let visible = visible_ollama_error(
        SETUP_CLEANUP_STEP,
        "ollama",
        Some("llama3.2:1b"),
        Some(OLLAMA_DOWN),
    );
    assert_eq!(visible, Some(OLLAMA_DOWN));
    let status = footer_status(SETUP_CLEANUP_STEP, "", visible, "");
    assert_eq!(status.text, OLLAMA_DOWN);
    assert!(status.error);
}

#[test]
fn non_ollama_provider_and_other_pages_hide_ollama_errors() {
    for provider in ["openai-compatible", "openai", ""] {
        assert!(!cleanup_requires_ollama(provider, Some("gpt-4o-mini")));
        assert_eq!(
            visible_ollama_error(
                SETUP_CLEANUP_STEP,
                provider,
                Some("gpt-4o-mini"),
                Some(OLLAMA_DOWN)
            ),
            None
        );
    }
    for step in [0, 1, 2, 4, 5, 6] {
        assert_eq!(
            visible_ollama_error(step, "ollama", Some("llama3.2:1b"), Some(OLLAMA_DOWN)),
            None
        );
    }
    assert_eq!(
        visible_ollama_error(SETUP_CLEANUP_STEP, "ollama", Some("llama3.2:1b"), Some("")),
        None
    );
}

#[test]
fn late_ollama_error_is_gated_by_the_current_selection() {
    // A check started while a model was selected fails after the user picked
    // "No cleanup": the stored error stays hidden until a model is selected.
    let stored = Some(OLLAMA_DOWN);
    assert_eq!(
        visible_ollama_error(SETUP_CLEANUP_STEP, "ollama", None, stored),
        None
    );
    assert_eq!(
        visible_ollama_error(SETUP_CLEANUP_STEP, "ollama", Some("qwen2.5:3b"), stored),
        Some(OLLAMA_DOWN)
    );
}

#[test]
fn footer_status_prefers_page_errors_then_ollama_then_status() {
    let page = footer_status(
        2,
        "Network connection interrupted.",
        None,
        "Download failed.",
    );
    assert_eq!(page.text, "Network connection interrupted.");
    assert!(page.error);
    let both = footer_status(SETUP_CLEANUP_STEP, "Save failed.", Some(OLLAMA_DOWN), "");
    assert_eq!(both.text, "Save failed.");
    let progress = footer_status(2, "", None, "43 / 78 MB");
    assert_eq!(progress.text, "43 / 78 MB");
    assert!(!progress.error);
    assert_eq!(footer_status(4, "", None, "stale").text, "");
}

#[test]
fn download_and_continue_fits_without_overlap() {
    for width in [800.0, 1100.0] {
        for cancel_visible in [false, true] {
            let layout = setup_footer_layout(
                width,
                wide_chars("Download & continue"),
                cancel_visible,
                wide_chars("Cancel"),
            );
            let needed = wide_chars("Download & continue") + 2.0 * FOOTER_BUTTON_PADDING;
            assert!(layout.primary.width >= needed, "{layout:?}");
            assert_eq!(layout.primary.right(), width - FOOTER_MARGIN);
            assert!(layout.cancel.right() + FOOTER_GAP <= layout.primary.x);
            let leftmost = if cancel_visible {
                layout.cancel.x
            } else {
                layout.primary.x
            };
            assert!(layout.status.right() + FOOTER_GAP <= leftmost, "{layout:?}");
            assert!(layout.status.x >= FOOTER_STATUS_X);
            assert!(layout.status.width > 200.0, "{layout:?}");
        }
    }
}

#[test]
fn short_footer_titles_keep_the_original_widths() {
    let layout = setup_footer_layout(800.0, wide_chars("Continue"), true, wide_chars("Cancel"));
    assert_eq!(layout.primary.width, FOOTER_PRIMARY_MIN_WIDTH);
    assert_eq!(layout.primary.x, 800.0 - 164.0);
    assert_eq!(layout.cancel.width, FOOTER_CANCEL_MIN_WIDTH);
    assert_eq!(layout.cancel.x, 800.0 - 280.0);
    // The status line no longer runs underneath the Cancel button.
    assert_eq!(layout.status.right(), layout.cancel.x - FOOTER_GAP);
}

#[test]
fn long_footer_errors_wrap_within_the_footer() {
    let layout = setup_footer_layout(800.0, wide_chars("Continue"), false, 0.0);
    let long = format!("{OLLAMA_DOWN}. Start Ollama, or choose No cleanup to continue without it.");
    let (lines, y, height) = footer_status_frame(&long, layout.status.width, 700.0, &caption_chars);
    assert!((2..=FOOTER_STATUS_MAX_LINES).contains(&lines), "{lines}");
    // Stays between the divider (height - 58) and the window bottom.
    assert!(y > 700.0 - 58.0, "{y}");
    assert!(y + height < 700.0, "{y} {height}");
    let (one, _, single) =
        footer_status_frame("43 / 78 MB", layout.status.width, 700.0, &caption_chars);
    assert_eq!(one, 1);
    assert!(single < height);
    let (empty, _, _) = footer_status_frame("", layout.status.width, 700.0, &caption_chars);
    assert_eq!(empty, 1);
}
