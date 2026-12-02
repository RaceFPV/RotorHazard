//! Server log file and the Server Log page (Python: `src/server/log.py`).
//!
//! Python writes `logs/rh_<YYYYMMDD_HHMMSS>.log` at `FILELOG_LEVEL`, forwards
//! each new line to clients as `hardware_log`, replays the file on demand as
//! `hardware_log_init` (plus `log_level_sel_init`), and ships a zip of logs,
//! redacted config and the database when a client asks for `download_logs`.
//! This module is the sink, the formatting and the zip; the socket events live
//! in `socket.rs`.
//!
//! The file line format is Python's, because the page parses it: the level
//! marker has to read `[WARNING]`, not `[WARN]`, or the page's level filter
//! silently drops those lines.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Python's `logging` level numbers, so filtering matches line for line.
pub const LEVEL_NOTSET: usize = 0;
pub const LEVEL_DEBUG: usize = 10;
pub const LEVEL_INFO: usize = 20;
pub const LEVEL_WARNING: usize = 30;
pub const LEVEL_ERROR: usize = 40;
pub const LEVEL_CRITICAL: usize = 50;
pub const LEVEL_NONE: usize = 9999;

/// Python's `DEF_FILELOG_NUM_KEEP`.
pub const DEFAULT_FILES_KEEP: usize = 30;

static SINK: OnceLock<LogSink> = OnceLock::new();

struct LogSink {
    path: PathBuf,
    file: Mutex<File>,
    /// Minimum level written to the file (`FILELOG_LEVEL`).
    file_level: usize,
    /// Minimum level forwarded to clients; NOTSET until `set_log_level`.
    min_socket_level: AtomicUsize,
    tx: tokio::sync::broadcast::Sender<String>,
}

/// `logging.getLevelName` in reverse: the names the page's selector offers.
pub fn level_value(name: &str) -> Option<usize> {
    match name.trim().to_ascii_uppercase().as_str() {
        "NOTSET" => Some(LEVEL_NOTSET),
        "DEBUG" => Some(LEVEL_DEBUG),
        "INFO" => Some(LEVEL_INFO),
        "WARN" | "WARNING" => Some(LEVEL_WARNING),
        "ERROR" => Some(LEVEL_ERROR),
        "FATAL" | "CRITICAL" => Some(LEVEL_CRITICAL),
        "NONE" => Some(LEVEL_NONE),
        _ => None,
    }
}

/// `logging.getLevelName` in the direction the page reads it back.
pub fn level_name(value: usize) -> &'static str {
    match value {
        LEVEL_NOTSET => "NOTSET",
        LEVEL_DEBUG => "DEBUG",
        LEVEL_INFO => "INFO",
        LEVEL_WARNING => "WARNING",
        LEVEL_ERROR => "ERROR",
        LEVEL_CRITICAL => "CRITICAL",
        LEVEL_NONE => "NONE",
        _ => "NOTSET",
    }
}

/// A `tracing` level as the matching `logging` level number. `TRACE` has no
/// Python counterpart and is filed under DEBUG so it stays inside the
/// vocabulary the page can filter.
fn python_level(level: &tracing::Level) -> usize {
    match *level {
        tracing::Level::ERROR => LEVEL_ERROR,
        tracing::Level::WARN => LEVEL_WARNING,
        tracing::Level::INFO => LEVEL_INFO,
        tracing::Level::DEBUG | tracing::Level::TRACE => LEVEL_DEBUG,
    }
}

/// Creates the log file for this run and prunes old ones, mirroring
/// `later_stage_setup`: `logs/rh_<stamp>.log`, keeping `keep` files in total.
pub fn init(data_dir: &str, file_level: usize, keep: usize) -> std::io::Result<PathBuf> {
    let logs_dir = Path::new(data_dir).join("logs");
    fs::create_dir_all(&logs_dir)?;
    prune_old_logs(&logs_dir, keep);

    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let path = logs_dir.join(format!("rh_{}.log", stamp));
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    let (tx, _rx) = tokio::sync::broadcast::channel(512);
    let _ = SINK.set(LogSink {
        path: path.clone(),
        file: Mutex::new(file),
        file_level,
        min_socket_level: AtomicUsize::new(LEVEL_NOTSET),
        tx,
    });
    Ok(path)
}

/// Reads the `LOGGING` section the way Python does, tolerating the numeric
/// spelling this tree's default config already ships (`FILE_LOG_LEVEL: 10`).
pub fn init_from_config(
    data_dir: &str,
    config: &serde_json::Value,
) -> std::io::Result<PathBuf> {
    // Python's key is FILELOG_LEVEL (a level NAME); this tree's older default
    // config wrote FILE_LOG_LEVEL: 10, which is not a level Python ever read and
    // would bury the page in dependency DEBUG lines, so it is not honoured.
    let logging = config.get("LOGGING");
    let level = logging
        .and_then(|l| l.get("FILELOG_LEVEL"))
        .and_then(|v| {
            v.as_str()
                .and_then(level_value)
                .or_else(|| v.as_u64().map(|n| n as usize))
        })
        .unwrap_or(LEVEL_INFO);
    let keep = logging
        .and_then(|l| l.get("FILELOG_NUM_KEEP"))
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_FILES_KEEP as u64) as usize;
    init(data_dir, level, keep)
}

fn prune_old_logs(logs_dir: &Path, keep: usize) {
    if keep == 0 {
        return;
    }
    // Python decrements first: the file about to be created is one of the keep.
    let max_existing = keep.saturating_sub(1);
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(logs_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with("rh_") && n.ends_with(".log"))
                            .unwrap_or(false)
                })
                .filter_map(|p| p.metadata().and_then(|m| m.modified()).ok().map(|t| (t, p)))
                .collect()
        })
        .unwrap_or_default();
    files.sort_by_key(|(t, _)| *t);
    while files.len() > max_existing {
        let (_, path) = files.remove(0);
        let _ = fs::remove_file(path);
    }
}

/// The current log file, filtered to `min_socket_level` (Python:
/// `emit_current_log_file_to_socket`). NOTSET means "everything".
pub fn read_filtered() -> String {
    let Some(sink) = SINK.get() else {
        return String::new();
    };
    let text = fs::read_to_string(&sink.path).unwrap_or_default();
    let min = sink.min_socket_level.load(Ordering::Relaxed);
    if min <= LEVEL_NOTSET {
        return text;
    }
    filter_lines(&text, min)
}

/// Python keeps a line when its `[LEVEL]` marker is at or above the minimum,
/// and keeps unmarked lines (stack traces, continuations) only while the
/// previous marked line was kept.
fn filter_lines(text: &str, min: usize) -> String {
    let mut out = String::new();
    let mut keep_following = false;
    for line in text.lines() {
        match parse_level(line) {
            Some(level) => {
                keep_following = level >= min;
                if keep_following {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            None => {
                if keep_following {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn parse_level(line: &str) -> Option<usize> {
    // The timestamp is 23 characters ("2026-12-02 04:10:11.123"); Python looks
    // for the marker after position 24 so a bracketed message body cannot be
    // mistaken for a level.
    let start = line.get(20..)?.find('[')? + 20;
    let end = line.get(start..)?.find(']')? + start;
    level_value(line.get(start + 1..end)?)
}

pub fn set_min_socket_level(level: usize) {
    if let Some(sink) = SINK.get() {
        sink.min_socket_level.store(level, Ordering::Relaxed);
    }
}

pub fn min_socket_level() -> usize {
    SINK.get()
        .map(|s| s.min_socket_level.load(Ordering::Relaxed))
        .unwrap_or(LEVEL_NOTSET)
}

/// Live tail: one formatted line per log event, for `hardware_log`.
pub fn subscribe() -> tokio::sync::broadcast::Receiver<String> {
    match SINK.get() {
        Some(sink) => sink.tx.subscribe(),
        // No sink (log file disabled): a channel that never yields.
        None => tokio::sync::broadcast::channel(1).1,
    }
}

impl LogSink {
    fn write(&self, line: String, level: usize) {
        if let Ok(mut file) = self.file.lock() {
            let _ = writeln!(file, "{}", line);
            let _ = file.flush();
        }
        if level >= self.min_socket_level.load(Ordering::Relaxed) {
            // An error here only means no client is listening.
            let _ = self.tx.send(line);
        }
    }
}

/// The tracing layer that writes the file. Registered at startup; it does
/// nothing until `init` has run, exactly like Python's early/later stages.
pub struct FileLayer;

#[derive(Default)]
struct Fields {
    message: String,
    rest: Vec<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.rest.push(format!("{}={}", field.name(), value));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message.push_str(&format!("{:?}", value));
        } else {
            self.rest.push(format!("{}={:?}", field.name(), value));
        }
    }
}

fn format_line(event: &Event<'_>, level: usize) -> String {
    let now = chrono::Local::now();
    let mut fields = Fields::default();
    event.record(&mut fields);
    let mut line = format!(
        "{}.{:03}: [{}] {}",
        now.format("%Y-%m-%d %H:%M:%S"),
        now.timestamp_subsec_millis(),
        level_name(level),
        event.metadata().target()
    );
    if !fields.message.is_empty() {
        line.push(' ');
        line.push_str(&fields.message);
    }
    for extra in &fields.rest {
        line.push(' ');
        line.push_str(extra);
    }
    line
}

impl<S: Subscriber> Layer<S> for FileLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(sink) = SINK.get() else {
            return;
        };
        let level = python_level(event.metadata().level());
        // Python: record.levelno >= handler.level, i.e. DEBUG(10) is BELOW
        // INFO(20) and is skipped at the default FILELOG_LEVEL.
        if level < sink.file_level {
            return;
        }
        // Python sets its third-party loggers to WARN so the page stays
        // readable; without that, socket/websocket tracing buries every line
        // the server itself wrote.
        if !event.metadata().target().starts_with("rh_server") && level < LEVEL_WARNING {
            return;
        }
        sink.write(format_line(event, level), level);
    }
}

/// `download_logs`: `logs/zip/rh_logs_<stamp>.zip` holding the log files, the
/// config with secrets redacted, the database (WAL checkpointed), the Pi
/// diagnostics Python also collects, and the audio settings the page sends.
/// Returns the file name and its base64 body for the socket event.
pub fn build_zip(
    data_dir: &str,
    request: &serde_json::Value,
) -> std::io::Result<(String, String)> {
    let logs_dir = Path::new(data_dir).join("logs");
    let zip_dir = logs_dir.join("zip");
    fs::create_dir_all(&zip_dir)?;

    let name = format!(
        "rh_logs_{}.zip",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    );
    let path = zip_dir.join(&name);
    let file = File::create(&path)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    // Every log file at the top level; the zip directory itself is skipped.
    if let Ok(entries) = fs::read_dir(&logs_dir) {
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if !entry_path.is_file() {
                continue;
            }
            if let (Some(file_name), Ok(bytes)) = (
                entry_path.file_name().and_then(|n| n.to_str()),
                fs::read(&entry_path),
            ) {
                zip.start_file(file_name, options)?;
                zip.write_all(&bytes)?;
            }
        }
    }

    let config_path = Path::new(data_dir).join("config.json");
    if let Ok(text) = fs::read_to_string(&config_path) {
        if let Ok(mut config) = serde_json::from_str::<serde_json::Value>(&text) {
            redact(&mut config);
            zip.start_file("config.json", options)?;
            zip.write_all(serde_json::to_string_pretty(&config).unwrap_or_default().as_bytes())?;
        }
    }

    let db_path = Path::new(data_dir).join("database.db");
    if db_path.is_file() {
        // Flush the WAL first, or the copy is missing recent laps.
        if let Ok(conn) = rusqlite::Connection::open(&db_path) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        if let Ok(bytes) = fs::read(&db_path) {
            zip.start_file("database.db", options)?;
            zip.write_all(&bytes)?;
        }
    }

    let mut extras: Vec<(String, &str)> = vec![
        ("/boot/firmware/config.txt".to_string(), "boot_firmware_config.txt"),
        ("/boot/config.txt".to_string(), "boot_config.txt"),
        ("/lib/systemd/system/rotorhazard.service".to_string(), "rotorhazard.service.txt"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        extras.push((format!("{}/.bashrc", home), "bashrc.txt"));
    }
    for (source, archive_name) in extras {
        if let Ok(bytes) = fs::read(&source) {
            zip.start_file(archive_name, options)?;
            zip.write_all(&bytes)?;
        }
    }

    if let (Some(contents), Some(file_name)) = (
        request.get("audioSettingsData").and_then(|v| v.as_str()),
        request.get("audioSettingsFName").and_then(|v| v.as_str()),
    ) {
        zip.start_file(file_name, options)?;
        zip.write_all(contents.as_bytes())?;
    }

    zip.finish()?;
    let bytes = fs::read(&path)?;
    Ok((name, base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// `redact_config_values`: any non-empty SECRET_KEY / PASSWORD value.
fn redact(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                if entry.is_string() && !entry.as_str().unwrap_or("").is_empty() {
                    let upper = key.to_ascii_uppercase();
                    if upper.contains("SECRET_KEY") {
                        *entry = serde_json::json!(
                            "xxxxxxxxxxxxxxxxxREDACTEDxxxxxxxxxxxxxxxxxxxxxxxxx"
                        );
                        continue;
                    }
                    if upper.contains("PASSWORD") {
                        *entry = serde_json::json!("-REDACTED-");
                        continue;
                    }
                }
                redact(entry);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                redact(item);
            }
        }
        _ => {}
    }
}
