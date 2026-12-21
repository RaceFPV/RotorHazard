//! Embedded Python runtime: CPython plus the bridge's Python dependencies,
//! carried inside release binaries so plugins run on a machine with no Python
//! installed at all.
//!
//! `build.rs` embeds `rust/server/runtime/<target>.tar.gz` when it exists (a
//! release build puts it there with `rust/tools/build-runtime-bundle.sh`; a dev
//! build has none and this module is inert). `materialise()` unpacks it once
//! into `<data_dir>/plugin-runtime/` — rewritten only when the embedded revision
//! differs, the same rule the bridge follows — and the interpreter inside it
//! becomes the first `find_python()` candidate.

use std::fs;
use std::path::{Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/runtime_assets.rs"));

/// Where the unpacked runtime lives inside the data directory.
///
/// Distinct from `plugin-bridge/` so the two never clobber each other: the
/// bridge is ten small files, the runtime is a few thousand.
pub fn runtime_dir(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join("plugin-runtime")
}

/// Whether this binary carries a Python runtime payload.
pub fn embedded() -> bool {
    RUNTIME_EMBEDDED
}

/// The interpreter's path inside the runtime, relative to its root.
fn interpreter_rel() -> &'static str {
    if cfg!(windows) {
        "python/python.exe"
    } else {
        "python/bin/python3"
    }
}

/// The runtime's interpreter, if the runtime has been unpacked.
pub fn python_path(data_dir: &str) -> Option<PathBuf> {
    let path = runtime_dir(data_dir).join(interpreter_rel());
    path.is_file().then_some(path)
}

/// Unpack the embedded runtime into `<data_dir>/plugin-runtime/`.
///
/// Returns the interpreter path, or `None` when this binary carries no runtime.
/// A matching `.revision` marker plus a present interpreter is a no-op, so an
/// unchanged binary never disturbs a bridge that is already running.
pub fn materialise(data_dir: &str) -> Result<Option<PathBuf>, String> {
    if !RUNTIME_EMBEDDED {
        return Ok(None);
    }
    ensure(data_dir, RUNTIME_BYTES, RUNTIME_REVISION).map(Some)
}

/// Unpack `bytes` unless `revision` is already in place; returns the interpreter.
fn ensure(data_dir: &str, bytes: &[u8], revision: &str) -> Result<PathBuf, String> {
    let dir = runtime_dir(data_dir);
    let marker_ok = fs::read_to_string(dir.join(".revision"))
        .map(|stamp| stamp.trim() == revision)
        .unwrap_or(false);
    if marker_ok {
        if let Some(python) = python_path(data_dir) {
            return Ok(python);
        }
    }

    // Unpack next to the destination and swap: an interrupted extraction must
    // never leave a half-written interpreter where the next start would trust it.
    let tmp = Path::new(data_dir).join("plugin-runtime.tmp");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|err| format!("cannot create {}: {}", tmp.display(), err))?;
    if let Err(err) = extract(bytes, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err);
    }
    if fs::write(tmp.join(".revision"), revision).is_err() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("cannot write the revision marker in {}", tmp.display()));
    }
    if dir.exists() {
        // Windows refuses this while a python.exe from the old tree is running;
        // the error is surfaced rather than half-swapping the two trees.
        fs::remove_dir_all(&dir).map_err(|err| {
            let _ = fs::remove_dir_all(&tmp);
            format!("cannot replace {}: {}", dir.display(), err)
        })?;
    }
    fs::rename(&tmp, &dir).map_err(|err| {
        let _ = fs::remove_dir_all(&tmp);
        format!("cannot move the runtime to {}: {}", dir.display(), err)
    })?;
    tracing::info!(
        "plugin runtime: unpacked the bundled Python into {} (revision {})",
        dir.display(),
        revision
    );
    python_path(data_dir).ok_or_else(|| {
        format!(
            "runtime archive contains no {} (revision {})",
            interpreter_rel(),
            revision
        )
    })
}

/// Unpack the gzip-compressed tar (rooted at `python/`) into `dest`.
fn extract(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    archive.set_overwrite(true);
    archive.set_preserve_permissions(true);
    archive
        .unpack(dest)
        .map_err(|err| format!("cannot unpack the Python runtime: {}", err))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rh-runtime-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A miniature payload with the real layout: `python/<interpreter>` and a
    /// stdlib file, gzipped like the archive the release workflow builds.
    fn sample_archive() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        {
            let mut add = |path: &str, mode: u32, data: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(mode);
                header.set_cksum();
                builder.append_data(&mut header, path, data).unwrap();
            };
            add(interpreter_rel(), 0o755, b"#!/bin/sh\necho 3.12.16\n");
            add("python/lib/site.py", 0o644, b"# stdlib\n");
        }
        let tar_bytes = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn an_archive_is_unpacked_and_the_revision_stamped() {
        let dir = temp_dir("unpack");
        let root = dir.to_str().unwrap();
        let python = ensure(root, &sample_archive(), "rev-1").unwrap();
        assert!(python.ends_with(interpreter_rel()));
        assert_eq!(
            fs::read_to_string(runtime_dir(root).join(".revision")).unwrap(),
            "rev-1"
        );
        assert_eq!(
            fs::read_to_string(runtime_dir(root).join("python/lib/site.py")).unwrap(),
            "# stdlib\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&python).unwrap().permissions().mode();
            assert!(mode & 0o111 != 0, "interpreter is not executable: {:o}", mode);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_matching_revision_is_not_rewritten_and_a_new_one_replaces_the_tree() {
        let dir = temp_dir("revision");
        let root = dir.to_str().unwrap();
        ensure(root, &sample_archive(), "rev-1").unwrap();
        let stale = runtime_dir(root).join("python/lib/stale.py");
        fs::write(&stale, "old").unwrap();
        // Same revision: no rewrite, so a file the tree carries is left alone.
        ensure(root, &sample_archive(), "rev-1").unwrap();
        assert!(stale.exists(), "a matching revision rewrote the tree");
        // New revision: replaced wholesale.
        ensure(root, &sample_archive(), "rev-2").unwrap();
        assert!(!stale.exists(), "a new revision kept the old tree");
        assert_eq!(
            fs::read_to_string(runtime_dir(root).join(".revision")).unwrap(),
            "rev-2"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_archive_leaves_no_tree_behind() {
        let dir = temp_dir("corrupt");
        let root = dir.to_str().unwrap();
        let err = ensure(root, b"this is not a gzip stream", "rev-1").unwrap_err();
        assert!(
            err.contains("Python runtime"),
            "unexpected error: {}",
            err
        );
        assert!(
            !runtime_dir(root).exists(),
            "a broken archive left a runtime tree"
        );
        assert!(
            !Path::new(root).join("plugin-runtime.tmp").exists(),
            "a broken archive left its temp tree behind"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_build_without_a_payload_is_inert() {
        if RUNTIME_EMBEDDED {
            return; // this build carries the runtime; nothing to assert here
        }
        let dir = temp_dir("inert");
        let root = dir.to_str().unwrap();
        assert_eq!(materialise(root).unwrap(), None);
        assert!(!runtime_dir(root).exists(), "materialise created a runtime dir");
        let _ = fs::remove_dir_all(&dir);
    }
}
