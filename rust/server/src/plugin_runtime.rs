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
    // An archive without the interpreter is not a runtime: check before the
    // swap so a bad payload leaves whatever worked before in place.
    if !tmp.join(interpreter_rel()).is_file() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!(
            "runtime archive contains no {} (revision {})",
            interpreter_rel(),
            revision
        ));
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

    /// One entry of a synthetic payload.
    enum Item<'a> {
        File(&'a str, u32, &'a [u8]),
        Symlink(&'a str, &'a str),
        /// A regular file whose header name is written verbatim — the only way
        /// to build an archive with a `..` path, since `append_data` refuses to
        /// write one.
        Raw(&'a str, u32, &'a [u8]),
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, data).unwrap();
        gz.finish().unwrap()
    }

    /// Build a .tar.gz from `items`, the way the release payload is laid out.
    fn archive_with(items: &[Item]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for item in items {
            match item {
                Item::File(path, mode, data) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(data.len() as u64);
                    header.set_mode(*mode);
                    header.set_cksum();
                    builder.append_data(&mut header, path, *data).unwrap();
                }
                Item::Symlink(path, target) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    header.set_mode(0o777);
                    header.set_cksum();
                    builder.append_link(&mut header, path, target).unwrap();
                }
                Item::Raw(name, mode, data) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(data.len() as u64);
                    header.set_mode(*mode);
                    let bytes = name.as_bytes();
                    let gnu = header.as_gnu_mut().expect("gnu header");
                    gnu.name[..bytes.len()].copy_from_slice(bytes);
                    header.set_cksum();
                    builder.append(&header, *data).unwrap();
                }
            }
        }
        gzip(&builder.into_inner().unwrap())
    }

    /// A miniature payload with the real layout: `python/<interpreter>` and a
    /// stdlib file.
    fn sample_archive() -> Vec<u8> {
        archive_with(&[
            Item::File(interpreter_rel(), 0o755, b"#!/bin/sh\necho 3.12.16\n"),
            Item::File("python/lib/site.py", 0o644, b"# stdlib\n"),
        ])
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
    fn an_archive_without_the_interpreter_is_rejected_and_keeps_a_working_tree() {
        let dir = temp_dir("no-interpreter");
        let root = dir.to_str().unwrap();
        ensure(root, &sample_archive(), "rev-1").unwrap();
        let marker_before = fs::read_to_string(runtime_dir(root).join(".revision")).unwrap();

        // A payload with a stdlib but no interpreter must not replace the good one.
        let bad = archive_with(&[Item::File("python/lib/site.py", 0o644, b"x")]);
        let err = ensure(root, &bad, "rev-2").unwrap_err();
        assert!(err.contains("contains no"), "unexpected error: {}", err);
        assert_eq!(
            fs::read_to_string(runtime_dir(root).join(".revision")).unwrap(),
            marker_before,
            "a bad payload replaced the working tree"
        );
        assert!(python_path(root).is_some(), "the working interpreter is gone");
        assert!(
            !Path::new(root).join("plugin-runtime.tmp").exists(),
            "a rejected payload left its temp tree behind"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_interpreter_is_repaired_under_the_same_revision() {
        let dir = temp_dir("repair");
        let root = dir.to_str().unwrap();
        let python = ensure(root, &sample_archive(), "rev-1").unwrap();
        fs::remove_file(&python).unwrap();
        assert!(python_path(root).is_none());
        // Same revision, interpreter gone: the marker alone must not short-circuit.
        let repaired = ensure(root, &sample_archive(), "rev-1").unwrap();
        assert!(repaired.is_file(), "the interpreter was not restored");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_temp_tree_is_cleared_before_unpacking() {
        let dir = temp_dir("stale-tmp");
        let root = dir.to_str().unwrap();
        let tmp = dir.join("plugin-runtime.tmp");
        fs::create_dir_all(tmp.join("python/bin")).unwrap();
        fs::write(tmp.join("python/bin/leftover"), "junk").unwrap();
        ensure(root, &sample_archive(), "rev-1").unwrap();
        assert!(
            !tmp.exists(),
            "the stale temp tree survived the unpack"
        );
        assert!(
            !runtime_dir(root).join("python/bin/leftover").exists(),
            "a file from the stale temp tree leaked into the runtime"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn python_path_is_none_until_the_runtime_is_unpacked() {
        let dir = temp_dir("none");
        let root = dir.to_str().unwrap();
        assert!(python_path(root).is_none());
        ensure(root, &sample_archive(), "rev-1").unwrap();
        assert!(python_path(root).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_the_archive_are_kept_as_symlinks() {
        let dir = temp_dir("symlink");
        let root = dir.to_str().unwrap();
        let archive = archive_with(&[
            Item::File("python/bin/python3.12", 0o755, b"#!/bin/sh\necho 3.12.16\n"),
            Item::Symlink("python/bin/python3", "python3.12"),
        ]);
        let python = ensure(root, &archive, "rev-1").unwrap();
        let meta = fs::symlink_metadata(&python).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "the interpreter symlink was flattened to a file"
        );
        assert_eq!(
            fs::read_link(&python).unwrap(),
            PathBuf::from("python3.12")
        );
        // and the interpreter is still usable through the link
        let status = std::process::Command::new(&python)
            .arg("--version")
            .output()
            .unwrap();
        assert!(status.status.success());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_escaping_the_destination_is_not_unpacked() {
        let dir = temp_dir("traversal");
        let root = dir.to_str().unwrap();
        let archive = archive_with(&[
            Item::File(interpreter_rel(), 0o755, b"#!/bin/sh\necho 3.12.16\n"),
            Item::Raw("../../escape.txt", 0o644, b"escaped"),
        ]);
        // tar-rs either skips the escaping entry or refuses the archive; what
        // must never happen is a file written outside the runtime directory.
        let _ = ensure(root, &archive, "rev-1");
        assert!(
            !dir.join("escape.txt").exists() && !dir.parent().unwrap().join("escape.txt").exists(),
            "an archive entry was written outside the runtime directory"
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

    #[test]
    fn the_embedded_payload_is_a_gzip_archive_with_a_revision() {
        if !RUNTIME_EMBEDDED {
            return;
        }
        assert_eq!(&RUNTIME_BYTES[..2], &[0x1f, 0x8b], "payload is not gzip");
        assert!(
            RUNTIME_BYTES.len() > 1_000_000,
            "payload is implausibly small: {} bytes",
            RUNTIME_BYTES.len()
        );
        assert_eq!(RUNTIME_REVISION.len(), 16, "revision is not a 64-bit hash");
        assert!(RUNTIME_REVISION.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// The strongest check there is: unpack the *real* payload this binary
    /// carries and make its interpreter import the bridge's dependency.
    #[test]
    fn the_embedded_payload_unpacks_and_its_python_imports_socketio() {
        if !RUNTIME_EMBEDDED {
            return;
        }
        let dir = temp_dir("embedded");
        let root = dir.to_str().unwrap();
        let python = materialise(root)
            .expect("materialise the embedded runtime")
            .expect("this build carries a runtime");
        let out = std::process::Command::new(&python)
            .args(["-c", "import socketio, engineio, requests, websocket; print('ok')"])
            .output()
            .expect("run the bundled interpreter");
        assert!(
            out.status.success(),
            "bundled python cannot import the bridge deps: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
        let _ = fs::remove_dir_all(&dir);
    }
}
