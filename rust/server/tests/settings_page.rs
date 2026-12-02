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

fn read_config(server: &ServerHandle) -> serde_json::Value {
    let text = std::fs::read_to_string(server.data_dir.join("config.json"))
        .expect("config.json readable");
    serde_json::from_str(&text).expect("config.json is JSON")
}

#[test]
fn broadcast_message_raises_a_priority_message() {
    // The run page's "send message" box emits broadcast_message; Python turns
    // it into a priority_message broadcast for every client.
    let mut server = spawn_server();
    let mut sender = SocketClient::connect(&server.base_url);
    let mut observer = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    sender.drain();
    observer.drain();

    sender.emit(
        "broadcast_message",
        &json!({"message": "Track clear please", "interrupt": true}),
    );
    let payload = observer.wait_for("priority_message", T);
    assert_eq!(payload["message"], "Track clear please");
    assert_eq!(payload["interrupt"], true);

    sender.disconnect();
    observer.disconnect();
    server.stop();
}

#[test]
fn empty_message_is_ignored() {
    let mut server = spawn_server();
    let mut sender = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    sender.drain();
    sender.emit("broadcast_message", &json!({"message": "   ", "interrupt": false}));
    std::thread::sleep(Duration::from_millis(600));
    // No assertion on absence (wait_for panics); the point is it must not
    // broadcast a blank banner or crash the handler.
    sender.emit(
        "broadcast_message",
        &json!({"message": "still alive", "interrupt": false}),
    );
    let payload = sender.wait_for("priority_message", T);
    assert_eq!(payload["message"], "still alive");
    sender.disconnect();
    server.stop();
}

#[test]
fn led_brightness_is_applied_and_persisted() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("LED_brightness", &json!({"brightness": 77}));
    std::thread::sleep(Duration::from_millis(500));
    let config = read_config(&server);
    assert_eq!(
        config.pointer("/LED/ledBrightness").and_then(|v| v.as_u64()),
        Some(77),
        "brightness must be persisted: {}",
        config
    );

    client.disconnect();
    server.stop();
}

#[test]
fn set_led_event_effect_persists_the_assignment() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit(
        "set_led_event_effect",
        &json!({"event": "raceStart", "effect": "stripColor2_1"}),
    );
    std::thread::sleep(Duration::from_millis(500));

    let config = read_config(&server);
    let effects = config
        .pointer("/LED/ledEffects")
        .and_then(|v| v.as_str())
        .expect("LED.ledEffects written as JSON text");
    let map: serde_json::Value = serde_json::from_str(effects).expect("effects is JSON");
    assert_eq!(
        map.get("raceStart").and_then(|v| v.as_str()),
        Some("stripColor2_1"),
        "assignment not persisted: {}",
        map
    );

    client.disconnect();
    server.stop();
}

#[test]
fn led_solid_and_use_effect_do_not_disturb_the_session() {
    // With no strip configured the engine no-ops; the handlers must still
    // accept the payloads and leave the connection usable.
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("LED_solid", &json!({"red": 255, "green": 0, "blue": 0}));
    client.emit("use_led_effect", &json!({"effect": "stripColor", "args": {}}));
    client.emit("LED_solid", &json!({"off": true}));

    // the socket still answers after all three
    client.emit("broadcast_message", &json!({"message": "ping", "interrupt": false}));
    let payload = client.wait_for("priority_message", T);
    assert_eq!(payload["message"], "ping");

    client.disconnect();
    server.stop();
}

#[test]
fn run_page_renders_one_panel_per_node() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // Grow the profile past the node count, as a stray seat assignment does.
    client.emit("set_frequency", &json!({"node": 9, "frequency": 5800}));
    std::thread::sleep(Duration::from_millis(600));

    let mut resp = ureq::get(&format!("{}/run", server.base_url))
        .call()
        .expect("GET /run");
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    let panels = body.matches("class=\"node\" id=\"node-").count();
    assert_eq!(
        panels, 8,
        "the page must draw one panel per node, not per profile entry ({} found)",
        panels
    );

    client.disconnect();
    server.stop();
}

#[test]
fn get_pi_time_answers_with_the_server_clock() {
    // The run/current pages sample this to measure offset; without a reply the
    // "Sync / Acquiring" warning never clears.
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("get_pi_time", &json!(null));
    let payload = client.wait_for("pi_time", T);
    let pi_time = payload["pi_time_s"]
        .as_f64()
        .expect("pi_time_s is a number of seconds");
    assert!(pi_time >= 0.0, "pi_time_s: {}", pi_time);
    // monotonic seconds since start, so a small positive number
    assert!(
        pi_time < 1_000_000.0,
        "pi_time_s looks like epoch milliseconds: {}",
        pi_time
    );

    client.disconnect();
    server.stop();
}
