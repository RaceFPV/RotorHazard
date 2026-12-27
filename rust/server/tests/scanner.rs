//! Band-scanner tests: the page's local scan frequencies and the viewer-driven
//! scan over the socket, on the mock seats (tests/test_scanner.py equivalents).

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(15);

fn open_scanner(client: &SocketClient, data: Value) -> Value {
    let ack = client.emit_ack_payload("band_scan_open", &data, T);
    // socket.io acks carry the handler's return value as the first argument
    ack.as_array().and_then(|a| a.first().cloned()).unwrap_or(ack)
}

fn wait_for_data_where(
    client: &SocketClient,
    mut ok: impl FnMut(&Value) -> bool,
    timeout: Duration,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("no matching band_scan_data before the timeout");
        }
        let data = client.wait_for("band_scan_data", remaining);
        if ok(&data) {
            return data;
        }
    }
}

#[test]
fn scanner_page_carries_the_local_scan_frequencies() {
    with_server(|server, _client, _observer| {
        let mut resp = ureq::get(&format!("{}/scanner", server.base_url))
            .call()
            .expect("GET /scanner");
        assert_eq!(resp.status(), 200);
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        // render_scanner: local_freqs = local_scan_frequencies() - the page's
        // own scanning frequencies; the first node entry is [5362-37,
        // "L1"...].  A missing context value would render the JSON literal null.
        assert!(
            body.contains("[5325,null"),
            "scanner page is missing the node scan frequencies (local_freqs)"
        );
        assert!(
            body.contains("\"esp32\":[["),
            "scanner page is missing the esp32 scan frequencies (local_freqs)"
        );
    });
}

#[test]
fn band_scan_open_scans_the_mock_seats() {
    with_server(|_server, client, _observer| {
        let status = open_scanner(client, json!({}));
        assert_eq!(status["state"], "scanning", "status: {}", status);
        assert_eq!(status["type"], "node");
        // the default node: the highest seat with no frequency assigned (seat 8)
        assert_eq!(status["source"], "8");
        assert_eq!(status["selected"], 7);
        assert_eq!(status["mock_only"], true);
        assert_eq!(status["sample_mode"], "scanner");
        assert_eq!(status["scanner_mode"], false);
        let freqs = status["freqs"].as_array().expect("status has freqs");
        assert_eq!(freqs[0][0], 5325); // the lowest node scan frequency
        assert_eq!(freqs[0][2], "L");
        let total = freqs.len();
        assert!(total > 40, "node scan covers the whole band: {}", total);
        // frequencies outside the viewable band ranges (the margin above the
        // top channel) are not scanned
        let in_view = freqs
            .iter()
            .filter(|e| !e[2].as_str().unwrap_or("").is_empty())
            .count();
        assert!(in_view < total);

        // the mock source has no tuning to wait for: one update has them all
        let data = client.wait_for("band_scan_data", T);
        let values = data["values"].as_array().expect("values list");
        assert_eq!(values.len(), in_view, "a scan should cover every frequency");
        assert!(
            values.iter().any(|v| v[0] == 5658),
            "R1 should be in the scan: {:?}",
            values
        );
        assert!(values.iter().all(|v| v[1].is_i64()));

        // pausing stops the scan and the page is told so
        client.emit("band_scan_pause", &json!({"paused": true}));
        let st = client.wait_for("band_scan_status", T);
        assert_eq!(st["state"], "paused", "status: {}", st);

        // resuming starts it again
        client.drain();
        client.emit("band_scan_pause", &json!({"paused": false}));
        let data = client.wait_for("band_scan_data", T);
        assert_eq!(data["values"].as_array().map(|a| a.len()), Some(in_view));

        // only the R band: the L frequencies are left out of the scan
        let r_freqs: Vec<i64> = freqs
            .iter()
            .filter(|e| e[2].as_str().unwrap_or("").contains('R'))
            .map(|e| e[0].as_i64().unwrap())
            .collect();
        assert!(r_freqs.len() < total);
        client.drain();
        client.emit("band_scan_bands", &json!({"bands": "R"}));
        let data = wait_for_data_where(
            client,
            |d| {
                let vs = d["values"].as_array().map(|a| a.len()).unwrap_or(0);
                vs == r_freqs.len()
            },
            T,
        );
        for v in data["values"].as_array().unwrap() {
            assert!(r_freqs.contains(&v[0].as_i64().unwrap()));
        }

        // a single frequency, with no band
        client.drain();
        client.emit("band_scan_bands", &json!({"bands": "freq", "freq": 5701}));
        let data = wait_for_data_where(
            client,
            |d| {
                let vs = d["values"].as_array().cloned().unwrap_or_default();
                vs.len() == 1 && vs[0][0] == 5701
            },
            T,
        );
        assert_eq!(data["values"][0][0], 5701);

        // select another seat: the scan moves to it
        client.drain();
        client.emit("band_scan_node", &json!({"node": 2}));
        let st = client.wait_for("band_scan_status", T);
        assert_eq!(st["selected"], 2, "status: {}", st);
        assert_eq!(st["source"], "3");
    });
}

#[test]
fn band_scan_open_paused_does_not_scan() {
    with_server(|_server, client, _observer| {
        let status = open_scanner(client, json!({"paused": true}));
        assert_eq!(status["state"], "paused", "status: {}", status);
        assert_eq!(status["type"], "node");
    });
}

#[test]
fn band_scan_ignores_invalid_single_frequency() {
    with_server(|_server, client, _observer| {
        let _ = open_scanner(client, json!({}));
        // a frequency outside the node range is not a single-frequency view:
        // the page is treated as showing the default bands
        client.emit("band_scan_bands", &json!({"bands": "freq", "freq": 4999}));
        let data = wait_for_data_where(
            client,
            |d| d["values"].as_array().map(|a| a.len()).unwrap_or(0) > 40,
            T,
        );
        assert!(data["values"].as_array().unwrap().len() > 40);
    });
}
