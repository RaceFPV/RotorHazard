//! One-to-one guard: every socket event the reference server emits must be
//! emitted by the Rust server too.
//!
//! A page whose events are missing does not 404 — it renders and hangs, which
//! is how `/hardwarelog` and `/results` shipped dead. Comparing against the
//! templates alone is not enough: some pages listen for events the reference
//! server never sends (dead handlers on both sides), so Python's emit calls are
//! the ground truth for parity.
//!
//! Anything the Rust server does not emit yet must be listed in `KNOWN_GAPS`
//! with the reason, and a listed gap that has since been implemented fails —
//! the list can only shrink.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const PY_SOURCES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/server");
const RS_SOURCES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");

/// Payload keys that sit on an emit line and look like event names.
const NOT_EVENTS: &[&str] = &["emit_fn_name"];

/// Events the reference server emits that the Rust server does not, yet.
const KNOWN_GAPS: &[(&str, &str)] = &[
    // The split pass callout has nothing to hook: the Rust timer has no
    // sensor-split path (split timing is a whole subsystem the Python timer
    // gets from its node interface), so there is no split event to announce.
    ("phonetic_split_call", "split timing is not implemented in the Rust timer"),
    // Upstream emits this when a lost node port comes back
    // (server.py check_lost_serial_ports). The Rust timer has no lost-port
    // detection: hardware.rs reopens a port after read failures but keeps no
    // lost set and warns nobody, so there is no reconnect to announce. See
    // rust/UPSTREAM-PORT-GAPS.md (2026-12-21, lost_ports row).
    ("node_port_reconnected", "lost-port detection is not implemented in the Rust timer"),
    // Upstream added a Band Scanner subsystem (scanner.py BandScanner, 2026-12-24):
    // it emits band_scan_data and band_scan_status to the band_scanner room. The
    // Rust server has no scanner subsystem at all, so neither event is emitted.
    // See rust/UPSTREAM-PORT-GAPS.md (up to a0d3507, band-scanner rows).
    ("band_scan_data", "Band Scanner subsystem is not implemented in the Rust server"),
    ("band_scan_status", "Band Scanner subsystem is not implemented in the Rust server"),
];

fn files_with_ext(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_with_ext(&path, ext, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

/// Quoted strings on one line.
fn quoted_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' && c != '\'' {
            continue;
        }
        let quote = c;
        let mut value = String::new();
        let mut closed = false;
        while let Some(next) = chars.next() {
            if next == '\\' {
                if let Some(escaped) = chars.next() {
                    value.push(escaped);
                }
                continue;
            }
            if next == quote {
                closed = true;
                break;
            }
            value.push(next);
        }
        if closed && !value.is_empty() {
            out.push(value);
        }
    }
    out
}

/// Event names are snake_case identifiers; this filters out JSON keys, mime
/// types and human messages that share a line with an emit call.
fn looks_like_event(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    name.len() >= 2 && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn collect(dir: &str, ext: &str, needles: &[&str], window: usize) -> BTreeSet<String> {
    let mut files = Vec::new();
    files_with_ext(Path::new(dir), ext, &mut files);
    let mut out = BTreeSet::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !needles.iter().any(|needle| line.contains(needle)) {
                continue;
            }
            let joined = lines[i..(i + window).min(lines.len())].join(" ");
            if let Some(name) = quoted_strings(&joined)
                .into_iter()
                .find(|candidate| looks_like_event(candidate))
            {
                out.insert(name);
            }
        }
        // A name handed to an emit through a variable still has a literal
        // default: `unwrap_or("logpg_save_logs")`.
        for line in text.lines() {
            if !line.contains("unwrap_or(") {
                continue;
            }
            for candidate in quoted_strings(line) {
                if looks_like_event(&candidate) {
                    out.insert(candidate);
                }
            }
        }
    }
    out
}

fn python_emits() -> BTreeSet<String> {
    collect(
        PY_SOURCES,
        "py",
        &["emit('", "emit(\"", "_socket.emit", "SOCKET_IO.emit"],
        2,
    )
}

fn rust_emits() -> BTreeSet<String> {
    collect(
        RS_SOURCES,
        "rs",
        &[
            "emit_to_all(",
            "broadcast(",
            "broadcast_payload(",
            "emit_plugin_event(",
            ".emit(",
        ],
        6,
    )
}

fn known(event: &str) -> Option<&'static str> {
    KNOWN_GAPS
        .iter()
        .find(|(name, _)| *name == event)
        .map(|(_, reason)| *reason)
}

#[test]
fn every_event_python_emits_is_emitted_by_rust() {
    let python = python_emits();
    let rust = rust_emits();
    let mut missing: BTreeMap<String, String> = BTreeMap::new();
    for event in &python {
        if rust.contains(event)
            || known(event).is_some()
            || NOT_EVENTS.contains(&event.as_str())
        {
            continue;
        }
        missing.insert(event.clone(), "not emitted by the Rust server".to_string());
    }
    assert!(
        missing.is_empty(),
        "the reference server emits these events and the Rust server does not, \
         so the pages that listen for them never update:\n{:#?}\n\nPort the \
         event, or add it to KNOWN_GAPS with the reason.",
        missing
    );
}

#[test]
fn known_gap_list_has_no_stale_entries() {
    let rust = rust_emits();
    let stale: Vec<&str> = KNOWN_GAPS
        .iter()
        .filter(|(event, _)| rust.contains(*event))
        .map(|(event, _)| *event)
        .collect();
    assert!(
        stale.is_empty(),
        "KNOWN_GAPS lists events the Rust server emits now — remove them: {:?}",
        stale
    );
}

#[test]
fn the_scan_actually_sees_events() {
    // A guard that silently matches nothing is worse than no guard: this is the
    // check that caught a walker collecting zero templates.
    let python = python_emits();
    let rust = rust_emits();
    assert!(python.len() > 50, "python scan found only {} events", python.len());
    assert!(rust.len() > 50, "rust scan found only {} events", rust.len());
    assert!(python.contains("result_data"), "python scan missed result_data");
    assert!(rust.contains("result_data"), "rust scan missed result_data");
}
