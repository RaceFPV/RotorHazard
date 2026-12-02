//! Server Log page (Python: `src/server/log.py`).
//!
//! The page sits at "Loading..." forever unless the server answers
//! `set_log_level` with `hardware_log_init` and `log_level_sel_init`, tails new
//! lines as `hardware_log`, and serves `download_logs` as a base64 zip. Before
//! this was implemented the route existed but nothing replied, which is exactly
//! what a user sees as a hung page.

mod common;

use base64::Engine as _;
use common::*;
use serde_json::json;
use std::time::Duration;

fn log_file_text(data_dir: &std::path::Path) -> String {
    let logs_dir = data_dir.join("logs");
    let entry = std::fs::read_dir(&logs_dir)
        .unwrap_or_else(|e| panic!("no logs dir at {:?}: {}", logs_dir, e))
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("rh_") && n.ends_with(".log"))
                .unwrap_or(false)
        })
        .expect("a rh_<stamp>.log file");
    std::fs::read_to_string(entry).expect("log file readable")
}

#[test]
fn log_file_uses_the_reference_line_format() {
    let mut server = spawn_server();
    std::thread::sleep(Duration::from_millis(500));
    let text = log_file_text(&server.data_dir);
    let first = text.lines().next().unwrap_or_default();

    // "2026-12-02 04:10:11.123: [INFO] rh_server ..." -- the page finds the
    // level marker after the timestamp, so both parts are load-bearing.
    assert!(first.len() > 30, "line too short: {:?}", first);
    let (stamp, rest) = first.split_at(23);
    let stamp_ok = stamp.as_bytes()[4] == b'-'
        && stamp.as_bytes()[7] == b'-'
        && stamp.as_bytes()[10] == b' '
        && stamp.as_bytes()[13] == b':'
        && stamp.as_bytes()[16] == b':'
        && stamp.as_bytes()[19] == b'.'
        && stamp.chars().filter(|c| c.is_ascii_digit()).count() == 17;
    assert!(stamp_ok, "timestamp is not %Y-%m-%d %H:%M:%S.mmm: {:?}", stamp);
    assert!(
        rest.starts_with(": [") && rest.contains(']'),
        "no [LEVEL] marker after the timestamp: {:?}",
        rest
    );

    // FILELOG_LEVEL defaults to INFO: DEBUG (the VRx notice fires at startup)
    // must not be in the file, or the page is unreadable.
    assert!(
        !text.contains("[DEBUG]"),
        "DEBUG lines leaked into a FILELOG_LEVEL=INFO file"
    );

    server.stop();
}

#[test]
fn set_log_level_replays_the_file_and_the_selected_level() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(500));
    client.drain();

    client.emit("set_log_level", &json!({"log_level_str": "INFO"}));
    let text = client.wait_for("hardware_log_init", Duration::from_secs(10));
    let text = text.as_str().expect("hardware_log_init carries text");
    assert!(!text.is_empty(), "the replay must not be empty");
    assert!(
        text.contains("[INFO]"),
        "replay should hold INFO lines: {:?}",
        &text[..text.len().min(300)]
    );
    assert!(
        text.contains("RotorHazard starting") || text.contains("log file:"),
        "replay should hold the server's own startup lines"
    );

    let level = client.wait_for("log_level_sel_init", Duration::from_secs(10));
    assert_eq!(level.as_str(), Some("INFO"));

    client.disconnect();
    server.stop();
}

#[test]
fn level_selection_filters_the_replay() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(500));
    client.drain();

    // Nothing the server logs at startup is above CRITICAL, so the replay is
    // empty rather than merely short -- the filter has to actually run.
    client.emit("set_log_level", &json!({"log_level_str": "CRITICAL"}));
    let text = client.wait_for("hardware_log_init", Duration::from_secs(10));
    let text = text.as_str().unwrap_or_default();
    assert!(
        !text.contains("[INFO]"),
        "INFO lines must be filtered out at CRITICAL: {:?}",
        &text[..text.len().min(300)]
    );

    client.disconnect();
    server.stop();
}

#[test]
fn new_lines_are_tailed_as_hardware_log() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(500));
    client.emit("set_log_level", &json!({"log_level_str": "NOTSET"}));
    let _ = client.wait_for("hardware_log_init", Duration::from_secs(10));
    client.drain();

    // Any load_data request logs at INFO; the tail must forward that line.
    client.emit("load_data", &json!({"load_types": []}));
    let line = client.wait_for("hardware_log", Duration::from_secs(10));
    let line = line.as_str().unwrap_or_default();
    assert!(
        line.contains("load_data handler invoked"),
        "unexpected tailed line: {:?}",
        line
    );
    assert!(line.contains("[INFO]"), "tail line keeps its level: {:?}", line);

    client.disconnect();
    server.stop();
}

#[test]
fn download_logs_returns_a_base64_zip() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(500));
    client.drain();

    client.emit(
        "download_logs",
        &json!({"emit_fn_name": "logpg_save_logs", "audioSettingsData": "x", "audioSettingsFName": "rhAudioSettings.cfg"}),
    );
    let payload = client.wait_for("logpg_save_logs", Duration::from_secs(20));
    let name = payload.get("file_name").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        name.starts_with("rh_logs_") && name.ends_with(".zip"),
        "unexpected zip name: {:?}",
        name
    );
    let data = payload.get("file_data").and_then(|v| v.as_str()).unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .expect("file_data is base64");
    assert!(bytes.starts_with(b"PK"), "not a zip: {:?}", &bytes[..4.min(bytes.len())]);

    // The archive must actually carry the log file, not just exist.
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).expect("zip readable");
    let names: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .collect();
    assert!(
        names.iter().any(|n| n.starts_with("rh_") && n.ends_with(".log")),
        "no log file inside the zip: {:?}",
        names
    );
    assert!(
        names.iter().any(|n| n == "config.json"),
        "config.json missing from the zip: {:?}",
        names
    );
    assert!(
        names.iter().any(|n| n == "rhAudioSettings.cfg"),
        "audio settings missing from the zip: {:?}",
        names
    );

    client.disconnect();
    server.stop();
}

#[test]
fn download_logs_redacts_secrets() {
    // Python redacts SECRET_KEY / PASSWORD values before zipping the config
    // (log.add_redacted_config_to_zip); a log bundle is meant to be shareable.
    let mut server = spawn_server_with_config(&json!({
        "SECRETS": {
            "ADMIN_USERNAME": "testadmin",
            "ADMIN_PASSWORD": "hunter2-very-secret",
            "SECRET_KEY": "0123456789abcdef0123456789abcdef",
        },
        "GENERAL": {"HTTP_PORT": 0, "DEBUG": false, "MOCK_NODE_SIGNAL": "0"},
    }));
    // download_logs is admin-only (Python: requires_socketio_auth), so the
    // client has to carry the credentials it is testing the redaction of.
    let mut client = SocketClient::connect_with_auth(
        &server.base_url, "testadmin", "hunter2-very-secret");
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("download_logs", &json!({"emit_fn_name": "logpg_save_logs"}));
    let payload = client.wait_for("logpg_save_logs", Duration::from_secs(20));
    let data = payload.get("file_data").and_then(|v| v.as_str()).unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .expect("file_data is base64");

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).expect("zip readable");
    let mut config_text = String::new();
    {
        let mut entry = archive.by_name("config.json").expect("config.json in zip");
        std::io::Read::read_to_string(&mut entry, &mut config_text).expect("config readable");
    }

    assert!(
        !config_text.contains("hunter2-very-secret"),
        "the admin password must not survive into the log zip"
    );
    assert!(
        !config_text.contains("0123456789abcdef0123456789abcdef"),
        "the server secret key must not survive into the log zip"
    );
    assert!(
        config_text.contains("-REDACTED-") && config_text.contains("REDACTED"),
        "secrets should be replaced by the Python redaction markers: {}",
        config_text
    );

    client.disconnect();
    server.stop();
}
