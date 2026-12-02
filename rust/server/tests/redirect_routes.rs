//! Legacy paths the reference server answers with a 301.
//!
//! `server.py` keeps `redirect_race` and `redirect_heats` for previous versions
//! and Delta 5 clients, and the shared `home.html` still links to `/race` for
//! its "Start Race" button. The Rust server had no route for either path, so
//! the button fell through to the plugin fallback and returned 404.
//!
//! The status line is asserted from a raw socket on purpose: ureq follows
//! redirects, and what has to match upstream is the 301 itself, not the page it
//! eventually serves.

mod common;

use common::*;
use std::io::{Read, Write};
use std::net::TcpStream;

fn raw_get(base_url: &str, path: &str) -> String {
    let addr = base_url.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).expect("connect to server");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("send request");
    let mut buf = String::new();
    stream.read_to_string(&mut buf).expect("read response");
    buf
}

fn header_value(response: &str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.eq_ignore_ascii_case(name) {
            Some(value.trim().to_string())
        } else {
            None
        }
    })
}

#[test]
fn legacy_race_path_redirects_to_run() {
    let mut server = spawn_server();
    let response = raw_get(&server.base_url, "/race");
    assert!(
        response.starts_with("HTTP/1.1 301"),
        "expected 301 for /race, got: {:?}",
        response.lines().next()
    );
    assert_eq!(
        header_value(&response, "location").as_deref(),
        Some("/run"),
        "/race must point at the race page the UI now uses"
    );
    server.stop();
}

#[test]
fn legacy_heats_path_redirects_to_event() {
    let mut server = spawn_server();
    let response = raw_get(&server.base_url, "/heats");
    assert!(
        response.starts_with("HTTP/1.1 301"),
        "expected 301 for /heats, got: {:?}",
        response.lines().next()
    );
    assert_eq!(
        header_value(&response, "location").as_deref(),
        Some("/event"),
        "/heats must point at the event page"
    );
    server.stop();
}

#[test]
fn unknown_paths_still_404() {
    let mut server = spawn_server();
    let response = raw_get(&server.base_url, "/no-such-page");
    assert!(
        response.starts_with("HTTP/1.1 404"),
        "the redirect routes must not turn the fallback into a catch-all: {:?}",
        response.lines().next()
    );
    server.stop();
}
