//! Race scheduling and the stage refusal path.
//!
//! Schedule stored the time and nothing ever fired it, and scheduled_at went
//! out in milliseconds while the run page multiplies it by 1000 (Python sends
//! epoch seconds), so "Schedule Race" looked dead.

mod common;

use common::*;
use serde_json::json;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

fn status_of(client: &SocketClient) -> i64 {
    let payload = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["race_status"]}),
        "race_status",
        T,
    );
    payload["race_status"].as_i64().unwrap_or(-1)
}

#[test]
fn scheduled_race_starts_when_due() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    assert_eq!(status_of(&client), 0, "a fresh server is READY");

    client.emit("schedule_race", &json!({"m": 0, "s": 1}));
    let scheduled = client.wait_for("race_scheduled", T);
    assert_eq!(scheduled["scheduled"], true);
    let at = scheduled["scheduled_at"].as_f64().expect("scheduled_at");
    // epoch seconds, not milliseconds
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!(
        (at - now_s).abs() < 120.0,
        "scheduled_at must be epoch seconds: {} vs now {}",
        at,
        now_s
    );

    // it must actually start: STAGING (2) then RACING (1)
    let mut reached = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if status_of(&client) == 1 {
            reached = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    assert!(reached, "the scheduled race never started");

    client.disconnect();
    server.stop();
}

#[test]
fn cancelled_schedule_does_not_start() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("schedule_race", &json!({"m": 0, "s": 2}));
    let _ = client.wait_for("race_scheduled", T);
    client.emit("cancel_schedule_race", &json!(null));
    let cancelled = client.wait_for("race_scheduled", T);
    assert_eq!(cancelled["scheduled"], false);

    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(
        status_of(&client),
        0,
        "a cancelled schedule must not stage the race"
    );

    client.disconnect();
    server.stop();
}

#[test]
fn refused_stage_reemits_race_status() {
    // After a stop the race is DONE and staging is refused until the operator
    // saves or discards; the page has to hear that, or its start button hangs.
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("stage_race", &json!(null));
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let v = client.wait_for("race_status", deadline.saturating_duration_since(std::time::Instant::now()));
        if v["race_status"].as_i64() == Some(1) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never reached RACING");
    }
    client.emit("stop_race", &json!(null));
    std::thread::sleep(Duration::from_millis(800));
    client.drain();

    client.emit("stage_race", &json!(null));
    let refused = client.wait_for("race_status", T);
    assert_ne!(
        refused["race_status"].as_i64(),
        Some(1),
        "a DONE race must not restart without save/discard"
    );

    client.disconnect();
    server.stop();
}

#[test]
fn race_status_carries_the_timer_anchors() {
    // With pi_starts_at_s at 0 the page ran its clock from monotonic zero and
    // showed an absurd elapsed time (498943:04:19.4).
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("stage_race", &json!(null));
    let staged = client.wait_for("race_status", T);
    let stage_at = staged["pi_staging_at_s"].as_f64().unwrap_or(0.0);
    let start_at = staged["pi_starts_at_s"].as_f64().unwrap_or(0.0);
    assert!(stage_at > 0.0, "pi_staging_at_s: {}", stage_at);
    assert!(
        start_at > stage_at,
        "start must be after staging: {} / {}",
        start_at,
        stage_at
    );
    assert!(
        start_at < 1_000_000.0,
        "pi_starts_at_s must be monotonic seconds, not epoch: {}",
        start_at
    );

    client.disconnect();
    server.stop();
}

#[test]
fn saving_without_a_heat_returns_to_ready_and_restages() {
    // save_laps refused when current_heat was None, leaving the race stuck in
    // DONE: the operator could not stage another race until they discarded.
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("stage_race", &json!(null));
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let v = client.wait_for("race_status", deadline.saturating_duration_since(std::time::Instant::now()));
        if v["race_status"].as_i64() == Some(1) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never reached RACING");
    }
    client.emit("stop_race", &json!(null));
    std::thread::sleep(Duration::from_millis(800));
    client.drain();

    client.emit("save_laps", &json!(null));
    let saved = client.wait_for("race_status", T);
    assert_eq!(
        saved["race_status"].as_i64(),
        Some(0),
        "saving with no heat must clear to READY, got {:?}",
        saved["race_status"]
    );

    client.emit("stage_race", &json!(null));
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let v = client.wait_for("race_status", deadline.saturating_duration_since(std::time::Instant::now()));
        if v["race_status"].as_i64() == Some(1) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the race could not be staged again after saving"
        );
    }

    client.disconnect();
    server.stop();
}
