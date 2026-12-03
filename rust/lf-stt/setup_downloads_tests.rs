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
/// A fake hub started by [`server`].
struct Server {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Vec<String>>,
}
impl Server {
    /// Stop the fake and return the request line of every connection it took.
    fn join(self) -> std::thread::Result<Vec<String>> {
        self.stop.store(true, Ordering::Release);
        self.thread.join()
    }
}
/// A fake hub that answers `replies` in order, whatever is requested, then
/// 404, and records the request line of every connection.
fn server(replies: Vec<Reply>) -> (String, Server) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        let mut requests = Vec::new();
        loop {
            let started = std::time::Instant::now();
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if stopped.load(Ordering::Acquire)
                            || started.elapsed() > Duration::from_secs(5)
                        {
                            return requests;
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
            // The request head ends at an empty line, or at EOF.
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                head.push(line);
            }
            let request = head
                .first()
                .map_or("", |line| line.trim_end_matches("\r\n"));
            requests.push(request.to_owned());
            match replies.next() {
                Some(Reply::Body(code, body)) => {
                    let _=write!(reader.get_mut(),"HTTP/1.1 {code} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                }
                Some(Reply::Stall(closed)) => {
                    reader
                        .get_mut()
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1001\r\n\r\n")
                        .unwrap();
                    reader.get_mut().write_all(&[0; 1000]).unwrap();
                    let _ = closed.send(matches!(reader.read(&mut [0]), Ok(0)));
                }
                Some(Reply::Raw(response)) => {
                    let _ = reader.get_mut().write_all(response.as_bytes());
                }
                None => {
                    let _ = reader.get_mut().write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        }
    });
    (url, Server { stop, thread })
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
fn sha256hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
/// Stands in for the git blob id of `bytes`: 40 hex digits, not its SHA-256.
fn git_id(bytes: &[u8]) -> String {
    sha256hex(&[b"blob ".as_slice(), bytes].concat())[..40].to_owned()
}
/// The hub's listing of the whole whisper.cpp repo at revision `sha`
/// (`?blobs=true`): two small git files, and `published` (name, contents) as
/// LFS files.
fn revision(sha: &str, published: &[(&str, &[u8])]) -> String {
    let mut siblings = vec![
        serde_json::json!({"rfilename": ".gitattributes", "blobId": git_id(b"attributes"),
            "size": 1477}),
        serde_json::json!({"rfilename": "README.md", "blobId": git_id(b"readme"), "size": 2779}),
    ];
    siblings.extend(published.iter().map(|(name, bytes)| {
        serde_json::json!({"rfilename": name, "blobId": git_id(bytes), "size": bytes.len(),
            "lfs": {"sha256": sha256hex(bytes), "size": bytes.len(), "pointerSize": 134}})
    }));
    serde_json::json!({"id": model_storage::WHISPER_CPP_REPO, "sha": sha, "siblings": siblings})
        .to_string()
}
/// The request line of the whisper.cpp listing of revision `rev` (setup asks
/// for "main").
fn listing_request(rev: &str) -> String {
    let repo = model_storage::WHISPER_CPP_REPO;
    format!("GET /api/models/{repo}/revision/{rev}?blobs=true HTTP/1.1")
}
/// The request line of a download of the whisper.cpp file `name` at revision
/// `rev` (hf-hub asks for "main", setup for the commit).
fn resolve_request(rev: &str, name: &str) -> String {
    let repo = model_storage::WHISPER_CPP_REPO;
    format!("GET /{repo}/resolve/{rev}/{name} HTTP/1.1")
}
/// Download `download` of the whisper.cpp repo, which publishes `published`
/// (name, contents) at revision `sha`, into the cache at `root`. Returns the
/// request lines the hub received.
fn install_at(
    root: &Path,
    sha: &str,
    published: &[(&str, &[u8])],
    download: &[&str],
) -> Vec<String> {
    let mut replies = vec![Reply::Body(200, revision(sha, published))];
    for name in download {
        let (_, bytes) = published
            .iter()
            .find(|(file, _)| file == name)
            .unwrap_or_else(|| panic!("{name} is not published"));
        replies.push(Reply::Body(200, String::from_utf8(bytes.to_vec()).unwrap()));
    }
    let (url, server) = server(replies);
    let native = NativeModel {
        repo: model_storage::WHISPER_CPP_REPO.into(),
        files: download.iter().map(|name| name.to_string()).collect(),
        format: "GGML",
    };
    native
        .download(root, &url, &|_, _| {}, &AtomicBool::new(false))
        .unwrap();
    server.join().unwrap()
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
/// revision `sha`: hf-hub downloads it and moves `refs/main` itself. The
/// server then answers `listing`, which is requested only if the ref moved.
/// Returns the file's contents and the request lines the hub received.
fn fetch_at(
    root: &Path,
    sha: &str,
    name: &str,
    bytes: &[u8],
    listing: Reply,
) -> (Vec<u8>, Vec<String>) {
    // hf-hub's metadata probe (`Range: bytes=0-0`), then the download. As the
    // hub does for LFS files, the probe names the blob in `x-linked-etag`.
    let probe = format!(
        "HTTP/1.1 206 Partial Content\r\nx-repo-commit: {sha}\r\n\
         x-linked-etag: \"{}\"\r\netag: \"{}\"\r\n\
         Content-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{}",
        sha256hex(bytes),
        git_id(bytes),
        bytes.len(),
        char::from(bytes[0]),
    );
    let (url, server) = server(vec![
        Reply::Raw(probe),
        Reply::Body(200, String::from_utf8(bytes.to_vec()).unwrap()),
        listing,
    ]);
    let path = crate::downloads::model_file_from(
        &on_demand_api(root, &url),
        root,
        model_storage::WHISPER_CPP_REPO,
        name,
    )
    .unwrap();
    let requests = server.join().unwrap();
    (std::fs::read(path).unwrap(), requests)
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
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    // The hub lists every size, unchanged at both revisions.
    let published = [tiny, base, small];
    install_at(root.path(), &old, &published, &[tiny.0]);
    let requests = install_at(root.path(), &new, &published, &[base.0]);
    // The listing setup fetches anyway decides what is carried.
    assert_eq!(
        requests,
        [listing_request("main"), resolve_request(&new, base.0)]
    );
    let repo = whisper_repo(root.path());
    assert_eq!(
        std::fs::read_to_string(repo.join("refs/main")).unwrap(),
        new
    );
    assert_eq!(installed(root.path(), tiny.0).unwrap(), tiny.1);
    assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
    // Listed but never installed: nothing is invented.
    assert_eq!(installed(root.path(), small.0), None);
    // The cache layout is unchanged: the same relative link into `blobs`.
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(repo.join("snapshots").join(&new).join(tiny.0)).unwrap(),
        std::fs::read_link(repo.join("snapshots").join(&old).join(tiny.0)).unwrap()
    );
}

#[test]
fn deleted_blob_is_not_resurrected() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let published = [tiny, small, base];
    install_at(root.path(), &old, &published, &[tiny.0, small.0]);
    let repo = whisper_repo(root.path());
    std::fs::remove_file(repo.join("blobs").join(sha256hex(tiny.1))).unwrap();
    install_at(root.path(), &new, &published, &[base.0]);
    // On every platform an entry is carried only as a link of its blob, so
    // without the blob there is nothing to carry.
    assert_eq!(installed(root.path(), tiny.0), None);
    let snapshots = repo.join("snapshots");
    let carried = snapshots.join(&new).join(tiny.0);
    assert!(carried.symlink_metadata().is_err());
    assert!(snapshots.join(&old).join(tiny.0).symlink_metadata().is_ok());
    // Intact files of the same old revision still carry forward.
    assert_eq!(installed(root.path(), small.0).unwrap(), small.1);
    assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
}

#[test]
fn same_name_in_new_revision_wins() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    install_at(
        root.path(),
        &old,
        &[("ggml-tiny.bin", b"old tiny"), small],
        &["ggml-tiny.bin", small.0],
    );
    install_at(
        root.path(),
        &new,
        &[("ggml-tiny.bin", b"new tiny weights"), small],
        // Small is unchanged and installed again: its new entry wins too.
        &["ggml-tiny.bin", small.0],
    );
    assert_eq!(
        installed(root.path(), "ggml-tiny.bin").unwrap(),
        b"new tiny weights"
    );
    assert_eq!(installed(root.path(), small.0).unwrap(), small.1);
    // The old revision keeps its own file.
    let repo = whisper_repo(root.path());
    let old_tiny = repo.join("snapshots").join(&old).join("ggml-tiny.bin");
    assert_eq!(std::fs::read(old_tiny).unwrap(), b"old tiny");
}

#[test]
fn setup_does_not_carry_weights_changed_upstream() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    // The same length, so only the blob name tells the two apart.
    let (v1, v2): (&[u8], &[u8]) = (b"tiny weights", b"TINY WEIGHTS");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let a_files = [("ggml-tiny.bin", v1), base];
    let b_files = [("ggml-tiny.bin", v2), base];
    install_at(root.path(), &a, &a_files, &["ggml-tiny.bin"]);
    install_at(root.path(), &b, &b_files, &[base.0]);
    // Tiny changed upstream: its old weights are not offered as b's.
    assert_eq!(installed(root.path(), "ggml-tiny.bin"), None);
    let snapshots = whisper_repo(root.path()).join("snapshots");
    let carried = snapshots.join(&b).join("ggml-tiny.bin");
    assert!(carried.symlink_metadata().is_err());
    let old_tiny = snapshots.join(&a).join("ggml-tiny.bin");
    assert_eq!(std::fs::read(old_tiny).unwrap(), v1);
    // An explicit download then gets the new weights.
    let requests = install_at(root.path(), &b, &b_files, &["ggml-tiny.bin"]);
    assert_eq!(requests.len(), 2);
    assert_eq!(installed(root.path(), "ggml-tiny.bin").unwrap(), v2);
    assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
}

#[test]
fn files_missing_from_the_target_revision_are_not_carried() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    install_at(root.path(), &a, &[tiny, small, base], &[tiny.0, small.0]);
    // Small is gone upstream at b.
    install_at(root.path(), &b, &[tiny, base], &[base.0]);
    assert_eq!(installed(root.path(), tiny.0).unwrap(), tiny.1);
    assert_eq!(installed(root.path(), small.0), None);
    let snapshots = whisper_repo(root.path()).join("snapshots");
    assert!(snapshots.join(&b).join(small.0).symlink_metadata().is_err());
    assert!(snapshots.join(&a).join(small.0).symlink_metadata().is_ok());
}

/// Setup writes snapshot entries as hard links of their blobs, or copies,
/// where it cannot create symlinks (Windows); reproduced here on any platform.
#[test]
fn hard_linked_snapshot_entries_carry_and_copies_do_not() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    let medium: (&str, &[u8]) = ("ggml-medium.bin", b"medium weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let published = [tiny, small, medium, base];
    install_at(root.path(), &a, &published, &[tiny.0, small.0, medium.0]);
    let repo = whisper_repo(root.path());
    let (old, blobs) = (repo.join("snapshots").join(&a), repo.join("blobs"));
    for (name, bytes) in [tiny, small, medium] {
        let (entry, blob) = (old.join(name), blobs.join(sha256hex(bytes)));
        std::fs::remove_file(&entry).unwrap();
        if name == small.0 {
            std::fs::copy(&blob, &entry).unwrap();
        } else {
            std::fs::hard_link(&blob, &entry).unwrap();
        }
    }
    std::fs::remove_file(blobs.join(sha256hex(medium.1))).unwrap();
    install_at(root.path(), &b, &published, &[base.0]);
    assert_eq!(installed(root.path(), tiny.0).unwrap(), tiny.1);
    let carried = repo.join("snapshots").join(&b).join(tiny.0);
    assert!(carried.symlink_metadata().unwrap().is_file());
    assert!(same_file::is_same_file(&carried, blobs.join(sha256hex(tiny.1))).unwrap());
    // A copy cannot be tied to its blob, and medium's blob is gone.
    for name in [small.0, medium.0] {
        assert_eq!(installed(root.path(), name), None, "{name}");
        let entry = repo.join("snapshots").join(&b).join(name);
        assert!(entry.symlink_metadata().is_err(), "{name}");
    }
}

#[test]
fn on_demand_download_after_ref_moves_keeps_earlier_sizes() {
    let root = tempfile::tempdir().unwrap();
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    let medium: (&str, &[u8]) = ("ggml-medium.bin", b"medium weights");
    // The hub lists every size, unchanged at a, b and c.
    let published = [tiny, base, small, medium];
    // Setup installs tiny and small at a; small's blob is then deleted.
    install_at(root.path(), &a, &published, &[tiny.0, small.0]);
    let repo = whisper_repo(root.path());
    std::fs::remove_file(repo.join("blobs").join(sha256hex(small.1))).unwrap();
    // An engine opens base, published at b: hf-hub fetches it and moves the
    // ref, then the listing of b decides what is carried.
    let (bytes, requests) = fetch_at(
        root.path(),
        &b,
        base.0,
        base.1,
        Reply::Body(200, revision(&b, &published)),
    );
    assert_eq!(bytes, base.1);
    assert_eq!(
        requests,
        [
            resolve_request("main", base.0),
            resolve_request("main", base.0),
            listing_request(&b)
        ]
    );
    assert_eq!(std::fs::read_to_string(repo.join("refs/main")).unwrap(), b);
    assert_eq!(installed(root.path(), tiny.0).unwrap(), tiny.1);
    assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
    // An entry whose blob is gone is not carried, on any platform.
    assert_eq!(installed(root.path(), small.0), None);
    let carried = repo.join("snapshots").join(&b).join(small.0);
    assert!(carried.symlink_metadata().is_err(), "no dangling link");
    // Both installed sizes open again with no request.
    let (url, hub) = server(vec![]);
    let offline = on_demand_api(root.path(), &url);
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
    assert_eq!(hub.join().unwrap(), Vec::<String>::new());
    // A later setup download at c keeps them as well.
    install_at(root.path(), &c, &published, &[medium.0]);
    for (name, bytes) in [tiny, medium] {
        assert_eq!(installed(root.path(), name).unwrap(), bytes);
    }
    assert_eq!(installed(root.path(), small.0), None);
    // hf-hub links base into b where it can create symlinks (always on unix);
    // an entry it moved there instead cannot be tied to a blob.
    let linked = repo
        .join("snapshots")
        .join(&b)
        .join(base.0)
        .symlink_metadata()
        .unwrap()
        .is_symlink();
    assert_eq!(
        installed(root.path(), base.0).as_deref(),
        linked.then_some(base.1)
    );
}

#[test]
fn on_demand_does_not_carry_weights_changed_upstream() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    // The same length, so only the blob name tells the two apart.
    let (v1, v2): (&[u8], &[u8]) = (b"tiny weights", b"TINY WEIGHTS");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    // At b tiny changed and small was removed.
    let a_files = [("ggml-tiny.bin", v1), base, small];
    let b_files = [("ggml-tiny.bin", v2), base];
    install_at(root.path(), &a, &a_files, &["ggml-tiny.bin", small.0]);
    let listing = || Reply::Body(200, revision(&b, &b_files));
    let (bytes, requests) = fetch_at(root.path(), &b, base.0, base.1, listing());
    assert_eq!(bytes, base.1);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2], listing_request(&b));
    assert_eq!(installed(root.path(), "ggml-tiny.bin"), None);
    assert_eq!(installed(root.path(), small.0), None);
    let repo = whisper_repo(root.path());
    let stale = repo.join("snapshots").join(&b).join("ggml-tiny.bin");
    assert!(
        stale.symlink_metadata().is_err(),
        "no entry, not even a link"
    );
    let old_tiny = repo.join("snapshots").join(&a).join("ggml-tiny.bin");
    assert_eq!(std::fs::read(old_tiny).unwrap(), v1);
    // An explicit download then gets the new weights; the ref stays at b, so
    // the listing is not requested again.
    let (bytes, requests) = fetch_at(root.path(), &b, "ggml-tiny.bin", v2, listing());
    assert_eq!(bytes, v2);
    assert_eq!(requests.len(), 2);
    assert_eq!(installed(root.path(), "ggml-tiny.bin").unwrap(), v2);
    assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
}

#[test]
fn on_demand_requests_metadata_only_when_the_ref_moves() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let small: (&str, &[u8]) = ("ggml-small.bin", b"small weights");
    let published = [tiny, base, small];
    let listing = |sha: &str| Reply::Body(200, revision(sha, &published));
    // No previous ref.
    let (bytes, requests) = fetch_at(root.path(), &a, base.0, base.1, listing(&a));
    assert_eq!(bytes, base.1);
    assert_eq!(
        requests,
        [
            resolve_request("main", base.0),
            resolve_request("main", base.0)
        ]
    );
    // The ref does not move.
    let (bytes, requests) = fetch_at(root.path(), &a, tiny.0, tiny.1, listing(&a));
    assert_eq!(bytes, tiny.1);
    assert_eq!(requests.len(), 2);
    // Already cached: no request at all.
    let (url, hub) = server(vec![]);
    let path = crate::downloads::model_file_from(
        &on_demand_api(root.path(), &url),
        root.path(),
        model_storage::WHISPER_CPP_REPO,
        base.0,
    )
    .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), base.1);
    assert_eq!(hub.join().unwrap(), Vec::<String>::new());
    // The ref moves, but the snapshot it named is gone: nothing to carry.
    let repo = whisper_repo(root.path());
    std::fs::remove_dir_all(repo.join("snapshots").join(&a)).unwrap();
    let (bytes, requests) = fetch_at(root.path(), &b, small.0, small.1, listing(&b));
    assert_eq!(bytes, small.1);
    assert_eq!(requests.len(), 2);
    assert_eq!(std::fs::read_to_string(repo.join("refs/main")).unwrap(), b);
}

#[test]
fn on_demand_untrusted_listing_carries_nothing() {
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let tiny: (&str, &[u8]) = ("ggml-tiny.bin", b"tiny weights");
    let base: (&str, &[u8]) = ("ggml-base.bin", b"base weights");
    let published = [tiny, base];
    // A failed request, a body that is not a listing, another revision's listing.
    for listing in [
        Reply::Body(500, "unavailable".into()),
        Reply::Body(200, "not json".into()),
        Reply::Body(200, revision(&c, &published)),
    ] {
        let root = tempfile::tempdir().unwrap();
        install_at(root.path(), &a, &published, &[tiny.0]);
        // The file opens anyway: the download is kept.
        let (bytes, requests) = fetch_at(root.path(), &b, base.0, base.1, listing);
        assert_eq!(bytes, base.1);
        assert_eq!(requests[2], listing_request(&b));
        let repo = whisper_repo(root.path());
        assert_eq!(std::fs::read_to_string(repo.join("refs/main")).unwrap(), b);
        assert_eq!(installed(root.path(), base.0).unwrap(), base.1);
        assert_eq!(installed(root.path(), tiny.0), None);
        let snapshots = repo.join("snapshots");
        assert!(snapshots.join(&b).join(tiny.0).symlink_metadata().is_err());
        assert!(snapshots.join(&a).join(tiny.0).symlink_metadata().is_ok());
        // Nor is anything linked for the revision a mismatched listing names.
        assert!(snapshots.join(&c).symlink_metadata().is_err());
    }
}

#[test]
fn carry_forward_links_only_what_the_cache_vouches_for() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("models--test--native");
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    // Blob names. k, x, h and d hold 4 bytes; g is a git blob id; e is empty;
    // `missing` is never written.
    let (k, n, g, x) = (
        sha256hex(b"kept"),
        sha256hex(b"nested"),
        git_id(b"git"),
        sha256hex(b"else"),
    );
    let (e, h, d, missing) = (
        sha256hex(b""),
        sha256hex(b"hard"),
        sha256hex(b"gone"),
        sha256hex(b"missing"),
    );
    // Each entry that must be skipped is listed with its own length, so that
    // only the check it is about fails.
    fn lfs(name: &str, oid: &str, size: usize) -> serde_json::Value {
        serde_json::json!({"rfilename": name, "size": size, "lfs": {"sha256": oid}})
    }
    let siblings = [
        lfs("link.bin", &k, 4),
        lfs("nested/deep.bin", &n, 6),
        serde_json::json!({"rfilename": "git.json", "size": 3, "blobId": g}),
        serde_json::json!({"rfilename": "lfs-first.bin", "size": 3, "blobId": g,
            "lfs": {"sha256": k}}),
        lfs("changed.bin", &x, 4),
        lfs("wrong-size.bin", &k, 5),
        serde_json::json!({"rfilename": "bad-oid.bin", "size": 4, "blobId": "../../../outside"}),
        lfs("empty-link.bin", &e, 0),
        lfs("dangling.bin", &missing, 7),
        lfs("absolute.bin", &k, 4),
        lfs("escape.bin", &k, 4),
        lfs("directory.bin", &k, 4),
        lfs("hard.bin", &h, 4),
        lfs("copy.bin", &h, 4),
        lfs("other-hard.bin", &k, 4),
        lfs("hard-gone.bin", &d, 4),
        lfs("empty.bin", &e, 0),
        lfs("taken.bin", &h, 4),
        lfs("dir/inner.bin", &h, 4),
        lfs("via.bin", &k, 4),
        lfs("route.bin", &x, 4),
        lfs("linked-blob.bin", &sha256hex(b"linked"), 4),
        serde_json::json!({"rfilename": "outside-hard.bin", "size": 4,
            "blobId": format!("../../elsewhere/{k}")}),
    ];
    let listing = |sha: &str| {
        serde_json::from_value::<crate::downloads::Metadata>(
            serde_json::json!({"sha": sha, "siblings": siblings}),
        )
        .unwrap()
    };
    let target = listing(&new);
    // No ref, a malformed ref, the same revision, a missing old snapshot.
    assert_eq!(carry_forward_previous_snapshot(&repo, &target), Ok(()));
    std::fs::create_dir_all(repo.join("refs")).unwrap();
    for previous in [
        "not a commit".to_owned(),
        format!("{new}\n"),
        format!("{old}\n"),
    ] {
        std::fs::write(repo.join("refs/main"), previous).unwrap();
        assert_eq!(carry_forward_previous_snapshot(&repo, &target), Ok(()));
    }
    assert!(!repo.join("snapshots").exists());

    let (from, to, blobs) = (
        repo.join("snapshots").join(&old),
        repo.join("snapshots").join(&new),
        repo.join("blobs"),
    );
    let elsewhere = root.path().join("elsewhere");
    for directory in [from.join("nested"), from.join("dir"), to.clone()] {
        std::fs::create_dir_all(directory).unwrap();
    }
    for directory in [blobs.clone(), elsewhere.clone()] {
        std::fs::create_dir_all(directory).unwrap();
    }
    for (oid, bytes) in [
        (&k, &b"kept"[..]),
        (&n, b"nested"),
        (&g, b"git"),
        (&x, b"else"),
        (&e, b""),
        (&h, b"hard"),
        (&d, b"gone"),
    ] {
        std::fs::write(blobs.join(oid), bytes).unwrap();
    }
    std::fs::write(elsewhere.join(&k), b"kept").unwrap();
    // Entries that are files, as setup writes them without symlinks.
    std::fs::hard_link(blobs.join(&h), from.join("hard.bin")).unwrap();
    std::fs::copy(blobs.join(&h), from.join("copy.bin")).unwrap();
    std::fs::hard_link(blobs.join(&h), from.join("other-hard.bin")).unwrap();
    std::fs::hard_link(blobs.join(&d), from.join("hard-gone.bin")).unwrap();
    std::fs::remove_file(blobs.join(&d)).unwrap();
    std::fs::write(from.join("empty.bin"), b"").unwrap();
    std::fs::hard_link(blobs.join(&h), from.join("taken.bin")).unwrap();
    std::fs::write(to.join("taken.bin"), b"new").unwrap();
    std::fs::hard_link(blobs.join(&h), from.join("dir/inner.bin")).unwrap();
    std::fs::write(to.join("dir"), b"a file").unwrap();
    // A file outside `blobs`, listed under a blob name that walks out to it.
    std::fs::hard_link(elsewhere.join(&k), from.join("outside-hard.bin")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let blob = |oid: &str| format!("../../blobs/{oid}");
        symlink(blob(&k), from.join("link.bin")).unwrap();
        symlink(format!("../../../blobs/{n}"), from.join("nested/deep.bin")).unwrap();
        symlink(blob(&g), from.join("git.json")).unwrap();
        symlink(blob(&g), from.join("lfs-first.bin")).unwrap();
        symlink(blob(&k), from.join("changed.bin")).unwrap();
        symlink(blob(&k), from.join("unlisted.bin")).unwrap();
        symlink(blob(&k), from.join("wrong-size.bin")).unwrap();
        symlink(blob(&k), from.join("bad-oid.bin")).unwrap();
        symlink(blob(&e), from.join("empty-link.bin")).unwrap();
        symlink(blob(&missing), from.join("dangling.bin")).unwrap();
        symlink(blobs.join(&k), from.join("absolute.bin")).unwrap();
        symlink(format!("../../../elsewhere/{k}"), from.join("escape.bin")).unwrap();
        symlink("../../blobs", from.join("directory.bin")).unwrap();
        // A link that reaches blob k through a sibling entry, whose namesake
        // in the new snapshot is that revision's own, different file.
        symlink(blob(&k), from.join("route.bin")).unwrap();
        symlink("route.bin", from.join("via.bin")).unwrap();
        std::fs::write(to.join("route.bin"), b"new route").unwrap();
        // A "blob" that is itself a link out of `blobs`, and an entry that is
        // a hard link of the file it leads to.
        let linked = blobs.join(sha256hex(b"linked"));
        symlink(format!("../../elsewhere/{k}"), linked).unwrap();
        std::fs::hard_link(elsewhere.join(&k), from.join("linked-blob.bin")).unwrap();
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"\xff.bin");
        std::os::unix::fs::symlink(format!("../../blobs/{k}"), from.join(name)).unwrap();
    }
    std::fs::write(repo.join("refs/main"), &old).unwrap();
    // A target that is not a commit is a no-op too.
    assert_eq!(
        carry_forward_previous_snapshot(&repo, &listing("not a commit")),
        Ok(())
    );
    let not_a_commit = repo.join("snapshots").join("not a commit");
    assert!(not_a_commit.symlink_metadata().is_err());

    assert_eq!(carry_forward_previous_snapshot(&repo, &target), Ok(()));
    let hard = to.join("hard.bin");
    assert!(hard.symlink_metadata().unwrap().is_file());
    assert!(same_file::is_same_file(&hard, blobs.join(&h)).unwrap());
    // The new revision's own files win.
    assert_eq!(std::fs::read(to.join("taken.bin")).unwrap(), b"new");
    assert!(to.join("dir").symlink_metadata().unwrap().is_file());
    assert_eq!(std::fs::read(to.join("dir")).unwrap(), b"a file");
    #[cfg(unix)]
    {
        let link = std::fs::read_link(to.join("link.bin")).unwrap();
        assert_eq!(link, Path::new(&format!("../../blobs/{k}")));
        let deep = std::fs::read(to.join("nested/deep.bin")).unwrap();
        assert_eq!(deep, b"nested");
        assert_eq!(std::fs::read(to.join("git.json")).unwrap(), b"git");
        // A carried link is the standard one to the blob itself, whatever
        // route the old link took to it.
        let via = std::fs::read_link(to.join("via.bin")).unwrap();
        assert_eq!(via, Path::new(&format!("../../blobs/{k}")));
        assert_eq!(std::fs::read(to.join("via.bin")).unwrap(), b"kept");
        assert_eq!(std::fs::read(to.join("route.bin")).unwrap(), b"new route");
    }
    for skipped in [
        "lfs-first.bin",
        "changed.bin",
        "unlisted.bin",
        "wrong-size.bin",
        "bad-oid.bin",
        "empty-link.bin",
        "dangling.bin",
        "absolute.bin",
        "escape.bin",
        "directory.bin",
        "copy.bin",
        "other-hard.bin",
        "hard-gone.bin",
        "empty.bin",
        "outside-hard.bin",
        "linked-blob.bin",
    ] {
        assert!(to.join(skipped).symlink_metadata().is_err(), "{skipped}");
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"\xff.bin");
        assert!(to.join(name).symlink_metadata().is_err(), "\\xff.bin");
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
