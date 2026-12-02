//! Parity guard for the page socket events.
//!
//! A page whose events are not implemented does not 404 — it renders and hangs
//! at "Loading..." forever, which is how `/hardwarelog` shipped broken and how
//! `/results` still is. Nothing failed when that happened, because the routes
//! render and the socket layer simply never answers.
//!
//! This test pairs each template's `socket.on('...')` list against the events
//! the Rust sources emit. Anything unanswered must be in `KNOWN_GAPS`, and a
//! `KNOWN_GAPS` entry that has since been implemented fails too — so the list
//! can only shrink, and a new page cannot silently ship dead.
//!
//! The scan is textual: an event emitted through a variable with no literal
//! default cannot be seen. That is what `KNOWN_GAPS` is for — but an entry
//! there must be a real gap, not a false alarm.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const TEMPLATES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/server/templates");
const SHARED_JS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/server/static/js");
const SOURCES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");

/// Events a page waits for that the server does not emit yet. Implement one,
/// then delete its line: the test fails if a listed gap is already answered.
const KNOWN_GAPS: &[(&str, &str)] = &[
    // The Results page payload is Python's PageCache: every heat, its rounds,
    // each pilot race with laps and per-lap speeds, plus class rankings and the
    // event leaderboard. A real port, not a stub — a wrong payload would show
    // wrong standings, which is worse than the page not loading.
    ("results.html", "result_data"),
    ("streamclass.html", "result_data"),
    ("streamresults.html", "prestage_ready"),
    // Phonetic callouts: the announcer data (lap/split calls, leader name).
    ("current.html", "phonetic_data"),
    ("current.html", "phonetic_leader"),
    ("current.html", "phonetic_split_call"),
    ("current.html", "prestage_ready"),
    ("run.html", "phonetic_data"),
    ("run.html", "phonetic_leader"),
    ("run.html", "phonetic_split_call"),
    // Live node tuning pushed from the server after a settings change.
    ("run.html", "cluster_connect_change"),
    ("run.html", "first_pass_registered"),
    ("run.html", "node_crossing_change"),
    ("run.html", "node_enter_at_level"),
    ("run.html", "node_exit_at_level"),
    // Database import/export and per-heat attribute edits.
    ("format.html", "database_upload_done"),
    ("format.html", "heat_attribute_types"),
    ("format.html", "heat_expanded"),
    ("format.html", "recent_heat_data"),
    ("format.html", "reset_confirm"),
    ("format.html", "settings_save_logs"),
    // Settings page: config write-back, admin/secondary passwords, backups and
    // the Pi control actions (kill/reboot/shutdown).
    ("format.html", "option_update"),
    ("format.html", "set_config"),
    ("format.html", "set_option"),
    ("settings.html", "admin_password"),
    ("settings.html", "secondary_password"),
    ("settings.html", "send_config_file"),
    ("settings.html", "set_config"),
    ("settings.html", "set_option"),
    ("settings.html", "settings_save_logs"),
    ("settings.html", "update_server_messages"),
    ("settings.html", "imdtabler_rating"),
    ("settings.html", "cluster_connect_change"),
    ("settings.html", "node_crossing_change"),
    ("settings.html", "node_enter_at_level"),
    ("settings.html", "node_exit_at_level"),
    // Advanced settings: option changes and serial-port enumeration.
    ("advanced-settings.html", "option_update"),
    ("advanced-settings.html", "refresh_page"),
    ("advanced-settings.html", "update_server_messages"),
    // Node firmware update page.
    ("updatenodes.html", "server_restarting"),
    ("updatenodes.html", "upd_enable_update_button"),
    ("updatenodes.html", "upd_set_info_text"),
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

/// Every quoted string in `text`, honouring backslash escapes.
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

fn events_waited_for(path: &Path) -> BTreeSet<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out = BTreeSet::new();
    for (i, line) in lines.iter().enumerate() {
        if !line.contains("socket.on(") {
            continue;
        }
        let window = lines[i..(i + 3).min(lines.len())].join(" ");
        if let Some(first) = quoted_strings(&window)
            .into_iter()
            .find(|candidate| looks_like_event(candidate))
        {
            out.insert(first);
        }
    }
    out
}

/// Event names the Rust server emits.
fn events_emitted() -> BTreeSet<String> {
    const NEEDLES: &[&str] = &[
        "emit_to_all(",
        "broadcast(",
        "broadcast_payload(",
        "emit_plugin_event(",
        ".emit(",
    ];
    let mut files = Vec::new();
    files_with_ext(Path::new(SOURCES), "rs", &mut files);
    let mut out = BTreeSet::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !NEEDLES.iter().any(|needle| line.contains(needle)) {
                continue;
            }
            // Calls wrap: the name can be a line or two down.
            let window = lines[i..(i + 6).min(lines.len())].join(" ");
            if let Some(name) = quoted_strings(&window)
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

/// Events the shared layout and JS answer for every page.
fn shared_events() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut files = Vec::new();
    files_with_ext(Path::new(TEMPLATES), "html", &mut files);
    files.retain(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("layout"))
            .unwrap_or(false)
    });
    let mut js = Vec::new();
    files_with_ext(Path::new(SHARED_JS), "js", &mut js);
    files.extend(js);
    for file in files {
        out.extend(events_waited_for(&file));
    }
    out
}

fn page_templates() -> Vec<PathBuf> {
    let mut files = Vec::new();
    files_with_ext(Path::new(TEMPLATES), "html", &mut files);
    files.retain(|p| {
        !p.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("layout"))
            .unwrap_or(false)
    });
    files
}

fn known(page: &str) -> BTreeSet<String> {
    KNOWN_GAPS
        .iter()
        .filter(|(p, _)| *p == page)
        .map(|(_, e)| (*e).to_string())
        .collect()
}

#[test]
fn every_event_a_page_waits_for_is_answered() {
    let emitted = events_emitted();
    let shared = shared_events();
    let mut problems: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for file in page_templates() {
        let page = file.file_name().unwrap().to_string_lossy().to_string();
        let waited = events_waited_for(&file);
        let gaps = known(&page);
        let missing: Vec<String> = waited
            .iter()
            .filter(|event| {
                !emitted.contains(*event) && !shared.contains(*event) && !gaps.contains(*event)
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            problems.insert(page, missing);
        }
    }

    assert!(
        problems.is_empty(),
        "these pages wait for events the server never emits, so they hang at \
         \"Loading...\": {:#?}\n\nImplement the event, or add it to KNOWN_GAPS \
         with the reason it is not ported yet.",
        problems
    );
}

#[test]
fn known_gap_list_has_no_stale_entries() {
    let emitted = events_emitted();
    let shared = shared_events();
    let mut stale: Vec<String> = Vec::new();

    for (page, event) in KNOWN_GAPS {
        if emitted.contains(*event) || shared.contains(*event) {
            stale.push(format!("{}: {} is answered now", page, event));
        }
        let path = Path::new(TEMPLATES).join(page);
        if !path.is_file() {
            stale.push(format!("{}: no such template", page));
        } else if !events_waited_for(&path).contains(*event) {
            stale.push(format!("{}: no longer waits for {}", page, event));
        }
    }

    assert!(
        stale.is_empty(),
        "KNOWN_GAPS is out of date — remove these entries: {:#?}",
        stale
    );
}
