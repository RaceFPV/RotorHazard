//! Plugin support: materialise the embedded Python bridge and keep it running.
//!
//! RotorHazard plugins are Python. The server is Rust and cannot import them, so
//! plugins run in a child process (`rhapi_bridge.py`) whose bytes are embedded in
//! this binary (see build.rs). On start-up we:
//!
//! 1. write the bridge into `<data_dir>/bridge/` (rewriting when the embedded
//!    copy differs from what is on disk, so upgrading is still "replace the
//!    binary"),
//! 2. find a Python that can `import socketio`,
//! 3. start the bridge against this server's port and restart it if it dies.
//!
//! Nothing here is required for the server to work: no plugins, no Python or
//! `RH_PLUGIN_BRIDGE=0` simply skips it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

include!(concat!(env!("OUT_DIR"), "/bridge_assets.rs"));

/// Where the bridge lives inside the data directory.
///
/// Deliberately distinctive: the data directory belongs to the user and holds a
/// Python RotorHazard install's config.json, database.db and plugins/ after an
/// upgrade, so this must never collide with a name a user or an older server
/// might already use.
pub fn bridge_dir(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join("plugin-bridge")
}

/// Write the embedded bridge to `<data_dir>/bridge/`, skipping unchanged files.
///
/// Returns the directory. A `.revision` marker means a binary upgrade rewrites
/// the tree exactly once, while an unchanged binary touches nothing (so a bridge
/// that is already running is never disturbed).
pub fn materialise(data_dir: &str) -> std::io::Result<PathBuf> {
    let dir = bridge_dir(data_dir);
    fs::create_dir_all(&dir)?;

    // Compare content, not a marker. The marker alone cannot tell us that a file
    // was edited, truncated by a full disk or replaced by an older binary's
    // leftover, and trusting it would leave a broken bridge in place. Ten small
    // files cost nothing to read.
    let mut updated = 0usize;
    for (rel, contents) in BRIDGE_FILES {
        let path = dir.join(rel);
        let same = fs::read(&path)
            .map(|existing| existing == contents.as_bytes())
            .unwrap_or(false);
        if same {
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Write-then-rename so a half-written module can never be imported, and
        // so a crashed upgrade leaves either the old file or the new one.
        let tmp = path.with_extension("tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
        }
        // Windows refuses a rename over an existing file; a file the interpreter
        // still has mapped is left alone and the error propagates, which skips
        // autostart rather than running a mixed tree.
        let _ = fs::remove_file(&path);
        fs::rename(&tmp, &path)?;
        updated += 1;
    }

    // A module dropped from a newer bridge must not linger: Python would happily
    // import the stale copy and the two versions would disagree. Only ever
    // deletes .py/.pyc inside plugin-bridge/, never anything the user owns.
    let mut removed = 0usize;
    for rel in walk_files(&dir) {
        let shipped = BRIDGE_FILES.iter().any(|(known, _)| *known == rel);
        let stale = rel.ends_with(".py") || rel.ends_with(".pyc");
        if !shipped && stale {
            if fs::remove_file(dir.join(&rel)).is_ok() {
                removed += 1;
            }
        }
    }
    prune_empty_dirs(&dir);

    // Diagnostics only; the content comparison above is what decides.
    let marker = dir.join(".revision");
    if fs::read_to_string(&marker).unwrap_or_default().trim() != BRIDGE_REVISION {
        fs::write(&marker, BRIDGE_REVISION)?;
    }

    if updated > 0 || removed > 0 {
        tracing::info!(
            "plugin bridge: installed {} file(s), removed {} stale file(s) in {} (revision {})",
            updated,
            removed,
            dir.display(),
            BRIDGE_REVISION
        );
    }
    Ok(dir)
}

/// Relative paths of every file under `root`.
fn walk_files(root: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if let Ok(rel) = path.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

/// Remove directories that became empty after pruning, deepest first.
fn prune_empty_dirs(root: &Path) {
    fn walk(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut children = Vec::new();
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                children.push(entry.path());
            }
        }
        for child in children {
            walk(&child);
            let _ = fs::remove_dir(&child); // fails unless empty, which is what we want
        }
    }
    walk(root);
}

/// A Python that can load the bridge's only third-party dependency.
///
/// The bundled runtime (when this binary carries one and it unpacked) is tried
/// first: it is the pinned interpreter with python-socketio already inside, so
/// it must win over whatever `python3` the host happens to have.
fn find_python(data_dir: &str) -> Option<String> {
    let runtime = crate::plugin_runtime::python_path(data_dir)
        .map(|path| path.to_string_lossy().to_string());
    let mut candidates: Vec<String> = Vec::new();
    if let Some(path) = &runtime {
        candidates.push(path.clone());
    }
    if cfg!(windows) {
        candidates.extend(["python", "python3", "py"].iter().map(|s| s.to_string()));
    } else {
        candidates.extend(["python3", "python"].iter().map(|s| s.to_string()));
    }
    let mut found = None;
    let mut without_socketio: Option<(String, String)> = None;
    for candidate in &candidates {
        let Some((version, has_socketio)) = probe_python(candidate) else {
            continue;
        };
        if has_socketio && found.is_none() {
            let from_runtime = runtime.as_deref() == Some(candidate.as_str());
            set_status(|s| {
                s.python = Some(candidate.clone());
                s.python_version = Some(version.clone());
                s.has_socketio = true;
                s.runtime_python = if from_runtime { runtime.clone() } else { None };
            });
            found = Some(candidate.clone());
            break;
        }
        if without_socketio.is_none() {
            without_socketio = Some((candidate.clone(), version));
        }
    }
    if found.is_none() {
        if let Some((name, version)) = without_socketio {
            // Python exists but cannot load the bridge's dependency: report the
            // interpreter, and let autostart name the missing module.
            set_status(|s| {
                s.python = Some(name);
                s.python_version = Some(version);
                s.has_socketio = false;
            });
        }
    }
    found
}

/// Plugin directories that would actually load (a subdirectory with __init__.py).
fn plugin_dirs(plugins_dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(plugins_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("__init__.py").is_file() {
                found.push(path);
            }
        }
    }
    found
}

/// Start the bridge if there is anything for it to load.
pub fn autostart(data_dir: &str, http_port: u16) {
    if std::env::var("RH_PLUGIN_BRIDGE").map(|v| v == "0").unwrap_or(false) {
        tracing::info!("plugin bridge: disabled by RH_PLUGIN_BRIDGE=0");
        return;
    }

    let plugins_dir = Path::new(data_dir).join("plugins");
    let plugins = plugin_dirs(&plugins_dir);
    set_status(|s| {
        s.installed = plugins.len();
        s.plugins_dir = Some(plugins_dir.display().to_string());
    });
    if plugins.is_empty() {
        tracing::info!(
            "plugin bridge: no plugins in {} -- not starting",
            plugins_dir.display()
        );
        return;
    }

    let dir = match materialise(data_dir) {
        Ok(dir) => dir,
        Err(err) => {
            tracing::error!("plugin bridge: cannot write {}: {}", bridge_dir(data_dir).display(), err);
            return;
        }
    };

    // Bundled Python runtime: unpack it once when plugins need it. A failure is
    // not fatal - a system Python can still run the bridge - but it is named in
    // the problem text when nothing else works.
    let mut runtime_problem: Option<String> = None;
    set_status(|s| s.runtime_embedded = crate::plugin_runtime::embedded());
    match crate::plugin_runtime::materialise(data_dir) {
        Ok(Some(python)) => tracing::info!("plugin runtime: bundled Python at {}", python.display()),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!("plugin runtime: {}", err);
            runtime_problem = Some(err);
        }
    }

    let Some(python) = find_python(data_dir) else {
        let problem = match status().python {
            Some(name) => format!(
                "{} plugin(s) installed, but {} cannot import the 'socketio' module. \
                 Install it with: {} -m pip install python-socketio",
                plugins.len(),
                name,
                name
            ),
            None => {
                let base = format!(
                    "{} plugin(s) installed, but no Python 3 interpreter was found. \
                     Install Python 3 and then run: python3 -m pip install python-socketio",
                    plugins.len()
                );
                match runtime_problem {
                    Some(err) => format!("{} (bundled Python runtime: {})", base, err),
                    None => base,
                }
            }
        };
        set_status(|s| s.problem = Some(problem.clone()));
        tracing::warn!("plugin bridge: {}", problem);
        return;
    };

    let script = dir.join("rhapi_bridge.py");
    let url = format!("http://127.0.0.1:{}", http_port);
    let log_path = Path::new(data_dir).join("plugin-bridge.log");

    set_status(|s| {
        s.started = true;
        s.problem = None;
        s.running = false; // set true when the child actually spawns
    });
    tracing::info!(
        "plugin bridge: starting {} plugin(s) with {} ({})",
        plugins.len(),
        python,
        url
    );

    std::thread::spawn(move || {
        // Plugins crash. A crashed bridge must not take the server down, and a
        // silent bridge looks like "plugins stopped working", so restart a few
        // times and then give up loudly.
        for attempt in 1..=5u32 {
            let log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path);
            let mut command = Command::new(&python);
            command
                .arg("-u")   // unbuffered: plugin output must reach plugin-bridge.log live
                // Never write .pyc files into the user's data directory: the
                // import of their plugin would otherwise litter plugins/ with
                // __pycache__ (and fail on a read-only mount).
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .arg(&script)
                .arg("--server")
                .arg(&url)
                .arg("--plugins-dir")
                .arg(&plugins_dir);
            match &log {
                Ok(file) => {
                    command.stdout(Stdio::from(file.try_clone().unwrap()));
                    command.stderr(Stdio::from(file.try_clone().unwrap()));
                }
                Err(_) => {
                    command.stdout(Stdio::null());
                    command.stderr(Stdio::null());
                }
            }
            match command.spawn() {
                Ok(mut child) => {
                    set_status(|s| s.running = true);
                    let outcome = child.wait();
                    set_status(|s| {
                        s.running = false;
                        if let Ok(status) = &outcome {
                            s.problem = Some(format!(
                                "the plugin bridge exited ({}) -- see plugin-bridge.log",
                                status
                            ));
                        }
                    });
                    match outcome {
                    Ok(status) => tracing::warn!(
                        "plugin bridge exited ({}); restart {}/5",
                        status,
                        attempt
                    ),
                    Err(err) => {
                        tracing::warn!("plugin bridge wait failed: {}; restart {}/5", err, attempt)
                    }
                    }
                }
                Err(err) => {
                    tracing::error!(
                        "plugin bridge could not start {}: {}; giving up",
                        script.display(),
                        err
                    );
                    return;
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        tracing::error!("plugin bridge failed 5 times; plugins are offline");
    });
}


/// What the UI needs to explain plugin support to a user.
#[derive(Clone, Debug, Default)]
pub struct BridgeStatus {
    /// The interpreter that will run the bridge, if one was found.
    pub python: Option<String>,
    /// Its version string, e.g. "3.12.3".
    pub python_version: Option<String>,
    /// Whether that interpreter can `import socketio`.
    pub has_socketio: bool,
    /// Whether this binary carries an embedded Python runtime.
    pub runtime_embedded: bool,
    /// The bundled runtime's interpreter, when it is the one being used.
    pub runtime_python: Option<String>,
    /// Whether this run started the bridge.
    pub started: bool,
    /// Whether the bridge child process is alive right now.
    pub running: bool,
    /// The folder plugins are loaded from, so the UI can show where they live.
    pub plugins_dir: Option<String>,
    /// How many plugin directories are installed.
    pub installed: usize,
    /// Free-form explanation when plugins are installed but cannot run.
    pub problem: Option<String>,
}

static STATUS: std::sync::OnceLock<std::sync::Mutex<BridgeStatus>> =
    std::sync::OnceLock::new();

fn status_cell() -> &'static std::sync::Mutex<BridgeStatus> {
    STATUS.get_or_init(|| std::sync::Mutex::new(BridgeStatus::default()))
}

pub fn status() -> BridgeStatus {
    status_cell().lock().map(|s| s.clone()).unwrap_or_default()
}

fn set_status(update: impl FnOnce(&mut BridgeStatus)) {
    if let Ok(mut guard) = status_cell().lock() {
        update(&mut guard);
    }
}

/// Ask an interpreter for its version and whether it can import socketio.
fn probe_python(name: &str) -> Option<(String, bool)> {
    let output = Command::new(name)
        .args([
            "-c",
            "import sys\nprint(sys.version.split()[0])\ntry:\n import socketio; print('yes')\nexcept Exception:\n print('no')",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let version = lines.next()?.trim().to_string();
    let has_socketio = lines.next().map(|l| l.trim() == "yes").unwrap_or(false);
    Some((version, has_socketio))
}

/// Installed plugins, read from each manifest.json (the UI shows these).
///
/// Field names follow what the settings page expects: `id` is the directory
/// name (the UI's delete/install handles key off it), plus `loaded`/`load_issue`
/// which are filled in from the bridge's own report.
pub fn installed_plugins(
    data_dir: &str,
    load_status: &std::collections::HashMap<String, Option<String>>,
    bridge_running: bool,
    bridge_problem: Option<&str>,
) -> Vec<serde_json::Value> {
    let dir = Path::new(data_dir).join("plugins");
    let mut out: Vec<serde_json::Value> = Vec::new();
    for path in plugin_dirs(&dir) {
        let domain = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let manifest = fs::read_to_string(path.join("manifest.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let field = |key: &str| manifest.get(key).cloned().unwrap_or(serde_json::Value::Null);

        // The bridge is the only thing that knows whether the import worked.
        let (loaded, load_issue) = match load_status.get(&domain) {
            Some(None) => (true, serde_json::Value::Null),
            Some(Some(err)) => (false, serde_json::Value::String(err.clone())),
            None => (
                false,
                serde_json::Value::String(
                    bridge_problem
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| {
                            if bridge_running {
                                "the plugin bridge has not reported this plugin yet".to_string()
                            } else {
                                "the plugin bridge is not running".to_string()
                            }
                        }),
                ),
            ),
        };

        out.push(serde_json::json!({
            "id": domain,
            "domain": domain,
            "name": field("name"),
            "author": field("author"),
            "author_uri": field("author_uri"),
            "description": field("description"),
            "documentation_uri": field("documentation_uri"),
            "info_uri": field("info_uri"),
            "license": field("license"),
            "license_uri": field("license_uri"),
            "version": field("version"),
            "required_rhapi_version": field("required_rhapi_version"),
            "text_domain": field("text_domain"),
            "update_status": serde_json::Value::Null,
            "is_bundled": false,
            "loaded": loaded,
            "load_issue": load_issue,
        }));
    }
    out.sort_by(|a, b| {
        a["domain"]
            .as_str()
            .unwrap_or("")
            .cmp(b["domain"].as_str().unwrap_or(""))
    });
    out
}

/// Payload for the frontend's `plugin_list` event.
///
/// Additive to the Python shape (`{"plugins": [...]}`): a `bridge` object tells
/// the plugins page why nothing is running when Python is missing, which is the
/// difference between "plugins are broken" and "install Python".
pub fn plugin_list_payload(
    data_dir: &str,
    load_status: &std::collections::HashMap<String, Option<String>>,
) -> serde_json::Value {
    let status = status();
    let plugins = installed_plugins(
        data_dir,
        load_status,
        status.running,
        status.problem.as_deref(),
    );
    serde_json::json!({
        "plugins": plugins,
        "bridge": {
            "python": status.python,
            "python_version": status.python_version,
            "has_socketio": status.has_socketio,
            "runtime_embedded": status.runtime_embedded,
            "runtime_python": status.runtime_python,
            "started": status.started,
            "running": status.running,
            "plugins_dir": status.plugins_dir,
            "installed": plugins.len(),
            "problem": status.problem,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `status()` is process-global (one OnceLock for the whole binary), so the
    /// tests that read or write it take this lock instead of racing each other.
    static STATUS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rh-bridge-{}-{}-{}",
            tag,
            std::process::id(),
            BRIDGE_REVISION
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn embedded_bridge_has_the_entry_point() {
        assert!(BRIDGE_FILES.iter().any(|(rel, _)| *rel == "rhapi_bridge.py"));
        assert!(BRIDGE_FILES
            .iter()
            .any(|(rel, _)| rel.starts_with("rh_compat/")));
    }

    #[test]
    fn materialise_writes_every_file_once() {
        let dir = temp_dir("write");
        let out = materialise(dir.to_str().unwrap()).unwrap();
        for (rel, contents) in BRIDGE_FILES {
            let on_disk = fs::read_to_string(out.join(rel)).unwrap();
            assert_eq!(&on_disk, contents, "{} differs", rel);
        }
        assert_eq!(
            fs::read_to_string(out.join(".revision")).unwrap().trim(),
            BRIDGE_REVISION
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_revision_is_repaired() {
        let dir = temp_dir("repair");
        let out = materialise(dir.to_str().unwrap()).unwrap();
        fs::write(out.join(".revision"), "stale").unwrap();
        fs::write(out.join("rhapi_bridge.py"), "# tampered").unwrap();
        materialise(dir.to_str().unwrap()).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("rhapi_bridge.py")).unwrap(),
            BRIDGE_FILES
                .iter()
                .find(|(rel, _)| *rel == "rhapi_bridge.py")
                .map(|(_, c)| *c)
                .unwrap()
        );
        let _ = fs::remove_dir_all(&dir);
    }



    #[test]
    fn upgrading_replaces_changed_files_and_removes_dropped_ones() {
        let dir = temp_dir("upgrade");
        let out = materialise(dir.to_str().unwrap()).unwrap();

        // What an older binary left behind: an outdated entry point and a module
        // that no longer ships.
        fs::write(out.join("rhapi_bridge.py"), "# version 1\n").unwrap();
        fs::create_dir_all(out.join("rh_compat")).unwrap();
        fs::write(out.join("rh_compat/dropped_module.py"), "# gone in v2\n").unwrap();
        fs::create_dir_all(out.join("rh_compat/__pycache__")).unwrap();
        fs::write(out.join("rh_compat/__pycache__/dropped.cpython-312.pyc"), "x").unwrap();
        // A file we do not ship must survive: it is the user's, not ours.
        fs::write(out.join("notes.txt"), "mine").unwrap();

        materialise(dir.to_str().unwrap()).unwrap();

        assert_eq!(
            fs::read_to_string(out.join("rhapi_bridge.py")).unwrap(),
            BRIDGE_FILES
                .iter()
                .find(|(rel, _)| *rel == "rhapi_bridge.py")
                .map(|(_, c)| *c)
                .unwrap(),
            "the outdated entry point was not replaced"
        );
        assert!(
            !out.join("rh_compat/dropped_module.py").exists(),
            "a module the new bridge no longer ships was left behind"
        );
        assert!(
            !out.join("rh_compat/__pycache__").exists(),
            "an empty __pycache__ directory was left behind"
        );
        assert_eq!(fs::read_to_string(out.join("notes.txt")).unwrap(), "mine");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupted_file_is_repaired_without_an_upgrade() {
        let dir = temp_dir("repair-content");
        let out = materialise(dir.to_str().unwrap()).unwrap();
        // Same revision marker, damaged payload: a marker-only check would skip it.
        fs::write(out.join("rhapi_bridge.py"), "def oops(\n").unwrap();
        materialise(dir.to_str().unwrap()).unwrap();
        let expected = BRIDGE_FILES
            .iter()
            .find(|(rel, _)| *rel == "rhapi_bridge.py")
            .map(|(_, c)| *c)
            .unwrap();
        assert_eq!(
            fs::read_to_string(out.join("rhapi_bridge.py")).unwrap(),
            expected
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unchanged_tree_is_not_rewritten() {
        let dir = temp_dir("idempotent");
        let out = materialise(dir.to_str().unwrap()).unwrap();
        let before = fs::metadata(out.join("rhapi_bridge.py")).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        materialise(dir.to_str().unwrap()).unwrap();
        let after = fs::metadata(out.join("rhapi_bridge.py")).unwrap().modified().unwrap();
        assert_eq!(before, after, "an unchanged bridge was rewritten");
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn installed_plugins_reads_manifests_and_tolerates_junk() {
        let dir = temp_dir("manifests");
        let plugins = dir.join("plugins");

        // A normal plugin.
        fs::create_dir_all(plugins.join("beta_plugin")).unwrap();
        fs::write(
            plugins.join("beta_plugin/__init__.py"),
            "def initialize(rhapi): pass\n",
        )
        .unwrap();
        fs::write(
            plugins.join("beta_plugin/manifest.json"),
            r#"{"domain":"beta_plugin","name":"Beta","author":"Someone","version":"2.1"}"#,
        )
        .unwrap();

        // One with no manifest at all (still installed), one with broken JSON.
        fs::create_dir_all(plugins.join("alpha_plugin")).unwrap();
        fs::write(plugins.join("alpha_plugin/__init__.py"), "").unwrap();
        fs::create_dir_all(plugins.join("gamma_plugin")).unwrap();
        fs::write(plugins.join("gamma_plugin/__init__.py"), "").unwrap();
        fs::write(plugins.join("gamma_plugin/manifest.json"), "{not json").unwrap();

        // A directory without __init__.py is not a plugin.
        fs::create_dir_all(plugins.join("not_a_plugin")).unwrap();

        // Nothing reported by the bridge yet: every plugin should say why.
        let status = std::collections::HashMap::new();
        let listed = installed_plugins(dir.to_str().unwrap(), &status, false, Some("no bridge"));
        let domains: Vec<&str> = listed
            .iter()
            .map(|p| p["domain"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(domains, vec!["alpha_plugin", "beta_plugin", "gamma_plugin"]);
        assert_eq!(listed[1]["name"], "Beta");
        assert_eq!(listed[1]["version"], "2.1");
        assert!(listed[1]["author"].as_str().unwrap() == "Someone");
        // Missing/broken manifests must not invent a plugin name.
        assert!(listed[0]["name"].is_null());
        assert!(listed[2]["name"].is_null());
        // Unreported plugins are not "loaded", and carry a reason the UI shows.
        assert_eq!(listed[0]["loaded"], false);
        assert_eq!(listed[0]["load_issue"], "no bridge");
        assert_eq!(listed[0]["id"], "alpha_plugin");

        // When the bridge reports success the plugin is marked loaded.
        let mut reported = std::collections::HashMap::new();
        reported.insert("beta_plugin".to_string(), None);
        reported.insert("gamma_plugin".to_string(), Some("ImportError: nope".to_string()));
        let listed = installed_plugins(dir.to_str().unwrap(), &reported, true, None);
        assert_eq!(listed[1]["loaded"], true);
        assert!(listed[1]["load_issue"].is_null());
        assert_eq!(listed[2]["loaded"], false);
        assert_eq!(listed[2]["load_issue"], "ImportError: nope");

        let _ = fs::remove_dir_all(&dir);
    }

    /// The data directory may already hold a Python RotorHazard install. Nothing
    /// outside `plugin-bridge/` may be created, changed or removed - not on first
    /// run, not on upgrade, not when the revision marker is stale.
    #[test]
    fn the_rest_of_the_data_dir_is_never_touched() {
        let dir = temp_dir("non-destructive");
        let root = dir.to_str().unwrap().to_string();

        // A realistic pre-upgrade data directory, as the Python server leaves it.
        let sentinels: &[(&str, &str)] = &[
            ("config.json", "{\"GENERAL\":{\"HTTP_PORT\":5000}}"),
            ("database.db", "SQLite format 3\0"),
            ("plugins/rh_connector_trackside/__init__.py", "# user's plugin\n"),
            ("plugins/rh_connector_trackside/manifest.json", "{\"domain\":\"x\"}"),
            ("custom_plugins/legacy.py", "# an older layout\n"),
            ("static/custom.css", "/* user styling */"),
            ("database.db-wal", "wal"),
        ];
        for (rel, contents) in sentinels {
            let path = Path::new(&root).join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
        }
        let before = snapshot(&root);

        // First run, an unchanged re-run, and an upgrade (stale marker).
        materialise(&root).unwrap();
        materialise(&root).unwrap();
        fs::write(bridge_dir(&root).join(".revision"), "stale").unwrap();
        materialise(&root).unwrap();

        for (rel, contents) in sentinels {
            let on_disk = fs::read_to_string(Path::new(&root).join(rel)).unwrap();
            assert_eq!(&on_disk, contents, "{} was modified", rel);
        }

        let after = snapshot(&root);
        for (path, mtime) in &before {
            assert_eq!(
                after.get(path),
                Some(mtime),
                "{} changed or disappeared",
                path
            );
        }
        for path in after.keys() {
            assert!(
                before.contains_key(path) || path.starts_with("plugin-bridge/"),
                "{} was created outside plugin-bridge/",
                path
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Every file under `root`, with the bytes it holds (path -> length + mtime).
    fn snapshot(root: &str) -> std::collections::BTreeMap<String, (u64, std::time::SystemTime)> {
        let mut out = std::collections::BTreeMap::new();
        fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, (u64, std::time::SystemTime)>) {
            let Ok(entries) = fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                    continue;
                }
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let meta = fs::metadata(&path).unwrap();
                out.insert(rel, (meta.len(), meta.modified().unwrap()));
            }
        }
        walk(Path::new(root), Path::new(root), &mut out);
        out
    }


    /// A fresh install must not ship plugins: the binary only ever writes its
    /// own bridge directory.
    #[test]
    fn a_fresh_start_creates_no_plugins() {
        let dir = temp_dir("no-plugins");
        materialise(dir.to_str().unwrap()).unwrap();
        assert!(
            !dir.join("plugins").exists(),
            "materialise created a plugins directory"
        );
        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["plugin-bridge".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugin_dirs_need_an_entry_point() {
        let dir = temp_dir("plugins");
        fs::create_dir_all(dir.join("plugins/real")).unwrap();
        fs::write(dir.join("plugins/real/__init__.py"), "").unwrap();
        fs::create_dir_all(dir.join("plugins/empty")).unwrap();
        let found = plugin_dirs(&dir.join("plugins"));
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("real"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The bundled runtime is pinned and has socketio in it, so it must be the
    /// interpreter chosen even when the host has a python3 of its own.
    #[cfg(unix)]
    #[test]
    fn the_bundled_runtime_wins_over_system_python() {
        let _status_guard = STATUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("runtime-prefers");
        let root = dir.to_str().unwrap();
        let script = dir.join("plugin-runtime/python/bin/python3");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        // probe_python asks for the version, then whether socketio imports.
        fs::write(&script, "#!/bin/sh\nprintf '3.12.16\\nyes\\n'\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let found = find_python(root).expect("the bundled interpreter is found");
        assert_eq!(found, script.to_string_lossy());
        let status = status();
        assert_eq!(status.python_version.as_deref(), Some("3.12.16"));
        assert!(status.has_socketio);
        assert_eq!(status.runtime_python.as_deref(), Some(found.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A runtime interpreter that cannot import socketio must not be chosen:
    /// that is the point of probing rather than trusting a path.
    #[cfg(unix)]
    #[test]
    fn a_runtime_python_without_socketio_is_not_chosen() {
        let _status_guard = STATUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("runtime-no-socketio");
        let root = dir.to_str().unwrap();
        let script = dir.join("plugin-runtime/python/bin/python3");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "#!/bin/sh\nprintf '3.12.16\\nno\\n'\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let found = find_python(root);
        assert_ne!(
            found.as_deref(),
            Some(script.to_string_lossy().as_ref()),
            "a runtime python that cannot import socketio was chosen"
        );
        let status = status();
        assert!(
            status.runtime_python.is_none(),
            "runtime_python must stay unset when the bundled interpreter is unusable"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// plugin_list carries the runtime fields the UI/verification read.
    #[cfg(unix)]
    #[test]
    fn plugin_list_payload_reports_the_runtime() {
        let _status_guard = STATUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("payload-runtime");
        let root = dir.to_str().unwrap();
        let script = dir.join("plugin-runtime/python/bin/python3");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "#!/bin/sh\nprintf '3.12.16\\nyes\\n'\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let found = find_python(root).expect("the bundled interpreter is found");
        set_status(|s| s.runtime_embedded = crate::plugin_runtime::embedded());
        let payload = plugin_list_payload(root, &std::collections::HashMap::new());
        assert_eq!(payload["bridge"]["python"].as_str(), Some(found.as_str()));
        assert_eq!(
            payload["bridge"]["runtime_python"].as_str(),
            Some(found.as_str())
        );
        assert_eq!(
            payload["bridge"]["runtime_embedded"].as_bool(),
            Some(crate::plugin_runtime::embedded())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// No plugins means no bridge and no runtime unpack: the payload is only
    /// spent when something needs it.
    #[test]
    fn autostart_without_plugins_does_not_unpack_a_runtime() {
        let _status_guard = STATUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("autostart-idle");
        let root = dir.to_str().unwrap();
        autostart(root, 1);
        assert!(
            !dir.join("plugin-runtime").exists(),
            "a runtime was unpacked with no plugins installed"
        );
        assert!(
            !dir.join("plugin-bridge").exists(),
            "the bridge was written with no plugins installed"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
