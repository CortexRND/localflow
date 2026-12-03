use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hf_hub::api::sync::{Api, ApiBuilder};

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
/// `refs/main` to the revision it fetched, so the files installed at the
/// revision it named before (other sizes of the repo, say) are then linked
/// into that one: they stay installed and open without a request.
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
        carry_forward_snapshot(&folder, &previous, &current)
            .with_context(|| format!("could not keep the installed {repo} files"))?;
    }
    Ok(path)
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

/// Link every file of the snapshot `previous` into the snapshot `new`, which
/// `refs/main` names (or is about to), so files installed at the older
/// revision stay resolvable through the ref.
///
/// - The new revision's own files win and are never replaced.
/// - Only files that resolve to a non-empty regular file are carried, so a
///   deleted or empty blob is not brought back.
/// - On unix a symlink is carried only when it is a relative link into
///   `repo/blobs`, and is re-created as it is (sibling snapshots have the same
///   depth). Other files are hard-linked, or copied.
/// - The same revision, a malformed commit and a missing snapshot are no-ops;
///   a link that cannot be created is an error.
pub(crate) fn carry_forward_snapshot(
    repo: &Path,
    previous: &str,
    new: &str,
) -> std::io::Result<()> {
    if previous == new || !is_commit(previous) || !is_commit(new) {
        return Ok(());
    }
    let snapshots = repo.join("snapshots");
    // Names may contain '/', so walk the old snapshot's directories too.
    let mut pending = vec![(snapshots.join(previous), snapshots.join(new))];
    while let Some((old, new)) = pending.pop() {
        let entries = match std::fs::read_dir(&old) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let (from, to) = (entry.path(), new.join(entry.file_name()));
            let kind = entry.file_type()?;
            if kind.is_dir() {
                // Unless the new revision has a file of that name, which wins.
                if !to.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                    pending.push((from, to));
                }
                continue;
            }
            if to.symlink_metadata().is_ok()
                || !std::fs::metadata(&from).is_ok_and(|m| m.is_file() && m.len() > 0)
            {
                continue;
            }
            #[cfg(unix)]
            if kind.is_symlink() {
                let target = match std::fs::read_link(&from) {
                    Ok(target) if target.is_relative() => target,
                    _ => continue,
                };
                let inside_blobs = std::fs::canonicalize(old.join(&target))
                    .ok()
                    .zip(std::fs::canonicalize(repo.join("blobs")).ok())
                    .is_some_and(|(file, blobs)| file.starts_with(blobs));
                if !inside_blobs {
                    continue;
                }
                std::fs::create_dir_all(&new)?;
                std::os::unix::fs::symlink(&target, &to)?;
                continue;
            }
            std::fs::create_dir_all(&new)?;
            std::fs::hard_link(&from, &to).or_else(|_| std::fs::copy(&from, &to).map(|_| ()))?;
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
