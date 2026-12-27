//! Band Scanner "Add Server Port": scanning with a node on a serial port the
//! timer does not use (the fake C5MK eight-seat board on a pty).

mod common;

use common::*;
use serde_json::{json, Value};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);

fn python() -> String {
    std::env::var("PYTHON_BIN").unwrap_or_else(|_| "python3".to_string())
}

struct FakeBoard {
    child: Child,
    port: String,
}

impl Drop for FakeBoard {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Starts tests/fixtures/fake_c5mk.py on a pty and returns its port path.
fn start_fake_board() -> FakeBoard {
    let dir = std::env::temp_dir().join(format!(
        "rh_scan_port_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let port_file = dir.join("port");
    let log = dir.join("board.json");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_c5mk.py");
    let child = Command::new(python())
        .arg(script)
        .arg("--port-file")
        .arg(&port_file)
        .arg("--log")
        .arg(&log)
        .arg("--seats")
        .arg("8")
        .arg("--api")
        .arg("36")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn fake_c5mk.py");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            let port = text.trim().to_string();
            if !port.is_empty() {
                return FakeBoard { child, port };
            }
        }
        if Instant::now() > deadline {
            let _ = Command::new(python()).arg("--version").output();
            panic!("fake board did not create its pty (python: {})", python());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// socket.io acks carry the handler's return value as the first argument
fn ack_value(ack: Value) -> Value {
    ack.as_array()
        .and_then(|a| a.first().cloned())
        .unwrap_or(ack)
}

#[test]
fn band_scan_port_scans_with_an_added_server_port() {
    let board = start_fake_board();
    with_server(|_server, client, _observer| {
        let status = ack_value(client.emit_ack_payload(
            "band_scan_open",
            &json!({"bands": "LR"}),
            T,
        ));
        assert_eq!(status["type"], "node", "mock seats before a port: {}", status);

        // opening the pty can occasionally fail on a busy CI runner: retry a
        // few times before treating it as a failure
        let mut ack = Value::Null;
        for _ in 0..10 {
            ack = ack_value(client.emit_ack_payload(
                "band_scan_port",
                &json!({"port": board.port}),
                T,
            ));
            if ack["error"].is_null() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        if !ack["error"].is_null() {
            // diagnostic: why could the port not be opened?
            use std::io::IsTerminal;
            let std_open = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&board.port)
            {
                Ok(f) => format!("std open ok, is_terminal={}", f.is_terminal()),
                Err(e) => format!("std open err: {}", e),
            };
            let direct = match serialport::new(&board.port, 115200)
                .timeout(Duration::from_millis(250))
                .open()
            {
                Ok(_) => "serialport open ok".to_string(),
                Err(e) => format!("serialport open err: {:?}", e),
            };
            let listing = std::process::Command::new("ls")
                .args(["-l", "/dev/pts"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            panic!(
                "selecting the port failed: {} (port {}; {}; {}; python {}; ls /dev/pts:\n{})",
                ack,
                board.port,
                std_open,
                direct,
                python(),
                listing
            );
        }

        // the scan now runs on the board: a signal on 5800 MHz
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut values: std::collections::HashMap<u16, i64> = Default::default();
        let mut peak_ok = false;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let data = client.wait_for("band_scan_data", remaining);
            for v in data["values"].as_array().cloned().unwrap_or_default() {
                values.insert(v[0].as_u64().unwrap() as u16, v[1].as_i64().unwrap_or(0));
            }
            if values.len() > 40 {
                let (&peak, &rssi) = values.iter().max_by_key(|(_, r)| **r).unwrap();
                if (5790..=5810).contains(&peak) && rssi > 80 {
                    peak_ok = true;
                    break;
                }
            }
        }
        assert!(peak_ok, "no 5.8 GHz peak from the added port: {:?}", values);

        // the status now names the port and the module
        let status = ack_value(client.emit_ack_payload("band_scan_open", &json!({}), T));
        assert_eq!(status["type"], "esp32", "status: {}", status);
        assert_eq!(status["port"], board.port.as_str(), "status: {}", status);
        assert!(status["source"]
            .as_str()
            .unwrap_or("")
            .contains(&board.port));

        // a port with no node on it is refused, and the port stays selected
        let ack = ack_value(client.emit_ack_payload(
            "band_scan_port",
            &json!({"port": "/dev/rh-no-such-port"}),
            T,
        ));
        assert!(
            ack["error"].as_str().unwrap_or("").contains("Unable to connect"),
            "ack: {}",
            ack
        );
        let status = ack_value(client.emit_ack_payload("band_scan_open", &json!({}), T));
        assert_eq!(status["port"], board.port.as_str(), "status: {}", status);

        // clearing the port goes back to the timer's own seats (mock here)
        let ack = ack_value(client.emit_ack_payload("band_scan_port", &json!({"port": ""}), T));
        assert!(ack["error"].is_null(), "ack: {}", ack);
        let status = ack_value(client.emit_ack_payload("band_scan_open", &json!({}), T));
        assert!(status["port"].is_null(), "status: {}", status);
        assert_eq!(status["type"], "node", "status: {}", status);
    });
}
