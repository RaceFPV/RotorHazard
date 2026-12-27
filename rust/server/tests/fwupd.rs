//! Firmware-update flow tests: the /updatenodes page context, the serial-port
//! listing/selection replies and the firmware-file checks
//! (server.py's firmware-update handlers).

mod common;

use common::*;
use serde_json::{json, Value};
use std::io::Write;
use std::time::Duration;

const T: Duration = Duration::from_secs(20);

/// socket.io acks carry the handler's return value as the first argument
fn ack_value(ack: Value) -> Value {
    ack.as_array().and_then(|a| a.first().cloned()).unwrap_or(ack)
}

/// an ESP-IDF application image for ESP32-C5 (id 23) with desc strings
fn app_image(project: &str, version: &str) -> Vec<u8> {
    let mut data = vec![0u8; 32 + 256];
    data[0] = 0xE9;
    data[12..14].copy_from_slice(&23u16.to_le_bytes());
    let desc = &mut data[32..32 + 256];
    desc[0..4].copy_from_slice(&0xABCD5432u32.to_le_bytes());
    let put = |buf: &mut [u8], text: &str| {
        let b = text.as_bytes();
        let n = b.len().min(buf.len());
        buf[..n].copy_from_slice(&b[..n]);
    };
    put(&mut desc[16..48], version);
    put(&mut desc[48..80], project);
    put(&mut desc[80..96], "11:22:33");
    put(&mut desc[96..112], "Dec 26 2026");
    data
}

#[test]
fn updatenodes_page_has_blank_default_without_a_port() {
    with_server(|server, _client, _observer| {
        let mut resp = ureq::get(&format!("{}/updatenodes", server.base_url))
            .call()
            .expect("GET /updatenodes");
        assert_eq!(resp.status(), 200);
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        // render_updatenodes: fwupd_port_str is null with no port selected and
        // fw_src_str is blank until one is
        assert!(
            body.contains("var fwupd_port_str = null;"),
            "updatenodes page has no fwupd_port_str"
        );
        assert!(
            body.contains("id=\"src_file_str\" value=\"\""),
            "updatenodes page must have a blank default firmware file without a port"
        );
    });
}

#[test]
fn list_serial_ports_replies_with_the_port_list() {
    with_server(|_server, client, _observer| {
        let reply = ack_value(client.emit_ack_payload("list_serial_ports", &json!({}), T));
        assert!(reply["pyserial"].is_boolean(), "reply: {}", reply);
        assert!(reply["ports"].is_array(), "reply: {}", reply);
        assert!(reply["configured_missing"].is_array(), "reply: {}", reply);
        for port in reply["ports"].as_array().unwrap() {
            assert!(port["device"].is_string(), "{}", port);
            assert!(port["recommended"].is_string(), "{}", port);
            assert!(port["aliases"].is_array(), "{}", port);
        }
    });
}

#[test]
fn serial_port_status_replies_for_configured_ports() {
    with_server(|_server, client, _observer| {
        // the mock-seat server has no configured serial ports
        let reply = ack_value(client.emit_ack_payload("get_serial_port_status", &json!({}), T));
        assert_eq!(reply.as_object().map(|o| o.len()), Some(0), "reply: {}", reply);
    });
}

#[test]
fn selecting_a_missing_port_is_refused() {
    with_server(|_server, client, _observer| {
        let reply = ack_value(client.emit_ack_payload(
            "select_fwupd_port",
            &json!({"port": "/dev/rh-no-such-port"}),
            T,
        ));
        assert_eq!(reply["ok"], false, "reply: {}", reply);

        let reply = ack_value(client.emit_ack_payload(
            "select_fwupd_port",
            &json!({"port": ""}),
            T,
        ));
        assert_eq!(reply["ok"], false, "reply: {}", reply);
    });
}

#[test]
fn setup_esp32_fwupd_port_refuses_a_port_with_no_module() {
    with_server(|_server, client, _observer| {
        let reply = ack_value(client.emit_ack_payload(
            "setup_esp32_fwupd_port",
            &json!({"port": "/dev/rh-no-such-port"}),
            T,
        ));
        assert_eq!(reply["ok"], false, "reply: {}", reply);
    });
}

#[test]
fn check_bpillfw_file_shows_the_firmware_info() {
    with_server(|_server, client, _observer| {
        let dir = std::env::temp_dir().join(format!("rh_fwupd_info_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("node_fw.bin");
        let mut data = vec![0xAAu8; 32];
        data.extend_from_slice(b"FIRMWARE_VERSION: 1.2.3\0");
        data.extend_from_slice(b"FIRMWARE_PROCTYPE: STM32F1\0");
        data.extend_from_slice(b"FIRMWARE_BUILDDATE: Jan 14 2026\0");
        data.extend_from_slice(b"FIRMWARE_BUILDTIME: 10:11:12\0");
        std::fs::write(&path, &data).unwrap();

        client.emit(
            "check_bpillfw_file",
            &json!({"src_file_str": path.to_string_lossy()}),
        );
        let text = client.wait_for("upd_set_info_text", T);
        let text = text.as_str().unwrap_or("");
        assert!(text.contains("Firmware update file size = "), "{}", text);
        assert!(text.contains("1.2.3"), "{}", text);
        assert!(text.contains("STM32F1"), "{}", text);
        assert!(text.contains("Jan 14 2026 10:11:12"), "{}", text);
        assert!(
            text.contains("No updatable interfaces are available on this device"),
            "{}",
            text
        );

        // a blank entry clears the text
        client.drain();
        client.emit("check_bpillfw_file", &json!({"src_file_str": ""}));
        let text = client.wait_for("upd_set_info_text", T);
        assert_eq!(text.as_str(), Some("<br><br><br><br>"));

        // a missing file is reported
        client.emit(
            "check_bpillfw_file",
            &json!({"src_file_str": "/definitely/not/here.bin"}),
        );
        let text = client.wait_for("upd_set_info_text", T);
        assert!(
            text.as_str().unwrap_or("").contains("Error reading firmware file"),
            "{}",
            text
        );
        std::fs::remove_dir_all(&dir).ok();
    });
}

#[test]
fn check_bpillfw_file_shows_an_esp32_package() {
    with_server(|_server, client, _observer| {
        let dir = std::env::temp_dir().join(format!("rh_fwupd_pkg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = app_image("fpvgate", "1.2.3+xiaoc5");
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            for (name, bytes) in [
                ("bootloader.bin", b"bl".as_slice()),
                ("partitions.bin", b"pt".as_slice()),
                ("ota_data_initial.bin", b"ota".as_slice()),
                ("firmware.bin", app.as_slice()),
            ] {
                w.start_file(name, opts).unwrap();
                w.write_all(bytes).unwrap();
            }
            w.finish().unwrap();
        }
        let path = dir.join("fpvgate_c5.zip");
        std::fs::write(&path, buf.into_inner()).unwrap();

        client.emit(
            "check_bpillfw_file",
            &json!({"src_file_str": path.to_string_lossy()}),
        );
        let text = client.wait_for("upd_set_info_text", T);
        let text = text.as_str().unwrap_or("");
        assert!(text.contains("Firmware update package: fpvgate 1.2.3+xiaoc5"), "{}", text);
        assert!(text.contains("ESP32-C5"), "{}", text);
        assert!(text.contains("Firmware update size = "), "{}", text);
        // no update port is selected on this server
        assert!(
            text.contains("No serial port is selected for the update"),
            "{}",
            text
        );
        std::fs::remove_dir_all(&dir).ok();
    });
}
