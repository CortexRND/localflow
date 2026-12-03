use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hf_hub::api::sync::{Api, ApiBuilder};
use hf_hub::{Repo, RepoType};
use serde::Deserialize;

use crate::model_storage;

#[cfg(any(feature = "whisper", feature = "parakeet", test))]
pub(crate) fn cached_file_exists(path: &std::path::Path) -> bool {
    path.is_file()
}

/// An already installed model file in the HF cache at `cache_root`, or
/// `None`. Never touches the network: `hf_hub::Cache` only reads the local
/// `refs`/`snapshots` layout. Empty files don't count as installed (the same
/// rule as `setup_downloads::NativeModel::inspect`).
pub fn cached_model_file(
    cache_root: &std::path::Path,
    repo: &str,
    filename: &str,
) -> Option<PathBuf> {
    hf_hub::Cache::new(cache_root.into())
        .model(repo.into())
        .get(filename)
        .filter(|path| std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
}

/// Resolve a model file through the shared standard HF blobs/snapshots cache.
pub fn model_file(repo: &str, filename: &str) -> Result<PathBuf> {
    let cache = model_storage::hf_hub_cache(None);
    let api = ApiBuilder::from_env()
        .with_cache_dir(cache.clone())
        .with_progress(false)
        .build()?;
    model_file_from(&api, &cache, repo, filename)
}

/// [`model_file`] through `api`, whose cache is `cache`. A download moves
/// `refs/main` to the revision it fetched. Only then, and only if the snapshot
/// of the revision the ref named before is still there, is one more request
/// made, for the new revision's file listing, so the files installed at the
/// old one (other sizes of the repo, say) that the listing shows unchanged are
/// linked into it: they stay installed and open without a request. If the
/// listing fails, the download is kept and nothing is carried.
pub(crate) fn model_file_from(
    api: &Api,
    cache: &Path,
    repo: &str,
    filename: &str,
) -> Result<PathBuf> {
    let folder = cache.join(model_storage::repo_folder_name(repo));
    let previous = main_commit(&folder)?;
    let path = api
        .model(repo.into())
        .get(filename)
        .with_context(|| format!("could not download {repo}/{filename}"))?;
    if let (Some(previous), Some(current)) = (previous, main_commit(&folder)?) {
        if previous != current && folder.join("snapshots").join(&previous).is_dir() {
            match revision_metadata(api, repo, &current) {
                Ok(target) => carry_forward_snapshot(&folder, &previous, &target)
                    .with_context(|| format!("could not keep the installed {repo} files"))?,
                Err(error) => log::warn!(
                    "{repo} files installed at revision {previous} are not kept at {current}: {error:#}"
                ),
            }
        }
    }
    Ok(path)
}

/// The files of `repo` at exactly `commit`, with blob ids, through `api`.
fn revision_metadata(api: &Api, repo: &str, commit: &str) -> Result<Metadata> {
    // GET {endpoint}/api/models/{repo}/revision/{commit}?blobs=true. The
    // agent has no read timeout of its own; the body is capped at 10 MB.
    let response = api
        .repo(Repo::with_revision(
            repo.to_owned(),
            RepoType::Model,
            commit.to_owned(),
        ))
        .info_request()
        .query("blobs", "true")
        .timeout(std::time::Duration::from_secs(30))
        .call()?;
    let metadata: Metadata = serde_json::from_str(&response.into_string()?)?;
    anyhow::ensure!(
        metadata.sha == commit,
        "the hub listed revision {} for {commit}",
        metadata.sha
    );
    Ok(metadata)
}

/// The commit `refs/main` names in the HF cache folder `repo`, if it names one.
pub(crate) fn main_commit(repo: &Path) -> std::io::Result<Option<String>> {
    let text = match std::fs::read(repo.join("refs").join("main")) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(is_commit(&text).then_some(text))
}

fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|c| c.is_ascii_hexdigit())
}

/// A revision's file listing: `GET /api/models/<repo>/revision/<rev>?blobs=true`.
#[derive(Deserialize)]
pub(crate) struct Metadata {
    pub(crate) sha: String,
    pub(crate) siblings: Vec<Artifact>,
}

#[derive(Deserialize)]
pub(crate) struct Artifact {
    pub(crate) rfilename: String,
    #[serde(default, deserialize_with = "optional_size")]
    pub(crate) size: u64,
    #[serde(rename = "blobId", default)]
    pub(crate) blob_id: String,
    pub(crate) lfs: Option<Lfs>,
}

#[derive(Deserialize)]
pub(crate) struct Lfs {
    pub(crate) sha256: String,
}

fn optional_size<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or_default())
}

impl Artifact {
    /// The file's cache blob name: the LFS SHA-256, else the git blob id.
    pub(crate) fn oid(&self) -> &str {
        self.lfs.as_ref().map_or(&self.blob_id, |lfs| &lfs.sha256)
    }
}

/// Whether `name` can be a cache blob name: 40 or 64 ASCII hex digits.
pub(crate) fn is_oid(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Link the files of the snapshot `previous` that are unchanged in `target`
/// into the snapshot of `target.sha`, which `refs/main` names (or is about
/// to), so files installed at the older revision stay resolvable through it.
///
/// - A file is carried only if `target` lists its name (the first match) with
///   a valid blob name (`lfs.sha256`, else `blobId`), nothing of that name is
///   in the new snapshot yet (its own files win), and the old entry is a
///   non-empty regular file of the listed size.
/// - The old entry must also be `repo/blobs/<that name>`: a relative symlink
///   resolving to exactly it, or the same file (a hard link). Copies, other
///   files and names that are not UTF-8 are never carried.
/// - On unix a symlink is carried as the standard relative link to that blob
///   (`../../blobs/<name>` for a top-level file), whatever route the old link
///   took to it; anything else is a hard link of the blob, or a copy of it.
/// - The same revision, a malformed commit and a missing snapshot are no-ops;
///   a file that fails a check is skipped; a link that cannot be created is an
///   error. Nothing is deleted or replaced.
pub(crate) fn carry_forward_snapshot(
    repo: &Path,
    previous: &str,
    target: &Metadata,
) -> std::io::Result<()> {
    if previous == target.sha || !is_commit(previous) || !is_commit(&target.sha) {
        return Ok(());
    }
    let snapshots = repo.join("snapshots");
    let blobs = repo.join("blobs");
    // A symlink qualifies only if it resolves to exactly `blobs/<oid>`.
    let real_blobs = std::fs::canonicalize(&blobs).ok();
    // Names may contain '/', so walk the old snapshot's directories too,
    // keeping each entry's name as the listing spells it.
    let mut pending = vec![(
        snapshots.join(previous),
        snapshots.join(&target.sha),
        String::new(),
    )];
    while let Some((old, new, prefix)) = pending.pop() {
        let entries = match std::fs::read_dir(&old) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(file) = file_name.to_str() else {
                continue;
            };
            let name = if prefix.is_empty() {
                file.to_owned()
            } else {
                format!("{prefix}/{file}")
            };
            let (from, to) = (entry.path(), new.join(file));
            let kind = entry.file_type()?;
            if kind.is_dir() {
                // Unless the new revision has a file of that name, which wins.
                if !to.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                    pending.push((from, to, name));
                }
                continue;
            }
            let Some(artifact) = target.siblings.iter().find(|a| a.rfilename == name) else {
                continue;
            };
            // The blob name is checked before it is joined to a path.
            let oid = artifact.oid();
            if !is_oid(oid)
                || to.symlink_metadata().is_ok()
                || !std::fs::metadata(&from)
                    .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() == artifact.size)
            {
                continue;
            }
            let blob = blobs.join(oid);
            if kind.is_symlink() {
                let link = match std::fs::read_link(&from) {
                    Ok(link) if link.is_relative() => link,
                    _ => continue,
                };
                let vouched = real_blobs
                    .as_ref()
                    .zip(std::fs::canonicalize(old.join(&link)).ok())
                    .is_some_and(|(real, file)| file == real.join(oid));
                if !vouched {
                    continue;
                }
                std::fs::create_dir_all(&new)?;
                #[cfg(unix)]
                {
                    // The standard link to the blob, as setup and hf-hub write
                    // it: the old link's own text may reach the blob through
                    // names that mean something else in the new snapshot.
                    let mut standard = PathBuf::new();
                    for _ in 0..=name.split('/').count() {
                        standard.push("..");
                    }
                    std::os::unix::fs::symlink(standard.join("blobs").join(oid), &to)?;
                    continue;
                }
            } else if blob.symlink_metadata().is_ok_and(|m| m.is_file())
                && same_file::is_same_file(&from, &blob).unwrap_or(false)
            {
                std::fs::create_dir_all(&new)?;
            } else {
                continue;
            }
            std::fs::hard_link(&blob, &to).or_else(|_| std::fs::copy(&blob, &to).map(|_| ()))?;
        }
    }
    Ok(())
}

/// Test helper: install `files` for `repo` in the standard HF layout under `root`.
#[cfg(test)]
pub(crate) fn install_for_test(root: &std::path::Path, repo: &str, files: &[(&str, &[u8])]) {
    let folder = root.join(format!("models--{}", repo.replace('/', "--")));
    std::fs::create_dir_all(folder.join("refs")).unwrap();
    std::fs::write(folder.join("refs/main"), "rev1").unwrap();
    let snapshot = folder.join("snapshots/rev1");
    std::fs::create_dir_all(&snapshot).unwrap();
    for (name, bytes) in files {
        std::fs::write(snapshot.join(name), bytes).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_lookup_needs_a_present_non_empty_file_and_reads_only_the_cache() {
        let root = tempfile::tempdir().unwrap();
        assert!(cached_model_file(root.path(), "org/repo", "a.bin").is_none());
        install_for_test(
            root.path(),
            "org/repo",
            &[("a.bin", b"w"), ("empty.bin", b"")],
        );
        let found = cached_model_file(root.path(), "org/repo", "a.bin").unwrap();
        assert!(found.starts_with(root.path()));
        assert!(cached_model_file(root.path(), "org/repo", "empty.bin").is_none());
        assert!(cached_model_file(root.path(), "org/repo", "missing.bin").is_none());
        assert!(cached_model_file(root.path(), "org/other", "a.bin").is_none());
        std::fs::remove_file(&found).unwrap();
        assert!(cached_model_file(root.path(), "org/repo", "a.bin").is_none());
    }

    #[test]
    fn cached_paths_are_rechecked_after_deletion() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("weights.bin");
        assert!(!cached_file_exists(&file));
        assert!(!cached_file_exists(root.path()));
        std::fs::write(&file, b"weights").unwrap();
        assert!(cached_file_exists(&file));
        #[cfg(unix)]
        let link = {
            let link = root.path().join("snapshot.bin");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(cached_file_exists(&link));
            link
        };
        std::fs::remove_file(&file).unwrap();
        assert!(!cached_file_exists(&file));
        #[cfg(unix)]
        assert!(!cached_file_exists(&link));
    }
}
