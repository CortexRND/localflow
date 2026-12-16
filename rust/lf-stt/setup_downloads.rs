//! Native engine artifacts in the standard, Python-compatible HF cache layout.
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use fs2::FileExt;
use lf_providers::transfer;
use reqwest::{RequestBuilder, Response, Url};
use sha2::{Digest, Sha256};

use crate::downloads::Metadata;
use crate::model_storage;

#[derive(Clone, Debug)]
pub struct NativeModel {
    pub repo: String,
    pub files: Vec<String>,
    pub format: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    pub installed: bool,
    pub bytes: u64,
}

pub fn native_model(backend: &str, size: &str) -> Result<NativeModel, String> {
    let native = crate::factory::canonical_backend(backend).map_err(|e| e.to_string())?;
    if !crate::factory::backend_available(backend) {
        return Err(format!("{native} feature is not compiled in."));
    }
    let (repo, files, format) = if native == "whisper-cpp" {
        (
            model_storage::WHISPER_CPP_REPO,
            vec![model_storage::whisper_cpp_file(size)
                .ok_or_else(|| format!("Unsupported GGML model size: {size}"))?],
            "GGML",
        )
    } else {
        (
            model_storage::PARAKEET_ONNX_REPO,
            model_storage::PARAKEET_ONNX_FILES.to_vec(),
            "ONNX",
        )
    };
    Ok(NativeModel {
        repo: repo.into(),
        files: files.into_iter().map(str::to_owned).collect(),
        format,
    })
}

impl NativeModel {
    fn validate(&self) -> Result<(), String> {
        if !valid_repo_id(&self.repo)
            || self.files.is_empty()
            || self.files.iter().any(|s| {
                s.is_empty()
                    || Path::new(s).components().count() != 1
                    || !matches!(
                        Path::new(s).components().next(),
                        Some(std::path::Component::Normal(_))
                    )
            })
        {
            return Err("Invalid native model artifact path.".into());
        }
        Ok(())
    }

    pub fn inspect(&self, root: &Path) -> Inspection {
        if self.validate().is_err() {
            return Inspection::default();
        }
        let cache = hf_hub::Cache::new(root.into()).model(self.repo.clone());
        let sizes: Vec<_> = self
            .files
            .iter()
            .filter_map(|f| {
                cache
                    .get(f)?
                    .metadata()
                    .ok()
                    .map(|m| m.len())
                    .filter(|n| *n > 0)
            })
            .collect();
        Inspection {
            installed: sizes.len() == self.files.len(),
            bytes: sizes.iter().sum(),
        }
    }

    pub fn download(
        &self,
        root: &Path,
        endpoint: &str,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.validate()?;
        transfer::run(
            cancel,
            Self::download_inner(
                &self.repo,
                Some(&self.files),
                root,
                endpoint,
                progress,
                cancel,
            ),
        )
    }

    async fn download_inner(
        repo_id: &str,
        files: Option<&[String]>,
        root: &Path,
        endpoint: &str,
        mut progress: impl FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let client = transfer::client(endpoint)?;
        let endpoint = endpoint.trim_end_matches('/');
        let endpoint_url = Url::parse(endpoint).map_err(|e| e.to_string())?;
        let token = can_send_hf_token(&endpoint_url)
            .then(|| {
                std::env::var("HF_TOKEN")
                    .ok()
                    .filter(|t| !t.is_empty())
                    .or_else(|| {
                        if files.is_none() {
                            std::env::var_os("HF_TOKEN_PATH")
                                .and_then(|path| std::fs::read_to_string(path).ok())
                                .map(|token| token.trim().to_owned())
                                .filter(|t| !t.is_empty())
                                .or_else(|| hf_hub::Cache::from_env().token())
                        } else {
                            hf_hub::Cache::new(root.into()).token()
                        }
                    })
            })
            .flatten();
        let request = |url| {
            let request = client.get(url);
            if let Some(token) = &token {
                request.bearer_auth(token)
            } else {
                request
            }
        };
        let inspect_error = |message: String| {
            if files.is_none() {
                format!("Could not inspect model files: {message}")
            } else {
                message
            }
        };
        let metadata_url = if files.is_some() {
            format!("{endpoint}/api/models/{repo_id}/revision/main?blobs=true")
        } else {
            let url = format!("{endpoint}/api/models/{repo_id}?blobs=true");
            if hf_offline_mode() {
                return Err(inspect_error(format!(
                    "Cannot reach {url}: offline mode is enabled. To disable it, please unset the `HF_HUB_OFFLINE` environment variable."
                )));
            }
            url
        };
        let metadata: Metadata = checked_response(request(metadata_url), files.is_none())
            .await
            .map_err(inspect_error)?
            .json()
            .await
            .map_err(|e| inspect_error(transfer::error(&e)))?;
        if files.is_none() && !metadata.siblings.iter().any(|file| file.size > 0) {
            return Err("The model repository has no downloadable files".into());
        }
        if !hex(&metadata.sha, 40) {
            return Err("Invalid HF commit hash.".into());
        }
        let entries = if let Some(files) = files {
            files
                .iter()
                .map(|name| {
                    metadata
                        .siblings
                        .iter()
                        .find(|file| &file.rfilename == name)
                        .ok_or_else(|| format!("Missing model artifact: {name}"))
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            metadata.siblings.iter().collect()
        };
        let mut artifacts = Vec::new();
        for entry in entries {
            let name = &entry.rfilename;
            let oid = entry.oid();
            if !valid_artifact_path(name)
                || (files.is_some() && entry.size == 0)
                || !crate::downloads::is_oid(oid)
            {
                return Err(format!("Invalid model metadata: {name}"));
            }
            artifacts.push((name, entry, oid));
        }
        let total = artifacts
            .iter()
            .try_fold(0_u64, |sum, (_, file, _)| sum.checked_add(file.size))
            .ok_or("Model size overflow.")?;
        let repo = root.join(model_storage::repo_folder_name(repo_id));
        let blobs = repo.join("blobs");
        let snapshot = repo.join("snapshots").join(&metadata.sha);
        let locks = root
            .join(".locks")
            .join(model_storage::repo_folder_name(repo_id));
        for directory in [&blobs, &snapshot, &locks] {
            std::fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        }
        let mut done = 0_u64;
        let mut reported = std::time::Instant::now();
        progress(0, total);
        for (name, entry, oid) in artifacts {
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(locks.join(format!("{oid}.lock")))
                .map_err(|e| e.to_string())?;
            loop {
                match lock.try_lock_exclusive() {
                    Ok(()) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        transfer::check_cancel(cancel)?;
                        tokio_sleep().await;
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
            let blob = blobs.join(oid);
            let size_known = entry.size > 0 || files.is_some();
            if !std::fs::metadata(&blob)
                .is_ok_and(|m| m.is_file() && (!size_known || m.len() == entry.size))
            {
                let mut temporary =
                    tempfile::NamedTempFile::new_in(&blobs).map_err(|e| e.to_string())?;
                let mut url = Url::parse(&format!("{endpoint}/{repo_id}/resolve/{}", metadata.sha))
                    .map_err(|e| e.to_string())?;
                url.path_segments_mut()
                    .map_err(|_| "Invalid HF endpoint.")?
                    .extend(name.split('/'));
                let mut response = checked_response(request(url.into()), files.is_none())
                    .await
                    .map_err(|message| {
                        if files.is_none() {
                            format!("Could not download {name}: {message}")
                        } else {
                            message
                        }
                    })?;
                let mut count = 0_u64;
                let mut digest = Sha256::new();
                while let Some(chunk) = response.chunk().await.map_err(|e| transfer::error(&e))? {
                    transfer::check_cancel(cancel)?;
                    count = count
                        .checked_add(chunk.len() as u64)
                        .ok_or("Download size overflow.")?;
                    if size_known && count > entry.size {
                        return Err(format!("Invalid size for {name}"));
                    }
                    temporary.write_all(&chunk).map_err(|e| e.to_string())?;
                    digest.update(&chunk);
                    if reported.elapsed() >= std::time::Duration::from_millis(100)
                        || count == entry.size
                    {
                        progress(done.saturating_add(count).min(total), total);
                        reported = std::time::Instant::now();
                    }
                }
                if (size_known && count != entry.size)
                    || (entry.lfs.is_some() && format!("{:x}", digest.finalize()) != oid)
                {
                    return Err(format!("Model integrity check failed: {name}"));
                }
                transfer::check_cancel(cancel)?;
                temporary.as_file().sync_all().map_err(|e| e.to_string())?;
                if files.is_none() {
                    // Let a signal that arrived during fsync interrupt before
                    // the blob is published (dropping `temporary` removes it).
                    transfer::checkpoint().await;
                    transfer::check_cancel(cancel)?;
                }
                temporary.persist(&blob).map_err(|e| e.to_string())?;
            }
            let destination = snapshot.join(name);
            let blob_size = std::fs::metadata(&blob).map_err(|e| e.to_string())?.len();
            if std::fs::metadata(&destination).map(|m| m.len()).ok() != Some(blob_size) {
                std::fs::create_dir_all(destination.parent().unwrap())
                    .map_err(|e| e.to_string())?;
                if destination.symlink_metadata().is_ok() {
                    std::fs::remove_file(&destination).map_err(|e| e.to_string())?;
                }
                #[cfg(unix)]
                {
                    let mut relative = std::path::PathBuf::new();
                    for _ in 0..=name.split('/').count() {
                        relative.push("..");
                    }
                    std::os::unix::fs::symlink(relative.join("blobs").join(oid), &destination)
                        .map_err(|e| e.to_string())?;
                }
                #[cfg(not(unix))]
                std::fs::hard_link(&blob, &destination)
                    .or_else(|_| std::fs::copy(&blob, &destination).map(|_| ()))
                    .map_err(|e| e.to_string())?;
            }
            done = done
                .saturating_add(if size_known { entry.size } else { blob_size })
                .min(total);
            progress(done, total);
        }
        if files.is_some() {
            // Files installed at the revision `refs/main` still names (another
            // whisper.cpp size, say) stay resolvable once it moves here if this
            // listing shows them unchanged; no other request is made for that.
            carry_forward_previous_snapshot(&repo, &metadata)?;
        }
        if files.is_none() {
            transfer::checkpoint().await;
        }
        transfer::check_cancel(cancel)?;
        hf_hub::Cache::new(root.into())
            .model(repo_id.into())
            .create_ref(&metadata.sha)
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Before `refs/main` moves to `target.sha`, link the files of the snapshot it
/// names that the listing `target` shows unchanged into the new snapshot (see
/// `downloads::carry_forward_snapshot`). A missing or malformed ref is a
/// no-op; a link that cannot be created fails the download before the ref
/// moves.
fn carry_forward_previous_snapshot(repo: &Path, target: &Metadata) -> Result<(), String> {
    match crate::downloads::main_commit(repo).map_err(|e| e.to_string())? {
        Some(previous) => crate::downloads::carry_forward_snapshot(repo, &previous, target)
            .map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

/// Error returned by [`download_snapshot`] when its `interrupt` resolved.
pub const INTERRUPTED: &str = "Download interrupted.";

/// Exact pinned Hugging Face file verified by byte size and lowercase SHA-256.
#[derive(Clone, Copy, Debug)]
pub struct PinnedBlob<'a> {
    pub repo: &'a str,
    pub revision: &'a str,
    pub filename: &'a str,
    pub size_bytes: u64,
    pub sha256: &'a str,
}

fn is_lock_contended(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::WouldBlock
        || (err.raw_os_error().is_some()
            && err.raw_os_error() == fs2::lock_contended_error().raw_os_error())
}

fn can_send_hf_token(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("huggingface.co"))
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && !hf_env_flag("HF_HUB_DISABLE_IMPLICIT_TOKEN")
}

fn redacted_url(url: &Url) -> String {
    let mut clean = url.clone();
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.to_string()
}

fn ensure_plain_dir_chain(root: &Path, segments: &[&str]) -> Result<PathBuf, String> {
    let mut current = root.to_path_buf();
    std::fs::create_dir_all(&current)
        .map_err(|e| format!("could not create {}: {e}", current.display()))?;
    for segment in segments {
        current.push(segment);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "The model cache folder isn't a plain folder: {}",
                    current.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                        match std::fs::symlink_metadata(&current) {
                            Ok(meta) if meta.file_type().is_dir() => {}
                            Ok(_) => {
                                return Err(format!(
                                    "The model cache folder isn't a plain folder: {}",
                                    current.display()
                                ));
                            }
                            Err(inspect_err) => {
                                return Err(format!(
                                    "could not inspect {}: {inspect_err}",
                                    current.display()
                                ));
                            }
                        }
                    }
                    Err(create_err) => {
                        return Err(format!(
                            "could not create {}: {create_err}",
                            current.display()
                        ));
                    }
                }
            }
            Err(err) => return Err(format!("could not inspect {}: {err}", current.display())),
        }
    }
    Ok(current)
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_if_file(path: &Path) -> Result<(), String> {
    // Windows only: clears FILE_ATTRIBUTE_READONLY so atomic replace/remove works;
    // does not widen POSIX permissions.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_file() && meta.permissions().readonly() {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            std::fs::set_permissions(path, perms).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn clear_readonly_if_file(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn file_sha256_matches(path: &Path, expected_hex: &str) -> Result<bool, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(format!("{:x}", digest.finalize()) == expected_hex)
}

/// Download a single pinned public blob into the standard HF hub cache layout.
///
/// Validates all path segments and the HTTP(S) `endpoint` before touching disk,
/// refuses symlinked cache subdirectories or targets, serializes concurrent
/// downloads via `.locks/<repo>/<sha256>.lock`, enforces exact `size_bytes` and
/// lowercase SHA-256 before persisting, and sends `HF_TOKEN` only to
/// `https://huggingface.co` when `HF_HUB_DISABLE_IMPLICIT_TOKEN` is unset.
pub fn download_pinned_blob(
    blob: &PinnedBlob<'_>,
    root: &Path,
    endpoint: &str,
) -> Result<PathBuf, String> {
    if !valid_repo_id(blob.repo) {
        return Err("Invalid HF model repository ID.".into());
    }
    if !hex(blob.revision, 40) {
        return Err("Invalid HF commit hash.".into());
    }
    if blob.filename.is_empty() || !valid_artifact_path(blob.filename) {
        return Err(format!("Invalid model artifact path: {}", blob.filename));
    }
    if !hex(blob.sha256, 64) || blob.sha256.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(format!("Invalid SHA-256 digest for {}", blob.filename));
    }
    let client = transfer::client(endpoint)?;
    let mut url = Url::parse(endpoint).map_err(|e| e.to_string())?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "Invalid HF endpoint.")?;
        segments.pop_if_empty();
        segments.extend(blob.repo.split('/'));
        segments.push("resolve");
        segments.push(blob.revision);
        segments.extend(blob.filename.split('/'));
    }
    if hf_offline_mode() {
        return Err(format!(
            "cannot download {}: HF_HUB_OFFLINE is enabled",
            blob.filename
        ));
    }

    let folder_name = model_storage::repo_folder_name(blob.repo);
    let blobs_dir = ensure_plain_dir_chain(root, &[&folder_name, "blobs"])?;
    let mut snapshot_segments: Vec<&str> = vec![&folder_name, "snapshots", blob.revision];
    let file_parts: Vec<&str> = blob.filename.split('/').collect();
    if file_parts.len() > 1 {
        snapshot_segments.extend_from_slice(&file_parts[..file_parts.len() - 1]);
    }
    let snapshot_parent = ensure_plain_dir_chain(root, &snapshot_segments)?;
    let locks_dir = ensure_plain_dir_chain(root, &[".locks", &folder_name])?;

    let lock_path = locks_dir.join(format!("{}.lock", blob.sha256));
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        if !meta.file_type().is_file() {
            return Err(format!(
                "The model cache lock isn't a plain file: {}",
                lock_path.display()
            ));
        }
    }
    let cancel = AtomicBool::new(false);
    let blob_path = blobs_dir.join(blob.sha256);
    let destination = snapshot_parent.join(file_parts[file_parts.len() - 1]);
    let token = can_send_hf_token(&url)
        .then(|| std::env::var("HF_TOKEN").ok().filter(|t| !t.is_empty()))
        .flatten();

    transfer::run(&cancel, async {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("could not open {}: {e}", lock_path.display()))?;
        loop {
            match lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(e) if is_lock_contended(&e) => {
                    tokio_sleep().await;
                }
                Err(e) => return Err(format!("could not lock {}: {e}", lock_path.display())),
            }
        }

        let already_valid = match std::fs::symlink_metadata(&blob_path) {
            Ok(meta) if meta.file_type().is_file() => {
                meta.len() == blob.size_bytes && file_sha256_matches(&blob_path, blob.sha256)?
            }
            Ok(_) => {
                return Err(format!(
                    "The model cache blob isn't a plain file: {}",
                    blob_path.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(format!("could not inspect {}: {err}", blob_path.display()));
            }
        };

        if !already_valid {
            let mut request = client.get(url.clone());
            if let Some(token) = &token {
                request = request.bearer_auth(token);
            }
            let mut response = request.send().await.map_err(|e| transfer::error(&e))?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!(
                    "HTTP {} for {}",
                    status.as_u16(),
                    redacted_url(&url)
                ));
            }
            let mut temporary = tempfile::NamedTempFile::new_in(&blobs_dir)
                .map_err(|e| format!("could not create temp file: {e}"))?;
            let mut digest = Sha256::new();
            let mut written = 0u64;
            while let Some(chunk) = response.chunk().await.map_err(|e| transfer::error(&e))? {
                written = written
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| "Download size overflow.".to_string())?;
                if written > blob.size_bytes {
                    return Err(format!(
                        "{} size mismatch: expected {} bytes, received more than {} bytes",
                        blob.filename, blob.size_bytes, blob.size_bytes
                    ));
                }
                temporary
                    .write_all(&chunk)
                    .map_err(|e| format!("could not write {}: {e}", blob.filename))?;
                digest.update(&chunk);
            }
            if written != blob.size_bytes {
                return Err(format!(
                    "{} size mismatch: expected {} bytes, got {written} bytes",
                    blob.filename, blob.size_bytes
                ));
            }
            let actual = format!("{:x}", digest.finalize());
            if actual != blob.sha256 {
                return Err(format!(
                    "{} SHA-256 mismatch: expected {}, got {actual}",
                    blob.filename, blob.sha256
                ));
            }
            temporary
                .as_file()
                .sync_all()
                .map_err(|e| format!("could not sync {}: {e}", blob.filename))?;
            clear_readonly_if_file(&blob_path)?;
            temporary
                .persist(&blob_path)
                .map_err(|e| format!("could not save {}: {}", blob_path.display(), e.error))?;
        }

        if let Ok(meta) = std::fs::symlink_metadata(&destination) {
            if meta.file_type().is_dir() {
                return Err(format!(
                    "The model cache pointer isn't a file: {}",
                    destination.display()
                ));
            }
            clear_readonly_if_file(&destination)?;
            std::fs::remove_file(&destination)
                .map_err(|e| format!("could not remove {}: {e}", destination.display()))?;
        }
        let mut relative = PathBuf::new();
        for _ in 0..=file_parts.len() {
            relative.push("..");
        }
        relative.push("blobs");
        relative.push(blob.sha256);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&relative, &destination)
            .map_err(|e| format!("could not link {}: {e}", destination.display()))?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&relative, &destination)
            .or_else(|_| std::fs::hard_link(&blob_path, &destination))
            .or_else(|_| std::fs::copy(&blob_path, &destination).map(|_| ()))
            .map_err(|e| format!("could not link {}: {e}", destination.display()))?;
        #[cfg(not(any(unix, windows)))]
        {
            let _ = relative;
            std::fs::hard_link(&blob_path, &destination)
                .or_else(|_| std::fs::copy(&blob_path, &destination).map(|_| ()))
                .map_err(|e| format!("could not link {}: {e}", destination.display()))?;
        }
        Ok(destination)
    })
}

fn run_with_interrupt(
    repo: &str,
    files: Option<&[String]>,
    root: &Path,
    endpoint: &str,
    progress: impl FnMut(u64, u64),
    interrupt: impl Future<Output = ()>,
) -> Result<(), String> {
    let cancel = AtomicBool::new(false);
    transfer::run(&cancel, async {
        let mut interrupt = std::pin::pin!(interrupt);
        let mut operation = std::pin::pin!(async {
            let result =
                NativeModel::download_inner(repo, files, root, endpoint, progress, &cancel).await;
            // A signal during the final ref write still aborts (the completed cache entry is kept).
            transfer::checkpoint().await;
            result
        });
        std::future::poll_fn(|cx| {
            if interrupt.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(Err(INTERRUPTED.to_owned()));
            }
            operation.as_mut().poll(cx)
        })
        .await
    })
}

/// Download a resolved [`NativeModel`]'s GGML/ONNX files into the shared HF cache
/// with offline-mode checking and Ctrl+C interruption support.
pub fn download_native_model(
    model: &NativeModel,
    root: &Path,
    endpoint: &str,
    progress: impl FnMut(u64, u64),
    interrupt: impl Future<Output = ()>,
) -> Result<(), String> {
    model.validate()?;
    if hf_offline_mode() {
        return Err(format!(
            "Cannot download {}: offline mode is enabled. To disable it, please unset the `HF_HUB_OFFLINE` environment variable.",
            model.repo
        ));
    }
    run_with_interrupt(
        &model.repo,
        Some(&model.files),
        root,
        endpoint,
        progress,
        interrupt,
    )
}

/// Download an entire Python STT catalog repository into the shared HF cache.
///
/// `interrupt` is polled first and before every step of the transfer, so a
/// signal listener registers before any temporary file exists. Once it
/// resolves, the in-flight transfer future is dropped (its `NamedTempFile`
/// is removed and no blob, snapshot link or ref is written for it) and
/// [`INTERRUPTED`] is returned. The transfer yields to the runtime after each
/// blocking fsync and before and after the ref write, so a signal delivered
/// during that synchronous commit work is still observed; blobs already
/// published stay in the cache.
pub fn download_snapshot(
    repo: &str,
    root: &Path,
    endpoint: &str,
    progress: impl FnMut(u64, u64),
    interrupt: impl Future<Output = ()>,
) -> Result<(), String> {
    if !valid_repo_id(repo) {
        return Err("Invalid HF model repository ID.".into());
    }
    run_with_interrupt(repo, None, root, endpoint, progress, interrupt)
}

fn valid_artifact_path(name: &str) -> bool {
    name.split('/').all(|part| {
        !part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains(['\\', ':', '\0'])
    })
}

fn valid_repo_id(repo: &str) -> bool {
    repo.split('/').count() == 2
        && repo.split('/').all(|part| {
            !part.is_empty()
                && !part.ends_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
}

async fn checked_response(req: RequestBuilder, python_errors: bool) -> Result<Response, String> {
    let response = req.send().await.map_err(|e| transfer::error(&e))?;
    if python_errors && (response.status().is_client_error() || response.status().is_server_error())
    {
        let status = response.status();
        let kind = if status.is_client_error() {
            "Client"
        } else {
            "Server"
        };
        let reason = status.canonical_reason().unwrap_or_default();
        return Err(format!(
            "{} {kind} Error: {reason} for url: {}",
            status.as_u16(),
            response.url()
        ));
    }
    response.error_for_status().map_err(|e| transfer::error(&e))
}

fn hf_env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.to_ascii_uppercase().as_str(),
            "1" | "ON" | "YES" | "TRUE"
        )
    })
}

/// Mirrors huggingface_hub `_is_true(HF_HUB_OFFLINE or TRANSFORMERS_OFFLINE)`:
/// a nonempty primary value wins (even if false), an unset or empty one falls
/// back to the legacy name, and the match uses Python's Unicode `str.upper()`.
fn hf_offline_mode() -> bool {
    let value = std::env::var_os("HF_HUB_OFFLINE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("TRANSFORMERS_OFFLINE"));
    value.is_some_and(|value| {
        matches!(
            value.to_string_lossy().to_uppercase().as_str(),
            "1" | "ON" | "YES" | "TRUE"
        )
    })
}

async fn tokio_sleep() {
    lf_providers::transfer::pause().await;
}
fn hex(s: &str, length: usize) -> bool {
    s.len() == length && s.bytes().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
#[path = "setup_downloads_tests.rs"]
mod tests;
