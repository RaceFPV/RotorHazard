//! Event actions: the settings page's Event Actions panel is only usable when
//! action_setup reports registered effects and event_actions carries the list
//! as a JSON string (the page does JSON.parse on it).

mod common;

use common::*;
use serde_json::json;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[test]
fn action_setup_reports_the_builtin_effects() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("load_data", &json!({"load_types": ["action_setup"]}));
    let setup = client.wait_for("action_setup", T);

    assert_eq!(setup["enabled"], true, "actions must be offered");
    let events = setup["events"].as_object().expect("events map");
    assert!(
        events.len() >= 16,
        "expected the full event list, got {}",
        events.len()
    );
    for key in ["raceStart", "raceFinish", "raceStop", "lapsSave", "raceSchedule"] {
        assert!(events.contains_key(key), "missing event {}", key);
    }
    let effects = setup["effects"].as_object().expect("effects map");
    for key in ["speak", "message", "alert", "clearMessages", "schedule"] {
        assert!(effects.contains_key(key), "missing effect {}", key);
    }
    assert_eq!(effects["speak"]["name"], "Speak");
    let fields = effects["speak"]["fields"].as_array().expect("speak fields");
    assert_eq!(fields[0]["name"], "text");
    assert_eq!(fields[0]["field_type"], "text");

    client.disconnect();
    server.stop();
}

#[test]
fn event_actions_is_json_text() {
    // The page calls JSON.parse(msg.actions); an object breaks it and the
    // Add Action button never enables.
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("load_data", &json!({"load_types": ["event_actions"]}));
    let payload = client.wait_for("event_actions", T);
    let text = payload["actions"].as_str().expect("actions must be a JSON string");
    let parsed: serde_json::Value = serde_json::from_str(text).expect("valid JSON");
    assert!(parsed.is_array(), "the list must parse to an array");

    client.disconnect();
    server.stop();
}

#[test]
fn a_configured_action_runs_on_race_start() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // same shape the settings page saves
    client.emit(
        "set_config",
        &json!({
            "section": "USER",
            "key": "actions",
            "value": "[{\"event\":\"raceStart\",\"effect\":\"speak\",\"text\":\"go go go\"}]"
        }),
    );
    std::thread::sleep(Duration::from_millis(600));

    // the list is now reported back
    client.emit("load_data", &json!({"load_types": ["event_actions"]}));
    let listed = client.wait_for("event_actions", T);
    assert!(
        listed["actions"].as_str().unwrap_or("").contains("go go go"),
        "the saved action must come back: {}",
        listed["actions"]
    );

    client.emit("stage_race", &json!(null));
    let mut heard = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    while std::time::Instant::now() < deadline {
        let ev = client.wait_for("phonetic_text", deadline.saturating_duration_since(std::time::Instant::now()));
        if ev["text"].as_str() == Some("go go go") {
            heard = true;
            break;
        }
    }
    assert!(heard, "the raceStart action never spoke");

    client.emit("stop_race", &json!(null));
    std::thread::sleep(Duration::from_millis(600));
    client.emit("discard_laps", &json!(null));
    client.disconnect();
    server.stop();
}
