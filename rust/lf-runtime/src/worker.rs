//! The worker thread and per-job model snapshots (`app._worker_loop`,
//! `app.RuntimeModels`). Model clients are rebuilt only between jobs, so a
//! running job always keeps the models it started with.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use lf_core::config::Config;
use lf_core::history::HistoryStore;
use lf_core::perf_ledger::PerfLedger;
use lf_providers::LlmProvider;

use crate::controller::{Job, JobKind};
use crate::engine::SpeechEngine;
use crate::pipeline::{process_job_guarded, HotCommandHook, Models, PerfContext, Vocabulary};
use crate::status::write_last_text;

pub type LlmFactory = Arc<dyn Fn(&Config) -> Option<Box<dyn LlmProvider>> + Send + Sync>;
pub type SttFactory = Arc<dyn Fn(&Config) -> Result<Arc<dyn SpeechEngine>, String> + Send + Sync>;
pub type VocabularyFn = Arc<dyn Fn(&Config) -> Vocabulary + Send + Sync>;
pub type Deliver = Arc<dyn Fn(&Job, Option<String>, bool) + Send + Sync>;

static RESULT_COMMIT: Mutex<()> = Mutex::new(());

pub enum WorkItem {
    Job(Job),
    /// A job and when it was queued (the perf ledger's `queue_ms`).
    QueuedJob(Job, Instant),
    /// The LLM group changed: rebuild the cleanup/transform client.
    ReloadLlm(Arc<Config>),
    /// The speech group changed: load the new model, keep the old on failure.
    ReloadStt(Arc<Config>),
    /// A recording started: load the speech model now if it is not loaded,
    /// so the job that follows does not pay the load.
    PrepareSpeech,
    Shutdown,
}

pub struct Worker {
    pub config: Arc<dyn Fn() -> Arc<Config> + Send + Sync>,
    pub vocabulary: VocabularyFn,
    pub history: Option<HistoryStore>,
    pub speech: Arc<dyn SpeechEngine>,
    pub build_llm: LlmFactory,
    pub build_stt: SttFactory,
    pub deliver: Deliver,
    pub last_text_path: Option<PathBuf>,
    /// Where job timings go (each job also honours `perf_metrics`); `None`
    /// records nothing.
    pub perf: Option<PerfLedger>,
    /// Optional voice hot-command hook run on live `dictate` jobs after STT.
    pub hot_commands: Option<Arc<dyn HotCommandHook>>,
}

impl Worker {
    /// Process work until shutdown. The LLM client is built here, on the
    /// worker thread that uses it.
    pub fn run(self, rx: Receiver<WorkItem>) {
        self.run_until(rx, Arc::new(AtomicBool::new(false)));
    }

    pub fn run_until(mut self, rx: Receiver<WorkItem>, stop: Arc<AtomicBool>) {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let config = (self.config)();
        let mut llm = (self.build_llm)(&config);
        let mut fast_llm = self.build_fast_llm(&config);
        while let Ok(item) = rx.recv() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            match item {
                WorkItem::Shutdown => return,
                WorkItem::ReloadLlm(config) => {
                    llm = (self.build_llm)(&config);
                    fast_llm = self.build_fast_llm(&config);
                }
                WorkItem::ReloadStt(config) => match (self.build_stt)(&config) {
                    Ok(engine) => match engine.load() {
                        Ok(()) => {
                            let old = std::mem::replace(&mut self.speech, engine);
                            old.unload();
                            log::info!("speech model reloaded");
                        }
                        Err(e) => {
                            log::error!("speech model failed to load; keeping the old one: {e}")
                        }
                    },
                    Err(e) => {
                        log::error!("could not build the speech model; keeping the old one: {e}")
                    }
                },
                WorkItem::PrepareSpeech => {
                    if !self.speech.loaded() {
                        if let Err(e) = self.speech.load() {
                            log::warn!("speech model preload failed: {e}");
                        }
                    }
                }
                WorkItem::Job(job) => {
                    self.process_queued(job, None, llm.as_deref(), fast_llm.as_deref(), &stop)
                }
                WorkItem::QueuedJob(job, at) => {
                    self.process_queued(job, Some(at), llm.as_deref(), fast_llm.as_deref(), &stop)
                }
            }
        }
    }

    fn build_fast_llm(&self, config: &Config) -> Option<Box<dyn LlmProvider>> {
        config
            .fast_model_config()
            .and_then(|fast| (self.build_llm)(&fast))
    }

    #[cfg(test)]
    fn process(
        &self,
        job: Job,
        llm: Option<&dyn LlmProvider>,
        fast_llm: Option<&dyn LlmProvider>,
        stop: &AtomicBool,
    ) {
        self.process_queued(job, None, llm, fast_llm, stop)
    }

    fn process_queued(
        &self,
        job: Job,
        queued_at: Option<Instant>,
        llm: Option<&dyn LlmProvider>,
        fast_llm: Option<&dyn LlmProvider>,
        stop: &AtomicBool,
    ) {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let config = (self.config)();
        let vocab = (self.vocabulary)(&config);
        let llm = if job.kind == JobKind::Dictate && config.uses_light_cleanup() {
            fast_llm.or(llm)
        } else {
            llm
        };
        let models = Models {
            speech: self.speech.as_ref(),
            llm,
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            process_job_guarded(
                &job,
                &config,
                &models,
                &vocab,
                self.history.as_ref(),
                self.perf
                    .as_ref()
                    .map(|ledger| PerfContext { ledger, queued_at }),
                self.hot_commands.as_deref(),
                &|| stop.load(Ordering::Acquire),
                || {
                    let guard = RESULT_COMMIT
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    (!stop.load(Ordering::Acquire)).then_some(guard)
                },
            )
        }));
        let ((text, error), _commit) = outcome.unwrap_or_else(|_| {
            log::error!("worker failed to process job");
            ((None, true), None)
        });
        if stop.load(Ordering::Acquire) {
            return;
        }
        if let (Some(text), Some(path)) = (&text, &self.last_text_path) {
            if let Err(e) = write_last_text(text, path) {
                log::error!("could not write last text: {e}");
            }
        }
        drop(_commit);
        if stop.load(Ordering::Acquire) {
            return;
        }
        (self.deliver)(&job, text, error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lf_providers::{Health, ModelInfo, ProviderError};
    use serde_json::json;
    use std::sync::mpsc;
    use std::time::Duration;

    struct Speech {
        text: &'static str,
        gate: Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
    }
    impl SpeechEngine for Speech {
        fn load(&self) -> Result<(), String> {
            Ok(())
        }
        fn unload(&self) {}
        fn transcribe(&self, _: &[f32], _: Option<&str>) -> Result<String, String> {
            if let Some((entered, release)) = &self.gate {
                entered.send(()).unwrap();
                release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            Ok(self.text.into())
        }
    }

    struct RecordingLlm(String, Arc<Mutex<Vec<String>>>);

    impl LlmProvider for RecordingLlm {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn offline(&self) -> bool {
            true
        }
        fn complete(&self, _: &str, _: &str, _: Option<i64>) -> Result<String, ProviderError> {
            self.1.lock().unwrap().push(self.0.clone());
            Ok("Cleaned text.".into())
        }
        fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            unreachable!()
        }
        fn healthcheck(&self) -> Health {
            unreachable!()
        }
    }

    #[test]
    fn only_light_dictation_uses_fast_model() {
        for (level, expected) in [
            ("light", vec!["main", "fast", "main", "main"]),
            ("medium", vec!["main", "main", "main", "main"]),
        ] {
            let mut config = Config::default();
            config.set_field("llm_model", json!("main"));
            config.set_field("cleanup_level", json!(level));
            let config = Arc::new(config);
            let calls = Arc::new(Mutex::new(Vec::new()));
            let capture = calls.clone();
            let initial = config.clone();
            let worker = Worker {
                config: Arc::new(move || initial.clone()),
                vocabulary: Arc::new(|_| Vocabulary::default()),
                history: None,
                speech: Arc::new(Speech {
                    text: "this transcript has enough words",
                    gate: None,
                }),
                build_llm: Arc::new(move |config| {
                    Some(Box::new(RecordingLlm(
                        config.field_str("llm_model").unwrap().into(),
                        capture.clone(),
                    )))
                }),
                build_stt: Arc::new(|_| unreachable!()),
                deliver: Arc::new(|_, _, error| assert!(!error)),
                last_text_path: None,
                perf: None,
                hot_commands: None,
            };
            let job = Job {
                kind: JobKind::Dictate,
                audio: Some(vec![0.2; 16000]),
                app_info: None,
                selection: String::new(),
                preset: None,
                clipboard_before: None,
            };
            let mut updated = (*config).clone();
            updated.set_field("llm_fast_model", json!("fast"));
            let (tx, rx) = mpsc::channel();
            for item in [
                WorkItem::Job(job.clone()),
                WorkItem::ReloadLlm(Arc::new(updated)),
                WorkItem::Job(job.clone()),
                WorkItem::Job(Job {
                    kind: JobKind::Command,
                    ..job.clone()
                }),
                WorkItem::Job(Job {
                    kind: JobKind::Transform,
                    preset: Some("polish".into()),
                    selection: "rough text".into(),
                    ..job
                }),
                WorkItem::Shutdown,
            ] {
                tx.send(item).unwrap();
            }
            worker.run(rx);
            assert_eq!(*calls.lock().unwrap(), expected);
        }
    }

    #[test]
    fn queued_jobs_record_timings_but_never_text_in_the_perf_ledger() {
        use lf_core::perf_ledger::{Kind, LlmLabels, Status, SttLabels};
        let dir = tempfile::tempdir().unwrap();
        let ledger = PerfLedger::new(dir.path().join("perf").join("events.jsonl"));
        let mut config = Config::default();
        config.set_field("llm_model", json!("main"));
        config.set_field("cleanup_level", json!("medium"));
        config.set_field("model_size", json!("tiny"));
        let config = Arc::new(config);
        let current = Arc::new(Mutex::new(config.clone()));
        let reader = current.clone();
        let worker = Worker {
            config: Arc::new(move || reader.lock().unwrap().clone()),
            vocabulary: Arc::new(|_| Vocabulary::default()),
            history: None,
            speech: Arc::new(Speech {
                text: "secret transcript words for the ledger",
                gate: None,
            }),
            build_llm: Arc::new(|config| {
                Some(Box::new(RecordingLlm(
                    config.field_str("llm_model").unwrap().into(),
                    Arc::default(),
                )))
            }),
            build_stt: Arc::new(|_| unreachable!()),
            deliver: Arc::new(|_, _, _| {}),
            last_text_path: None,
            perf: Some(ledger.clone()),
            hot_commands: None,
        };
        let job = Job {
            kind: JobKind::Dictate,
            audio: Some(vec![0.2; 16000]),
            app_info: Some(crate::context::AppInfo {
                name: "Secret App".into(),
                bundle_id: "com.secret.app".into(),
            }),
            selection: String::new(),
            preset: None,
            clipboard_before: None,
        };
        let llm = (worker.build_llm)(&config);
        let stop = AtomicBool::new(false);
        worker.process_queued(
            job.clone(),
            Some(Instant::now()),
            llm.as_deref(),
            None,
            &stop,
        );
        let mut off = (*config).clone();
        off.set_field("perf_metrics", json!(false));
        *current.lock().unwrap() = Arc::new(off);
        worker.process_queued(job, Some(Instant::now()), llm.as_deref(), None, &stop);

        let events = ledger.read_events();
        assert_eq!(events.len(), 1, "perf_metrics = false records nothing");
        let event = &events[0];
        assert_eq!((event.kind, event.status), (Kind::Dictate, Status::Ok));
        assert_eq!(event.audio_s, Some(1.0));
        assert!(event.queue_ms.is_some() && event.stt_ms.is_some());
        assert!(event.llm_ms.is_some() && event.render_ms.is_some());
        assert!(event.total_ms.is_some());
        assert_eq!(event.paste_ms, None);
        assert_eq!(event.stt, Some(SttLabels::new("auto", "tiny", "auto")));
        assert_eq!(event.llm, Some(LlmLabels::new("ollama", "main")));
        assert!(event.chars.unwrap() > 0);
        let raw = std::fs::read_to_string(ledger.path()).unwrap();
        for private in ["secret", "Secret", "transcript", "com.secret"] {
            assert!(!raw.contains(private), "{private} leaked: {raw}");
        }
    }

    #[test]
    fn stopped_inference_cannot_overwrite_restarted_history_or_paste_last() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("history.db");
        let clips = root.path().join("clips");
        let last = root.path().join("last-text");
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let mut config = Config::default();
        config.set_field("cleanup_enabled", serde_json::json!(false));
        let config = Arc::new(config);
        let worker = |speech: Arc<dyn SpeechEngine>| {
            let (config, delivered) = (config.clone(), delivered.clone());
            Worker {
                config: Arc::new(move || config.clone()),
                vocabulary: Arc::new(|_| Vocabulary::default()),
                history: Some(
                    HistoryStore::open(Some(database.clone()), Some(clips.clone()), true).unwrap(),
                ),
                speech,
                build_llm: Arc::new(|_| None),
                build_stt: Arc::new(|_| unreachable!()),
                deliver: Arc::new(move |_, text, error| {
                    assert!(!error);
                    delivered.lock().unwrap().push(text);
                }),
                last_text_path: Some(last.clone()),
                perf: None,
                hot_commands: None,
            }
        };
        let job = Job {
            kind: JobKind::Dictate,
            audio: Some(vec![0.2; 16000]),
            app_info: None,
            selection: String::new(),
            preset: None,
            clipboard_before: None,
        };
        let (entered, blocked) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let old = worker(Arc::new(Speech {
            text: "stale result",
            gate: Some((entered, Mutex::new(released))),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let old_job = job.clone();
        let old = std::thread::spawn(move || old.process(old_job, None, None, &stopped));
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        stop.store(true, Ordering::Release);
        worker(Arc::new(Speech {
            text: "new result",
            gate: None,
        }))
        .process(job, None, None, &AtomicBool::new(false));
        release.send(()).unwrap();
        old.join().unwrap();
        let history = HistoryStore::open(Some(database), Some(clips.clone()), true).unwrap();
        assert_eq!(history.latest_text("").unwrap(), "new result");
        assert_eq!(history.recent(100, None, 0).unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(last).unwrap().trim(), "new result");
        assert_eq!(*delivered.lock().unwrap(), vec![Some("new result".into())]);
        assert_eq!(std::fs::read_dir(clips).unwrap().count(), 1);
    }

    #[test]
    fn stopped_dictation_does_not_invoke_hot_command_hook() {
        use crate::pipeline::HotCommandHook;
        use std::sync::atomic::AtomicUsize;

        struct CountingHook(Arc<AtomicUsize>);
        impl HotCommandHook for CountingHook {
            fn intercept(&self, _raw_text: &str, _config: &Config, _vocab: &Vocabulary) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst);
                true
            }
        }

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let mut config = Config::default();
        config.set_field("cleanup_enabled", serde_json::json!(false));
        let config = Arc::new(config);
        let (entered, blocked) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let worker = Worker {
            config: Arc::new(move || config.clone()),
            vocabulary: Arc::new(|_| Vocabulary::default()),
            history: None,
            speech: Arc::new(Speech {
                text: "launch claude fix the bug",
                gate: Some((entered, Mutex::new(released))),
            }),
            build_llm: Arc::new(|_| None),
            build_stt: Arc::new(|_| unreachable!()),
            deliver: Arc::new({
                let delivered = delivered.clone();
                move |_, text, _| delivered.lock().unwrap().push(text)
            }),
            last_text_path: None,
            perf: None,
            hot_commands: Some(Arc::new(CountingHook(hook_calls.clone()))),
        };
        let job = Job {
            kind: JobKind::Dictate,
            audio: Some(vec![0.2; 16000]),
            app_info: None,
            selection: String::new(),
            preset: None,
            clipboard_before: None,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let handle = std::thread::spawn(move || worker.process(job, None, None, &stopped));
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        stop.store(true, Ordering::Release);
        release.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            0,
            "hot-command hook must not run after dictation was stopped during transcription"
        );
        assert!(delivered.lock().unwrap().is_empty());
    }
}
