//! Heartbeat and mock-node coverage.
//!
//! The frequency-test scanner (src/server/static/scanner.js) draws its graph
//! from the `heartbeat` broadcast: one point per node from `current_rssi[i]`
//! at `frequency[i]`. A missing key, a short array or a value that never
//! changes shows up on that page as a broken or flat trace, which is exactly
//! the flakiness reported around mock nodes and the graphing.
//!
//! The Python suite has narrower versions of some of these
//! (test_protocol_phase3.py::test_signal_none_freezes_rssi and
//! test_mock_rssi_varies_and_laps_register); these pin the wire contract.

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::Duration;

const T: Duration = Duration::from_secs(10);

/// Same config shape the Python harness uses to exercise simulated mocks.
fn spawn_simulated_server() -> ServerHandle {
    common::spawn_server_with_config(&json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {"DEBUG": false, "MOCK_NODE_SIGNAL": "2"},
    }))
}

fn heartbeat(client: &SocketClient) -> Value {
    client.wait_for("heartbeat", T)
}

/// The scanner reads exactly these four arrays, index-matched to the seats.
#[test]
fn test_heartbeat_payload_shape_matches_scanner() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    let hb = heartbeat(&client);
    for key in ["current_rssi", "frequency", "loop_time", "crossing_flag"] {
        let arr = hb
            .get(key)
            .and_then(|v| v.as_array())
            .unwrap_or_else(|| panic!("heartbeat missing array \"{}\": {}", key, hb));
        assert!(
            arr.len() >= 8,
            "heartbeat.{} has {} entries, expected one per seat: {}",
            key,
            arr.len(),
            hb
        );
    }

    let rssi = hb["current_rssi"].as_array().unwrap();
    let freq = hb["frequency"].as_array().unwrap();
    let loop_time = hb["loop_time"].as_array().unwrap();
    let crossing = hb["crossing_flag"].as_array().unwrap();
    assert_eq!(rssi.len(), freq.len(), "rssi/frequency arity differ");
    assert_eq!(rssi.len(), loop_time.len(), "rssi/loop_time arity differ");
    assert_eq!(rssi.len(), crossing.len(), "rssi/crossing arity differ");

    for v in rssi {
        assert!(v.is_i64() || v.is_u64(), "current_rssi must be numeric: {}", v);
    }
    for v in freq {
        assert!(v.is_i64() || v.is_u64(), "frequency must be numeric: {}", v);
    }
    for v in crossing {
        assert!(v.is_boolean(), "crossing_flag must be boolean: {}", v);
    }

    client.disconnect();
    server.stop();
}

/// Without a signal provider every seat reports 0: the graph should be flat,
/// not garbage. Pins the MOCK_NODE_SIGNAL=0 default.
#[test]
fn test_heartbeat_rssi_frozen_without_signal_provider() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    for _ in 0..3 {
        let hb = heartbeat(&client);
        for (i, v) in hb["current_rssi"].as_array().unwrap().iter().enumerate() {
            assert_eq!(
                v.as_i64().unwrap_or(-1),
                0,
                "seat {} reported RSSI {} with no signal provider: {}",
                i,
                v,
                hb
            );
        }
    }

    client.disconnect();
    server.stop();
}

/// The simulated provider must actually vary, otherwise the scanner draws a
/// single flat line and the page looks broken.
#[test]
fn test_heartbeat_rssi_varies_with_simulated_provider() {
    let mut server = spawn_simulated_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    let mut samples: Vec<Vec<i64>> = Vec::new();
    for _ in 0..8 {
        let hb = heartbeat(&client);
        samples.push(
            hb["current_rssi"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap_or(0))
                .collect(),
        );
    }

    let seats = samples[0].len();
    let mut moved = 0;
    let mut seen_nonzero = false;
    for seat in 0..seats {
        let values: Vec<i64> = samples.iter().map(|s| s[seat]).collect();
        if values.iter().any(|&v| v != 0) {
            seen_nonzero = true;
        }
        if values.windows(2).any(|w| w[0] != w[1]) {
            moved += 1;
        }
    }

    assert!(
        seen_nonzero,
        "simulated provider produced only zeros across {} heartbeats: {:?}",
        samples.len(),
        samples
    );
    assert!(
        moved > 0,
        "simulated provider produced a static trace on every seat ({:?}); \
         the scanner graph would be a flat line",
        samples
    );

    client.disconnect();
    server.stop();
}

/// Setting a seat's frequency must reach the scanner's `frequency[i]` within a
/// heartbeat, or the plot keeps drawing at the old channel regardless of what
/// the UI shows.
#[test]
fn test_heartbeat_frequency_follows_seat_frequency() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    // Pick a seat the profile actually populates, then retune it.
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["frequency_data"]}),
        "frequency_data",
        T,
    );
    let fdata = resp["fdata"].as_array().unwrap();
    let seat = fdata
        .iter()
        .position(|n| n["f"].as_i64().unwrap_or(0) != 0)
        .unwrap_or(0);

    client.emit_and_wait(
        "set_frequency",
        &json!({"node": seat, "band": "F", "channel": 4, "frequency": 5800}),
        "frequency_data",
        T,
    );

    // Frequency changes are applied asynchronously to the node; give the
    // heartbeat loop a couple of ticks before demanding it.
    let deadline = std::time::Instant::now() + T;
    loop {
        let hb = heartbeat(&client);
        let freq = hb["frequency"][seat].as_i64().unwrap_or(-1);
        if freq == 5800 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "heartbeat never reported 5800 on seat {} (last {}): {}",
            seat,
            freq,
            hb
        );
    }

    client.disconnect();
    server.stop();
}

/// The frequency-test page sweeps by enabling a scan on the seat: the server
/// advances that node's frequency itself on each heartbeat, wrapping inside the
/// band and narrowing the step by the zoom factor. Without this the page shows
/// a single column instead of a spectrum.
#[test]
fn test_heartbeat_sweeps_frequency_when_scan_enabled() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    client.emit(
        "set_scan",
        &json!({
            "node": 0,
            "min_scan_frequency": 5645,
            "max_scan_frequency": 5945,
            "max_scan_interval": 80,
            "min_scan_interval": 5,
            "scan_zoom": 2,
        }),
    );

    let first = heartbeat(&client);
    let start = first["frequency"][0].as_i64().unwrap_or(-1);

    let mut advanced = false;
    for _ in 0..10 {
        let hb = heartbeat(&client);
        let freq = hb["frequency"][0].as_i64().unwrap_or(-1);
        assert!(
            (5645..=5945).contains(&freq),
            "scan left the requested band: {} not in 5645..=5945 ({})",
            freq,
            hb
        );
        if freq != start {
            advanced = true;
            break;
        }
    }
    assert!(
        advanced,
        "frequency never advanced after set_scan (stuck at {}); the frequency \
         sweep the scanner page depends on is not working",
        start
    );

    client.disconnect();
    server.stop();
}

/// Python's set_scan_interval() refuses out-of-range parameters and clears the
/// scan, which restores the seat's profile frequency. Accepting them instead
/// would leave a node stuck sweeping a nonsense band.
#[test]
fn test_set_scan_invalid_parameters_leaves_frequency_alone() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    let before = heartbeat(&client)["frequency"][0].as_i64().unwrap_or(-1);

    // min > max is invalid
    client.emit(
        "set_scan",
        &json!({
            "node": 0,
            "min_scan_frequency": 5945,
            "max_scan_frequency": 5645,
            "max_scan_interval": 80,
            "min_scan_interval": 5,
            "scan_zoom": 2,
        }),
    );

    for _ in 0..4 {
        let hb = heartbeat(&client);
        assert_eq!(
            hb["frequency"][0].as_i64().unwrap_or(-1),
            before,
            "an invalid scan must not move the seat frequency: {}",
            hb
        );
    }

    client.disconnect();
    server.stop();
}

/// When a sweep wraps past the top of the band it resets to the minimum and
/// narrows its step by the zoom factor. Upstream divides that step with floor
/// division (`scan_interval //= scan_zoom`) and truncates the frequency it
/// applies (`int(new_freq)`), so the step lands on whole Hz. A float division
/// would keep a fractional step and the following frequency would round up a
/// whole Hz, so a 300 Hz interval with zoom 7 must continue at min + 42
/// (5687), not a rounded 5688.
#[test]
fn test_scan_step_floor_divides_on_wrap() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    // node 0 starts on its profile frequency; a 300 Hz interval overruns the
    // band on the first step, wraps, and then continues in floored steps.
    client.emit(
        "set_scan",
        &json!({
            "node": 0,
            "min_scan_frequency": 5645,
            "max_scan_frequency": 5945,
            "max_scan_interval": 300,
            "min_scan_interval": 5,
            "scan_zoom": 7,
        }),
    );

    let mut seq: Vec<i64> = Vec::new();
    let mut post_wrap: Option<i64> = None;
    for _ in 0..20 {
        let hb = heartbeat(&client);
        let f = hb["frequency"][0].as_i64().unwrap_or(-1);
        if seq.last() == Some(&5645) {
            post_wrap = Some(f);
            seq.push(f);
            break;
        }
        seq.push(f);
    }

    // floor(300/7) == 42, so after wrapping back to 5645 the next step is
    // 5645 + 42 = 5687. A float step (300/7 = 42.85...) rounded up would have
    // produced 5688.
    assert_eq!(
        post_wrap,
        Some(5687),
        "post-wrap scan step must floor(300/7)=42 (5645->5687): {:?}",
        seq
    );
    assert!(
        !seq.contains(&5688),
        "a fractional (non-floored) scan step leaked into the sweep: {:?}",
        seq
    );

    client.disconnect();
    server.stop();
}

/// Switching MOCK_NODE_SIGNAL must clear each seat's RSSI and end any crossing
/// (MockInterface.clear_node_outputs / Evt signal-provider switch). Without
/// the clear the last simulated reading stays frozen in the heartbeat forever,
/// because the NoSignal provider never touches the mock state on read.
#[test]
fn test_mock_signal_change_clears_outputs() {
    let mut server = spawn_simulated_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // Wait for the simulated provider to drive any seat above zero.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut saw_nonzero = false;
    while std::time::Instant::now() < deadline {
        let hb = client.wait_for("heartbeat", Duration::from_secs(5));
        let rssi = hb["current_rssi"].as_array().cloned().unwrap_or_default();
        if rssi.iter().any(|v| v.as_i64().unwrap_or(0) != 0) {
            saw_nonzero = true;
            break;
        }
    }
    assert!(saw_nonzero, "simulated provider never produced nonzero RSSI");

    client.emit(
        "set_config",
        &json!({"section": "GENERAL", "key": "MOCK_NODE_SIGNAL", "value": "0"}),
    );

    // after switching to none every current_rssi is 0 and no crossing flag set
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let hb = client.wait_for("heartbeat", Duration::from_secs(5));
        let rssi_ok = hb["current_rssi"]
            .as_array()
            .map(|arr| arr.iter().all(|v| v.as_i64().unwrap_or(-1) == 0))
            .unwrap_or(false);
        let cross_ok = hb["crossing_flag"]
            .as_array()
            .map(|arr| arr.iter().all(|v| !v.as_bool().unwrap_or(true)))
            .unwrap_or(false);
        if rssi_ok && cross_ok {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "outputs not cleared after switching to none: rssi={:?} cross={:?}",
            hb["current_rssi"],
            hb["crossing_flag"]
        );
    }

    client.disconnect();
    server.stop();
}
