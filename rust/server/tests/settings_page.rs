//! Settings-page handlers: backup and download must actually do something.
//!
//! The Backup Settings button had no handler at all, so clicking it did
//! nothing while Download and Load worked.

mod common;

use common::*;
use serde_json::json;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[test]
fn backup_settings_writes_a_file_and_pushes_the_list() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("backup_settings", &json!(null));
    let payload = client.wait_for("upd_cfg_files_list", T);

    let files = payload["cfg_files"]
        .as_array()
        .expect("cfg_files list after a backup");
    assert_eq!(files.len(), 1, "one backup file expected: {}", payload);
    let name = files[0].as_str().unwrap_or_default();
    assert!(
        name.starts_with("config_bkp_") && name.ends_with(".json"),
        "unexpected backup name: {}",
        name
    );
    assert_eq!(
        payload["select_file"].as_str(),
        Some(name),
        "the new backup should be selected: {}",
        payload
    );

    // and it is a real copy of config.json
    let path = server.data_dir.join("cfg_bkp").join(name);
    let copied = std::fs::read_to_string(&path).expect("backup file on disk");
    let original =
        std::fs::read_to_string(server.data_dir.join("config.json")).expect("config.json");
    assert_eq!(copied, original, "the backup must be the current config");

    client.disconnect();
    server.stop();
}

#[test]
fn download_settings_returns_the_config_file() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("download_settings", &json!(null));
    let payload = client.wait_for("send_config_file", T);
    let name = payload["file_name"].as_str().unwrap_or("");
    assert!(name.starts_with("rh_config_") && name.ends_with(".json"), "{}", name);

    use base64::Engine as _;
    let data = payload["file_data"].as_str().unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .expect("file_data is base64");
    let text = String::from_utf8(bytes).expect("config is utf-8");
    assert!(text.contains("\"SECRETS\""), "not a config file: {}", &text[..80.min(text.len())]);

    client.disconnect();
    server.stop();
}
