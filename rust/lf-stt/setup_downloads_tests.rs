use super::*;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::sync::{atomic::Ordering, mpsc, Arc, Mutex};
use std::time::Duration;

enum Reply {
    Body(u16, String),
    Stall(mpsc::Sender<bool>),
    /// A complete HTTP response, written as it is.
    Raw(String),
}
fn server(replies: Vec<Reply>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let thread = std::thread::spawn(move || {
        for reply in replies {
            let started = std::time::Instant::now();
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if started.elapsed() > Duration::from_secs(5) {
                            return;
                        }
                        std::thread::park_timeout(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            match reply {
                Reply::Body(code, body) => {
                    let _=write!(reader.get_mut(),"HTTP/1.1 {code} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                }
                Reply::Stall(closed) => {
                    reader
                        .get_mut()
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1001\r\n\r\n")
                        .unwrap();
                    reader.get_mut().write_all(&[0; 1000]).unwrap();
                    let _ = closed.send(matches!(reader.read(&mut [0]), Ok(0)));
                }
                Reply::Raw(response) => {
                    let _ = reader.get_mut().write_all(response.as_bytes());
                }
            }
        }
    });
    (url, thread)
}
fn model() -> NativeModel {
    NativeModel {
        repo: "test/native".into(),
        files: vec!["weights.bin".into()],
        format: "GGML",
    }
}
fn metadata(bytes: &[u8]) -> String {
    serde_json::json!({"sha":"a".repeat(40),"siblings":[{"rfilename":"weights.bin","size":bytes.len(),"lfs":{"sha256":format!("{:x}",Sha256::digest(bytes))}}]}).to_string()
}
/// Download `files` (name, contents) of the whisper.cpp repo, published at
/// revision `sha`, into the cache at `root`.
fn install_at(root: &Path, sha: &str, files: &[(&str, &[u8])]) {
    let siblings: Vec<_> = files
        .iter()
        .map(|(name, bytes)| {
            serde_json::json!({"rfilename": name, "size": bytes.len(),
                "lfs": {"sha256": format!("{:x}", Sha256::digest(bytes))}})
        })
        .collect();
    let mut replies = vec![Reply::Body(
        200,
        serde_json::json!({"sha": sha, "siblings": siblings}).to_string(),
    )];
    for (_, bytes) in files {
        replies.push(Reply::Body(200, String::from_utf8(bytes.to_vec()).unwrap()));
    }
    let (url, server) = server(replies);
    let native = NativeModel {
        repo: model_storage::WHISPER_CPP_REPO.into(),
        files: files.iter().map(|(name, _)| name.to_string()).collect(),
        format: "GGML",
    };
    native
        .download(root, &url, &|_, _| {}, &AtomicBool::new(false))
        .unwrap();
    server.join().unwrap();
}
fn whisper_repo(root: &Path) -> std::path::PathBuf {
    root.join(model_storage::repo_folder_name(
        model_storage::WHISPER_CPP_REPO,
    ))
}
/// An hf-hub client for the cache at `root`, as `downloads::model_file`
/// builds one, but for `endpoint` and without a token.
fn on_demand_api(root: &Path, endpoint: &str) -> hf_hub::api::sync::Api {
    hf_hub::api::sync::ApiBuilder::from_cache(hf_hub::Cache::new(root.into()))
        .with_endpoint(endpoint.into())
        .with_token(None)
        .with_progress(false)
        .build()
        .unwrap()
}
/// Open `name` of the whisper.cpp repo through the on-demand path (an engine
/// loading a size that is not installed), from a server publishing it at
/// revision `sha`: hf-hub downloads it and moves `refs/main` itself.
fn fetch_at(root: &Path, sha: &str, name: &str, bytes: &[u8]) -> Vec<u8> {
    let etag = format!("{:x}", Sha256::digest(bytes));
    // hf-hub's metadata probe (`Range: bytes=0-0`), then the download.
    let probe = format!(
        "HTTP/1.1 206 Partial Content\r\nx-repo-commit: {sha}\r\netag: \"{etag}\"\r\n\
         Content-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{}",
        bytes.len(),
        char::from(bytes[0]),
    );
    let (url, server) = server(vec![
        Reply::Raw(probe),
        Reply::Body(200, String::from_utf8(bytes.to_vec()).unwrap()),
    ]);
    let path = crate::downloads::model_file_from(
        &on_demand_api(root, &url),
        root,
        model_storage::WHISPER_CPP_REPO,
        name,
    )
    .unwrap();
    server.join().unwrap();
    std::fs::read(path).unwrap()
}
/// The installed contents of a whisper.cpp file, as the app resolves it
/// (`cached_model_file` and `inspect` must agree).
fn installed(root: &Path, name: &str) -> Option<Vec<u8>> {
    let native = NativeModel {
        repo: model_storage::WHISPER_CPP_REPO.into(),
        files: vec![name.into()],
        format: "GGML",
    };
    let Some(path) =
        crate::downloads::cached_model_file(root, model_storage::WHISPER_CPP_REPO, name)
    else {
        assert_eq!(native.inspect(root), Inspection::default(), "{name}");
        return None;
    };
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(
        native.inspect(root),
        Inspection {
            installed: true,
            bytes: bytes.len() as u64
        }
    );
    Some(bytes)
}

#[test]
fn second_size_after_ref_moves_keeps_first_installed() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    install_at(root.path(), &old, &[("ggml-tiny.bin", b"tiny weights")]);
    install_at(root.path(), &new, &[("ggml-base.bin", b"base weights")]);
    let repo = whisper_repo(root.path());
    assert_eq!(
        std::fs::read_to_string(repo.join("refs/main")).unwrap(),
        new
    );
    assert_eq!(
        installed(root.path(), "ggml-tiny.bin").unwrap(),
        b"tiny weights"
    );
    assert_eq!(
        installed(root.path(), "ggml-base.bin").unwrap(),
        b"base weights"
    );
    // The cache layout is unchanged: the same relative link into `blobs`.
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(repo.join("snapshots").join(&new).join("ggml-tiny.bin")).unwrap(),
        std::fs::read_link(repo.join("snapshots").join(&old).join("ggml-tiny.bin")).unwrap()
    );
}

#[test]
fn deleted_blob_is_not_resurrected() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    install_at(
        root.path(),
        &old,
        &[
            ("ggml-tiny.bin", b"tiny weights"),
            ("ggml-small.bin", b"small weights"),
        ],
    );
    let repo = whisper_repo(root.path());
    let tiny_blob = format!("{:x}", Sha256::digest(b"tiny weights"));
    std::fs::remove_file(repo.join("blobs").join(tiny_blob)).unwrap();
    install_at(root.path(), &new, &[("ggml-base.bin", b"base weights")]);
    let carried = repo.join("snapshots").join(&new).join("ggml-tiny.bin");
    #[cfg(unix)]
    {
        assert_eq!(installed(root.path(), "ggml-tiny.bin"), None);
        assert!(carried.symlink_metadata().is_err(), "no dangling link");
    }
    // Without symlinks the snapshot entry is a hard link or copy, so removing
    // the blobs path does not invalidate its bytes; carrying it is correct.
    #[cfg(not(unix))]
    {
        assert_eq!(
            installed(root.path(), "ggml-tiny.bin").unwrap(),
            b"tiny weights"
        );
        assert!(carried.is_file());
    }
    // Intact files of the same old revision still carry forward.
    assert_eq!(
        installed(root.path(), "ggml-small.bin").unwrap(),
        b"small weights"
    );
    assert_eq!(
        installed(root.path(), "ggml-base.bin").unwrap(),
        b"base weights"
    );
}

#[test]
fn same_name_in_new_revision_wins() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    install_at(
        root.path(),
        &old,
        &[
            ("ggml-tiny.bin", b"old tiny"),
            ("ggml-small.bin", b"small weights"),
        ],
    );
    install_at(root.path(), &new, &[("ggml-tiny.bin", b"new tiny weights")]);
    assert_eq!(
        installed(root.path(), "ggml-tiny.bin").unwrap(),
        b"new tiny weights"
    );
    assert_eq!(
        installed(root.path(), "ggml-small.bin").unwrap(),
        b"small weights"
    );
    // The old revision keeps its own file.
    let repo = whisper_repo(root.path());
    let old_tiny = repo.join("snapshots").join(&old).join("ggml-tiny.bin");
    assert_eq!(std::fs::read(old_tiny).unwrap(), b"old tiny");
}

#[test]
fn on_demand_download_after_ref_moves_keeps_earlier_sizes() {
    let root = tempfile::tempdir().unwrap();
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    let medium: (&str, &[u8]) = ("ggml-medium.bin", b"medium weights");
    // Setup installs tiny and small at a; small's blob is then deleted.
    install_at(root.path(), &a, &[tiny, small]);
    let repo = whisper_repo(root.path());
    let small_blob = format!("{:x}", Sha256::digest(small.1));
    std::fs::remove_file(repo.join("blobs").join(small_blob)).unwrap();
    // An engine opens base, published at b: hf-hub fetches it and moves the ref.
    assert_eq!(fetch_at(root.path(), &b, base.0, base.1), base.1);
    assert_eq!(std::fs::read_to_string(repo.join("refs/main")).unwrap(), b);
    assert_eq!(installed(root.path(), tiny.0).unwrap(), tiny.1);
    assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
    let carried = repo.join("snapshots").join(&b).join(small.0);
    #[cfg(unix)]
    {
        assert_eq!(installed(root.path(), small.0), None);
        assert!(carried.symlink_metadata().is_err(), "no dangling link");
    }
    // Hard-linked or copied snapshot entries remain valid after the blobs
    // path is removed (see deleted_blob_is_not_resurrected).
    #[cfg(not(unix))]
    {
        assert_eq!(installed(root.path(), small.0).unwrap(), small.1);
        assert!(carried.is_file());
    }
    // Both installed sizes open again with no request: the endpoint is unreachable.
    let offline = on_demand_api(root.path(), "http://127.0.0.1:0");
    for (name, bytes) in [tiny, base] {
        let path = crate::downloads::model_file_from(
            &offline,
            root.path(),
            model_storage::WHISPER_CPP_REPO,
            name,
        )
        .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    // A later setup download at c keeps them as well.
    install_at(root.path(), &c, &[medium]);
    for (name, bytes) in [tiny, base, medium] {
        assert_eq!(installed(root.path(), name).unwrap(), bytes);
    }
    #[cfg(unix)]
    assert_eq!(installed(root.path(), small.0), None);
    #[cfg(not(unix))]
    assert_eq!(installed(root.path(), small.0).unwrap(), small.1);
}

#[test]
fn carry_forward_links_only_what_the_cache_vouches_for() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("models--test--native");
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    // No ref, a malformed ref, the same revision, a missing old snapshot.
    assert_eq!(carry_forward_previous_snapshot(&repo, &new), Ok(()));
    std::fs::create_dir_all(repo.join("refs")).unwrap();
    for previous in [
        "not a commit".to_owned(),
        format!("{new}\n"),
        format!("{old}\n"),
    ] {
        std::fs::write(repo.join("refs/main"), previous).unwrap();
        assert_eq!(carry_forward_previous_snapshot(&repo, &new), Ok(()));
    }
    assert!(!repo.join("snapshots").exists());

    let (from, to) = (
        repo.join("snapshots").join(&old),
        repo.join("snapshots").join(&new),
    );
    for directory in [from.join("nested"), to.clone(), repo.join("blobs")] {
        std::fs::create_dir_all(directory).unwrap();
    }
    std::fs::write(repo.join("blobs/kept"), b"kept").unwrap();
    std::fs::write(repo.join("blobs/empty"), b"").unwrap();
    std::fs::write(root.path().join("outside"), b"outside").unwrap();
    std::fs::write(from.join("plain.bin"), b"plain").unwrap();
    std::fs::write(from.join("empty.bin"), b"").unwrap();
    std::fs::write(from.join("taken.bin"), b"old").unwrap();
    std::fs::write(to.join("taken.bin"), b"new").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("../../blobs/kept", from.join("link.bin")).unwrap();
        symlink("../../../blobs/kept", from.join("nested/deep.bin")).unwrap();
        symlink("../../blobs/empty", from.join("empty-link.bin")).unwrap();
        symlink("../../blobs/gone", from.join("dangling.bin")).unwrap();
        symlink(root.path().join("outside"), from.join("absolute.bin")).unwrap();
        symlink("../../../outside", from.join("escape.bin")).unwrap();
        symlink("../../blobs", from.join("directory.bin")).unwrap();
    }
    std::fs::write(repo.join("refs/main"), &old).unwrap();
    assert_eq!(carry_forward_previous_snapshot(&repo, &new), Ok(()));
    assert_eq!(std::fs::read(to.join("plain.bin")).unwrap(), b"plain");
    assert_eq!(std::fs::read(to.join("taken.bin")).unwrap(), b"new");
    assert!(to.join("empty.bin").symlink_metadata().is_err());
    #[cfg(unix)]
    {
        let link = std::fs::read_link(to.join("link.bin")).unwrap();
        assert_eq!(link, Path::new("../../blobs/kept"));
        assert_eq!(std::fs::read(to.join("nested/deep.bin")).unwrap(), b"kept");
        for skipped in [
            "empty-link.bin",
            "dangling.bin",
            "absolute.bin",
            "escape.bin",
            "directory.bin",
        ] {
            assert!(to.join(skipped).symlink_metadata().is_err(), "{skipped}");
        }
    }
}

#[test]
fn native_download_installs_standard_hf_snapshot_and_reports_exact_size() {
    let root = tempfile::tempdir().unwrap();
    let native = model();
    assert_eq!(native.inspect(root.path()), Inspection::default());
    let bytes = b"native weights";
    let (url, server) = server(vec![
        Reply::Body(200, metadata(bytes)),
        Reply::Body(200, String::from_utf8_lossy(bytes).into_owned()),
    ]);
    let events = Mutex::new(Vec::new());
    native
        .download(
            root.path(),
            &url,
            &|d, t| events.lock().unwrap().push((d, t)),
            &AtomicBool::new(false),
        )
        .unwrap();
    server.join().unwrap();
    assert_eq!(
        native.inspect(root.path()),
        Inspection {
            installed: true,
            bytes: bytes.len() as u64
        }
    );
    let file = hf_hub::Cache::new(root.path().into())
        .model(native.repo.clone())
        .get("weights.bin")
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert_eq!(
        *events.lock().unwrap().last().unwrap(),
        (bytes.len() as u64, bytes.len() as u64)
    );
    std::fs::remove_file(file).unwrap();
    assert!(!native.inspect(root.path()).installed);
    let (url, thread) = self::server(vec![Reply::Body(200, metadata(bytes))]);
    native
        .download(root.path(), &url, &|_, _| {}, &AtomicBool::new(false))
        .unwrap();
    thread.join().unwrap();
    assert!(native.inspect(root.path()).installed);
}

#[test]
fn missing_files_metadata_integrity_and_network_never_report_installed() {
    for (meta, code, body) in [
        (metadata(b"abc"), 500, "unavailable"),
        (metadata(b"abc"), 200, "bad"),
        (metadata(b"abc"), 200, "ab"),
        ("{}".into(), 200, ""),
        (
            serde_json::json!({"sha":"a".repeat(40),"siblings":[]}).to_string(),
            200,
            "",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let native = model();
        let mut replies = vec![Reply::Body(200, meta)];
        if !body.is_empty() {
            replies.push(Reply::Body(code, body.into()));
        }
        let (url, server) = server(replies);
        assert!(native
            .download(root.path(), &url, &|_, _| {}, &AtomicBool::new(false))
            .is_err());
        assert!(!native.inspect(root.path()).installed);
        server.join().unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    assert!(model()
        .download(
            root.path(),
            "http://127.0.0.1:0",
            &|_, _| {},
            &AtomicBool::new(false)
        )
        .is_err());
    let mut invalid = model();
    invalid.files = vec!["../outside".into()];
    assert!(invalid
        .download(
            root.path(),
            "http://127.0.0.1:0",
            &|_, _| {},
            &AtomicBool::new(false)
        )
        .unwrap_err()
        .contains("Invalid native"));
}

#[test]
fn cancel_aborts_stalled_download_and_removes_partial_not_cache() {
    let root = tempfile::tempdir().unwrap();
    let (ready, entered) = mpsc::channel();
    let (closed, disconnected) = mpsc::channel();
    let (url, server) = server(vec![
        Reply::Body(200, metadata(&vec![0; 1000])),
        Reply::Stall(closed),
    ]);
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let path = root.path().to_path_buf();
    let (reply, done) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        reply
            .send(model().download(
                &path,
                &url,
                &|done, _| {
                    if done == 1000 {
                        ready.send(()).unwrap();
                    }
                },
                &stop,
            ))
            .unwrap()
    });
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    let blobs = root.path().join("models--test--native/blobs");
    let partial = std::fs::read_dir(&blobs).unwrap().next().unwrap().unwrap();
    assert_eq!(std::fs::read(partial.path()).unwrap(), vec![0; 1000]);
    cancel.store(true, Ordering::Release);
    assert!(done
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap_err()
        .contains("cancelled"));
    assert!(disconnected.recv_timeout(Duration::from_secs(2)).unwrap());
    worker.join().unwrap();
    server.join().unwrap();
    assert!(!model().inspect(root.path()).installed);
    assert_eq!(
        std::fs::read_dir(root.path().join("models--test--native/blobs"))
            .unwrap()
            .count(),
        0
    );
    assert!(model()
        .download(
            root.path(),
            "http://127.0.0.1:0",
            &|_, _| panic!("cancelled"),
            &AtomicBool::new(true)
        )
        .unwrap_err()
        .contains("cancelled"));
}

/// A future that resolves once `fire` is called from another thread.
#[derive(Clone, Default)]
struct Trigger(Arc<Mutex<(bool, Option<std::task::Waker>)>>);
impl Trigger {
    fn fire(&self) {
        let mut state = self.0.lock().unwrap();
        state.0 = true;
        if let Some(waker) = state.1.take() {
            waker.wake();
        }
    }
    async fn wait(self) {
        std::future::poll_fn(|cx| {
            let mut state = self.0.lock().unwrap();
            if state.0 {
                return std::task::Poll::Ready(());
            }
            state.1 = Some(cx.waker().clone());
            std::task::Poll::Pending
        })
        .await
    }
}

#[test]
fn snapshot_interrupt_drops_active_transfer_and_writes_no_ref() {
    let root = tempfile::tempdir().unwrap();
    let (ready, entered) = mpsc::channel();
    let (closed, disconnected) = mpsc::channel();
    let (url, server) = server(vec![
        Reply::Body(200, metadata(&vec![0; 1000])),
        Reply::Stall(closed),
    ]);
    let trigger = Trigger::default();
    let interrupt = trigger.clone().wait();
    let path = root.path().to_path_buf();
    let worker = std::thread::spawn(move || {
        download_snapshot(
            "test/native",
            &path,
            &url,
            |done, _| {
                if done == 1000 {
                    ready.send(()).unwrap();
                }
            },
            interrupt,
        )
    });
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    let repo = root.path().join("models--test--native");
    let partial = std::fs::read_dir(repo.join("blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(partial.path()).unwrap(), vec![0; 1000]);
    trigger.fire();
    assert_eq!(worker.join().unwrap(), Err(INTERRUPTED.to_owned()));
    // The transfer future was dropped: connection closed, temp file gone.
    assert!(disconnected.recv_timeout(Duration::from_secs(2)).unwrap());
    server.join().unwrap();
    assert!(!partial.path().exists());
    assert_eq!(std::fs::read_dir(repo.join("blobs")).unwrap().count(), 0);
    assert!(!repo.join("refs").exists());
    assert_eq!(
        std::fs::read_dir(repo.join("snapshots").join("a".repeat(40)))
            .unwrap()
            .count(),
        0
    );
    // An interrupt that never fires leaves a normal snapshot download intact.
    let bytes = b"snapshot weights";
    let (url, server) = self::server(vec![
        Reply::Body(200, metadata(bytes)),
        Reply::Body(200, String::from_utf8_lossy(bytes).into_owned()),
    ]);
    download_snapshot(
        "test/native",
        root.path(),
        &url,
        |_, _| {},
        std::future::pending(),
    )
    .unwrap();
    server.join().unwrap();
    assert!(model().inspect(root.path()).installed);
}

/// Like `tokio::signal::ctrl_c`, the interrupt is a byte written synchronously
/// (here from the final progress report, just before integrity check and
/// fsync) that only wakes its listener once the runtime's I/O driver is
/// polled. The commit must observe it instead of reporting success.
#[cfg(unix)]
#[test]
fn snapshot_interrupt_during_final_commit_publishes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let bytes = b"final weights";
    let (url, server) = server(vec![
        Reply::Body(200, metadata(bytes)),
        Reply::Body(200, String::from_utf8_lossy(bytes).into_owned()),
    ]);
    let (mut signal, listener) = std::os::unix::net::UnixStream::pair().unwrap();
    listener.set_nonblocking(true).unwrap();
    let interrupt = async move {
        let listener = tokio::net::UnixStream::from_std(listener).unwrap();
        listener.readable().await.unwrap();
    };
    let result = download_snapshot(
        "test/native",
        root.path(),
        &url,
        |done, total| {
            if total > 0 && done == total {
                signal.write_all(b"\x03").unwrap();
            }
        },
        interrupt,
    );
    server.join().unwrap();
    assert_eq!(result, Err(INTERRUPTED.to_owned()));
    let repo = root.path().join("models--test--native");
    assert_eq!(std::fs::read_dir(repo.join("blobs")).unwrap().count(), 0);
    assert!(!repo.join("refs").exists());
    assert_eq!(
        std::fs::read_dir(repo.join("snapshots").join("a".repeat(40)))
            .unwrap()
            .count(),
        0
    );
}

/// Models an interrupt first observed after the ref commit (e.g. Ctrl+C that
/// lands during the synchronous `create_ref` write). The interrupt future
/// never wakes itself: it stays pending until `refs/main` holds the commit,
/// so it can only fire if the transfer yields after publishing the ref. As
/// in Python, the download reports interruption but keeps the complete cache.
#[test]
fn snapshot_interrupt_observed_after_ref_commit_keeps_complete_cache() {
    let root = tempfile::tempdir().unwrap();
    let bytes = b"committed weights";
    let (url, server) = server(vec![
        Reply::Body(200, metadata(bytes)),
        Reply::Body(200, String::from_utf8_lossy(bytes).into_owned()),
    ]);
    let commit = "a".repeat(40);
    let repo = root.path().join("models--test--native");
    let main_ref = repo.join("refs").join("main");
    let interrupt = std::future::poll_fn(|_| {
        if std::fs::read(&main_ref).is_ok_and(|content| content == commit.as_bytes()) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    });
    let result = download_snapshot("test/native", root.path(), &url, |_, _| {}, interrupt);
    server.join().unwrap();
    assert_eq!(result, Err(INTERRUPTED.to_owned()));
    assert_eq!(std::fs::read(&main_ref).unwrap(), commit.as_bytes());
    assert_eq!(
        model().inspect(root.path()),
        Inspection {
            installed: true,
            bytes: bytes.len() as u64
        }
    );
    let blob = repo
        .join("blobs")
        .join(format!("{:x}", Sha256::digest(bytes)));
    assert_eq!(std::fs::read(blob).unwrap(), bytes);
    assert_eq!(
        std::fs::read(repo.join("snapshots").join(&commit).join("weights.bin")).unwrap(),
        bytes
    );
}

#[test]
fn native_formats_are_separate_from_python_and_require_all_onnx_files() {
    #[cfg(feature = "whisper")]
    {
        let native = native_model("mlx-whisper", "base").unwrap();
        assert_eq!(native.repo, model_storage::WHISPER_CPP_REPO);
        assert_eq!(native.files, vec!["ggml-base.bin"]);
        assert_eq!(native.format, "GGML");
        let root = tempfile::tempdir().unwrap();
        let python_repo = model_storage::faster_whisper_repo("base").unwrap();
        let directory = root.path().join(format!(
            "models--{}/snapshots/{}",
            python_repo.replace('/', "--"),
            "b".repeat(40)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("model.bin"), b"python weights").unwrap();
        let python = hf_hub::Cache::new(root.path().into()).model(python_repo);
        python.create_ref(&"b".repeat(40)).unwrap();
        assert!(python.get("model.bin").is_some());
        assert!(!native.inspect(root.path()).installed);
        assert!(native_model("faster-whisper", "distil-large-v3").is_err());
    }
    #[cfg(feature = "parakeet")]
    {
        let root = tempfile::tempdir().unwrap();
        let native = native_model("parakeet", "large-v3").unwrap();
        let directory = root.path().join(format!(
            "models--{}/snapshots/{}",
            native.repo.replace('/', "--"),
            "a".repeat(40)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let cache = hf_hub::Cache::new(root.path().into()).model(native.repo.clone());
        cache.create_ref(&"a".repeat(40)).unwrap();
        for file in native.files.iter().take(3) {
            std::fs::write(directory.join(file), b"weights").unwrap();
        }
        assert!(!native.inspect(root.path()).installed);
        std::fs::write(directory.join(native.files.last().unwrap()), b"tokens").unwrap();
        assert!(native.inspect(root.path()).installed);
        assert_eq!(native.format, "ONNX");
    }
}
