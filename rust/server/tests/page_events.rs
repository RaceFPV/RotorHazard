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
    // Announcer callouts: emitted from the lap path during a race.
    ("phonetic_data", "announcer lap call"),
    ("phonetic_leader", "announcer leader change"),
    ("phonetic_split_call", "announcer split call"),
    ("pause_speaking_queue", "announcer queue control"),
    ("resume_speaking_queue", "announcer queue control"),
    ("stage_ready", "announcer staging tone"),
    ("stop_timer", "announcer timer stop"),
    ("audio_owner", "audio owner election"),
    // Node tuning pushed to the run page.
    ("node_crossing_change", "per-node crossing flag push"),
    ("cluster_connect_change", "cluster connect/disconnect tone"),
    ("first_pass_registered", "first-pass flag push"),
    ("frequency_set", "frequency change push"),
    ("lap_edited", "lap edit push"),
    // Settings, config and Pi control.
    ("admin_password", "admin password readback"),
    ("secondary_password", "secondary password readback"),
    ("send_config_file", "config download"),
    ("refresh_page", "forced page reload"),
    ("server_restarting", "restart notice"),
    ("restart_server", "server restart handler"),
    ("restart_required", "restart-required notice"),
    ("restart_not_required", "restart-not-required notice"),
    ("kill_server", "server shutdown handler"),
    ("reboot_pi", "Pi reboot handler"),
    ("shutdown_pi", "Pi shutdown handler"),
    ("pi_time", "Pi clock readback"),
    ("update_server_messages", "server message banner"),
    // Heat and format pages.
    ("heat_attribute_types", "heat attribute registry"),
    ("heat_expanded", "expanded heat push"),
    ("recent_heat_data", "recent heats for a class"),
    ("reset_confirm", "reset confirmation"),
    ("database_upload_done", "database upload result"),
    ("database_delete_done", "database delete result"),
    // IMD analysis and firmware update page.
    ("imdtabler_rating", "IMD rating result"),
    ("upd_set_info_text", "firmware update status text"),
    ("upd_enable_update_button", "firmware update re-enable"),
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
