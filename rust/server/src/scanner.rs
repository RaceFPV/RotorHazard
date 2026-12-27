//! Band scanner: measures signal levels across the FPV band with a node, for
//! the Band Scanner page (port of src/server/scanner.py).
//!
//! All viewers see the same scan. A background thread runs while at least one
//! viewer (an open page that is not paused) exists and the hardware is not in
//! use by a race; results are emitted to the `band_scanner` socket room.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::db;
use crate::scan_frequencies::*;
use crate::serial::SerialNode;
use crate::state::{
    monotonic, SharedState, RACE_STATUS_RACING, RACE_STATUS_READY, RACE_STATUS_STAGING,
};

pub const SOCKET_ROOM: &str = "band_scanner";
const EMIT_INTERVAL_SECS: f64 = 0.1; // minimum time between updates sent to the page
const RETRY_SECS: f64 = 0.5; // time between checks while scanning is not possible
const ERROR_RETRY_SECS: f64 = 5.0; // time before trying again after an error
pub const SAMPLE_MODES: [&str; 2] = ["scanner", "race"]; // how an ESP32-C5 is scanned
const RACE_HOLD_SECS: f64 = 15.0; // limit for a race start to go from prepare_race() to staging

const ESP32_PROCTYPE_PREFIXES: &[&str] = &["Widscan58"];
const FPVGATE_BOARD_NAMES: &[&str] = &["c5zero", "xiaoc5", "c5mkaio"];
const RHFEAT_STM32_MODE: u16 = 0x0004;

// ---------------------------------------------------------------------------
// Node classification (util/esp32flasher.py, util/node_modules.py)
// ---------------------------------------------------------------------------

/// True if the proctype is an ESP32 (C5) one (is_esp32_proctype).
pub fn is_esp32_proctype(proctype: &str) -> bool {
    !proctype.is_empty()
        && (ESP32_PROCTYPE_PREFIXES
            .iter()
            .any(|p| proctype.starts_with(p))
            || FPVGATE_BOARD_NAMES.contains(&proctype))
}

/// The FPVGate C5MK board name for the given processor type (fpvgate_board_name).
#[allow(dead_code)] // parity helper: the FPVGate scanner-mode protocol is not ported
pub fn fpvgate_board_name(proctype: &str) -> Option<&'static str> {
    FPVGATE_BOARD_NAMES.iter().find(|n| **n == proctype).copied()
}

/// is_s32_bpill_node: an STM32 multi-node processor (tuning one receiver
/// holds up the others)
pub fn is_s32_bpill_node(proctype: &str, feat_flags: u16) -> bool {
    feat_flags & RHFEAT_STM32_MODE != 0 || proctype.to_uppercase().starts_with("STM32")
}

/// True if the proctype is (the first node on) an ESP32-C5 module with known firmware.
pub fn is_c5_node(proctype: &str) -> bool {
    is_esp32_proctype(proctype) && proctype.to_lowercase().contains("c5")
}

/// True if the node (the first one on its serial port) is on an ESP32-C5 module
/// with firmware that is not recognized: a board with more than one seat that
/// is not any of the known ones.
pub fn is_generic_c5_node(proctype: &str, multi_node_index: i32, feat_flags: u16) -> bool {
    multi_node_index >= 0
        && !is_esp32_proctype(proctype)
        && !is_s32_bpill_node(proctype, feat_flags)
}

// ---------------------------------------------------------------------------
// The seats that can be scanned
// ---------------------------------------------------------------------------

/// A node that can be used for scanning: a hardware node (serial Some) or a
/// mock seat (serial None).
#[derive(Clone)]
pub struct ScanNode {
    pub index: usize,
    pub serial: Option<Arc<SerialNode>>,
    /// the wanted frequency of the seat (the current profile's)
    pub frequency: u16,
}

impl ScanNode {
    pub fn is_mock(&self) -> bool {
        self.serial.is_none()
    }
    pub fn proctype(&self) -> String {
        self.serial
            .as_ref()
            .map(|s| s.firmware_proctype.clone())
            .unwrap_or_default()
    }
    pub fn multi_node_index(&self) -> i32 {
        self.serial.as_ref().map(|s| s.multi_node_index).unwrap_or(-1)
    }
    pub fn feat_flags(&self) -> u16 {
        self.serial.as_ref().map(|s| s.feat_flags).unwrap_or(0)
    }
    /// RHInterface.scan_supported: nodes with API level 18+ (mock seats: yes)
    pub fn scan_supported(&self) -> bool {
        match &self.serial {
            Some(s) => s.api_level >= 18,
            None => true,
        }
    }
}

fn hw_serial_nodes(state: &SharedState) -> Vec<Arc<SerialNode>> {
    state
        .hardware
        .lock()
        .unwrap()
        .as_ref()
        .map(|hw| hw.nodes.clone())
        .unwrap_or_default()
}

/// The wanted frequencies of the seats: the current profile's (the Rust port
/// keeps them in the database rather than on the node object).
pub fn seat_frequencies(state: &SharedState) -> Vec<u16> {
    db::with_db(state, |conn| {
        let pid = db::current_profile_id(conn);
        db::profile_frequencies(conn, pid)
            .iter()
            .map(|(_, _, f)| if *f > 0 { *f as u16 } else { 0 })
            .collect()
    })
}

/// All the seats that can be used for scanning now, in seat order
/// (BandScanner._scan_nodes).
pub fn scan_nodes(state: &SharedState) -> Vec<ScanNode> {
    let hw = hw_serial_nodes(state);
    let freqs = seat_frequencies(state);
    let total = state.node_count().max(hw.len());
    let mut out = Vec::new();
    for index in 0..total {
        let node = ScanNode {
            index,
            serial: hw.get(index).cloned(),
            frequency: freqs.get(index).copied().unwrap_or(0),
        };
        if node.scan_supported() {
            out.push(node);
        }
    }
    out
}

/// MockInterface.get_scan_levels: {frequency: current RSSI} of the mock seats
/// (the first seat at a frequency gives the value).
fn mock_scan_levels(state: &SharedState) -> Vec<(u16, i32)> {
    let hw_count = hw_serial_nodes(state).len();
    let freqs = seat_frequencies(state);
    let mock = state.mock.lock().unwrap();
    let mut levels: Vec<(u16, i32)> = Vec::new();
    for (i, m) in mock.iter().enumerate() {
        if i < hw_count {
            continue; // driven by the hardware update loop
        }
        let f = freqs.get(i).copied().unwrap_or(0);
        if f != 0 && !levels.iter().any(|(lf, _)| *lf == f) {
            levels.push((f, m.current_rssi as i32));
        }
    }
    levels
}

// ---------------------------------------------------------------------------
// Scan sources
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceKind {
    Node,      // one node: tune, dwell, read
    Mock,      // mock seats: show each mock node's RSSI on its frequency
    C5Seats,   // ESP32-C5 module: all of its seats at once
    GenericC5, // ESP32-C5 module with unrecognized firmware (seats)
}

impl SourceKind {
    pub fn type_name(self) -> &'static str {
        match self {
            SourceKind::Node | SourceKind::Mock => "node",
            _ => "esp32",
        }
    }
}

#[derive(Default)]
struct SrcState {
    /// C5Seats: frequency -> True if supported by the seats
    checked_freqs: HashMap<u16, bool>,
}

pub struct ScanSource {
    pub kind: SourceKind,
    pub nodes: Vec<ScanNode>,
    pub freqs: Vec<u16>,
    state: SharedState,
    closed: AtomicBool,
    st: Mutex<SrcState>,
}

impl ScanSource {
    pub fn new(state: SharedState, kind: SourceKind, nodes: Vec<ScanNode>) -> Arc<ScanSource> {
        let freqs = match kind {
            SourceKind::Node | SourceKind::Mock => node_scan_frequencies(),
            _ => c5_scan_frequencies(),
        };
        Arc::new(ScanSource {
            kind,
            nodes,
            freqs,
            state,
            closed: AtomicBool::new(false),
            st: Mutex::new(SrcState::default()),
        })
    }

    pub fn type_name(&self) -> &'static str {
        self.kind.type_name()
    }

    pub fn label(&self) -> String {
        match self.kind {
            SourceKind::Node | SourceKind::Mock => {
                (self.nodes[0].index + 1).to_string()
            }
            _ => {
                let first = &self.nodes[0];
                let proctype = first.proctype();
                let name = if proctype.is_empty() {
                    "ESP32-C5".to_string()
                } else {
                    proctype
                };
                let port = first
                    .serial
                    .as_ref()
                    .map(|s| s.port.clone())
                    .unwrap_or_default();
                format!("{} ({})", name, port)
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Returns those of the given frequencies to scan on the given pass
    /// (counted from zero).
    pub fn pass_freqs(&self, freqs: Vec<u16>, pass_num: u32) -> Vec<u16> {
        match self.kind {
            SourceKind::Mock => freqs,
            SourceKind::Node => {
                if pass_num % FILL_PASS_INTERVAL == 0 {
                    return freqs;
                }
                let channels = channel_frequencies(NODE_BANDS);
                freqs.into_iter().filter(|f| channels.contains_key(f)).collect()
            }
            SourceKind::C5Seats | SourceKind::GenericC5 => {
                if pass_num % FILL_PASS_INTERVAL == 0 {
                    return freqs;
                }
                let channels = channel_frequencies(LABEL_BANDS);
                freqs.into_iter().filter(|f| channels.contains_key(f)).collect()
            }
        }
    }

    /// Takes the hardware into use (scan_begin: reserve the nodes).
    pub fn open(&self) {
        for node in &self.nodes {
            if let Some(serial) = &node.serial {
                serial.set_scan_hold(true);
            }
        }
    }

    /// Returns the hardware to normal use (scan_end: restore frequency/levels).
    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        for node in &self.nodes {
            if let Some(serial) = &node.serial {
                scan_end(&self.state, serial, node.index);
            }
        }
    }

    /// Does one scan of the given frequencies, calling `cb` with each
    /// {frequency: RSSI} result; returns early if the source is closed or
    /// `cb` returns false.
    pub fn sweep(&self, freqs: &[u16], cb: &mut dyn FnMut(&[(u16, i32)]) -> bool) {
        match self.kind {
            SourceKind::Node => self.sweep_node(freqs, cb),
            SourceKind::Mock => self.sweep_mock(freqs, cb),
            SourceKind::C5Seats | SourceKind::GenericC5 => self.sweep_seats(freqs, cb),
        }
    }

    fn sweep_node(&self, freqs: &[u16], cb: &mut dyn FnMut(&[(u16, i32)]) -> bool) {
        for freq in freqs {
            match self.measure_nodes(std::slice::from_ref(&(self.nodes[0].clone(), *freq))) {
                None => return,
                Some(result) => {
                    if !cb(&result) {
                        return;
                    }
                }
            }
        }
    }

    fn sweep_mock(&self, freqs: &[u16], cb: &mut dyn FnMut(&[(u16, i32)]) -> bool) {
        // there is no tuning to wait for, so each update has all the frequencies
        std::thread::sleep(Duration::from_secs_f64(EMIT_INTERVAL_SECS));
        let mut result: BTreeMap<u16, i32> = BTreeMap::new();
        for (node_freq, rssi) in mock_scan_levels(&self.state) {
            if freqs.is_empty() {
                break;
            }
            let nearest = *freqs
                .iter()
                .min_by_key(|f| ((**f as i32) - (node_freq as i32)).abs())
                .unwrap();
            if ((nearest as i32) - (node_freq as i32)).abs() <= 5 {
                result.entry(nearest).or_insert(rssi);
            }
        }
        let out: Vec<(u16, i32)> = freqs
            .iter()
            .map(|f| (*f, result.get(f).copied().unwrap_or(0)))
            .collect();
        cb(&out);
    }

    /// Tunes the given nodes and returns {frequency: RSSI}; returns None if closed.
    fn measure_nodes(&self, tuned: &[(ScanNode, u16)]) -> Option<Vec<(u16, i32)>> {
        if self.is_closed() {
            return None;
        }
        for (node, freq) in tuned {
            if let Some(serial) = &node.serial {
                serial.scan_tune(*freq);
            }
        }
        let dwell = match &tuned[0].0.serial {
            Some(s) => s.scan_dwell_secs(),
            None => 0.0,
        };
        std::thread::sleep(Duration::from_secs_f64(dwell));
        if self.is_closed() {
            return None;
        }
        let mut out = Vec::new();
        for (node, freq) in tuned {
            if let Some(serial) = &node.serial {
                if let Some(rssi) = serial.scan_read_rssi() {
                    out.push((*freq, rssi));
                }
            }
        }
        Some(out)
    }

    /// Tunes a seat; returns false if the module does not support the
    /// frequency (its seat then stays on the one before).
    fn tune_seat(&self, node: &ScanNode, freq: u16) -> bool {
        let Some(serial) = &node.serial else {
            return false;
        };
        serial.scan_tune(freq);
        let mut st = self.st.lock().unwrap();
        if !st.checked_freqs.contains_key(&freq) {
            if serial.read_frequency() != Some(freq) {
                serial.scan_tune(freq); // (in case the command was lost)
                let ok = serial.read_frequency() == Some(freq);
                st.checked_freqs.insert(freq, ok);
            } else {
                st.checked_freqs.insert(freq, true);
            }
        }
        *st.checked_freqs.get(&freq).unwrap_or(&false)
    }

    /// Tunes the given seats and returns {frequency: RSSI} as soon as they
    /// have readings (without any that had none in time); None if closed.
    fn measure_seat_nodes(&self, tuned: &[(ScanNode, u16)]) -> Option<Vec<(u16, i32)>> {
        if self.is_closed() {
            return None;
        }
        let tuned: Vec<(ScanNode, u16)> = tuned
            .iter()
            .filter(|(node, freq)| self.tune_seat(node, *freq))
            .cloned()
            .collect();
        let deadline = Instant::now() + Duration::from_millis(C5_SEAT_MAX_WAIT_MS);
        std::thread::sleep(Duration::from_millis(C5_SEAT_WAIT_MS));
        let mut result: Vec<(u16, i32)> = Vec::new();
        for (node, freq) in &tuned {
            loop {
                if self.is_closed() {
                    return None;
                }
                let rssi = node
                    .serial
                    .as_ref()
                    .and_then(|s| s.scan_read_rssi())
                    .unwrap_or(0);
                if rssi > C5_SEAT_NO_RSSI {
                    result.push((*freq, rssi));
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2)); // POLL_SECS
            }
        }
        Some(result)
    }

    fn sweep_seats(&self, freqs: &[u16], cb: &mut dyn FnMut(&[(u16, i32)]) -> bool) {
        let checked: HashMap<u16, bool> = self.st.lock().unwrap().checked_freqs.clone();
        let freqs: Vec<u16> = freqs
            .iter()
            .copied()
            .filter(|f| checked.get(f).copied().unwrap_or(true))
            .collect();
        let seats = self.nodes.len().max(1);
        for pos in (0..freqs.len()).step_by(seats) {
            let chunk = &freqs[pos..(pos + seats).min(freqs.len())];
            let tuned: Vec<(ScanNode, u16)> = self
                .nodes
                .iter()
                .cloned()
                .zip(chunk.iter().copied())
                .collect();
            match self.measure_seat_nodes(&tuned) {
                None => return,
                Some(result) => {
                    if !cb(&result) {
                        return;
                    }
                }
            }
        }
    }
}

/// RHInterface.scan_end: releases the node from the band scanner and restores
/// its frequency and enter/exit levels.
fn scan_end(state: &SharedState, serial: &SerialNode, index: usize) {
    serial.set_scan_hold(false);
    if index < hw_serial_nodes(state).len() {
        // (a node on a lost port is restored when its port is reopened)
        let freq = seat_frequencies(state).get(index).copied().unwrap_or(0);
        let mut restored = false;
        for _ in 0..=crate::serial::MAX_FREQUENCY_RETRY_COUNT {
            if serial.set_frequency(freq) {
                restored = true;
                break;
            }
        }
        if !restored {
            tracing::warn!(
                "Unable to restore frequency {} on node {} after band scan",
                freq,
                index + 1
            );
        }
        let (enter, exit) = crate::autoadjust::node_levels(state, index);
        let _ = serial.write_enter_at_level(enter as u16);
        let _ = serial.write_exit_at_level(exit as u16);
    }
    // sync to the node's lap count instead of recording a pass seen while scanning
    if let Some(hw) = state.hardware.lock().unwrap().as_mut() {
        if index < hw.lap_check_pending.len() {
            hw.lap_check_pending[index] = true;
        }
    }
}

// ---------------------------------------------------------------------------
// The scanner
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Viewer {
    paused: bool,
    bands: String,
    freq: Option<u16>,
}

struct Inner {
    viewers: HashMap<String, Viewer>,
    selected_node: Option<usize>,
    sample_mode: &'static str,
    race_hold_until: Option<f64>,
    stopped: bool,
    error_str: Option<String>,
    logged_error_str: Option<String>,
    last_status: Option<Value>,
    source: Option<Arc<ScanSource>>,
}

pub struct BandScanner {
    inner: Mutex<Inner>,
    /// tokio runtime handle: the scan thread is a plain OS thread and needs it
    /// to spawn the (async) socket room emissions
    rt: std::sync::OnceLock<tokio::runtime::Handle>,
}

impl BandScanner {
    pub fn new() -> Self {
        BandScanner {
            inner: Mutex::new(Inner {
                viewers: HashMap::new(),
                selected_node: None,
                sample_mode: SAMPLE_MODES[0],
                race_hold_until: None,
                stopped: false,
                error_str: None,
                logged_error_str: None,
                last_status: None,
                source: None,
            }),
            rt: std::sync::OnceLock::new(),
        }
    }

    /// Gives the scanner the tokio handle it emits through (called once at
    /// startup, from inside the runtime).
    pub fn set_runtime(&self, handle: tokio::runtime::Handle) {
        let _ = self.rt.set(handle);
    }

    fn emit_room(&self, state: &SharedState, event: &'static str, payload: Value) {
        if let Some(ns) = state.io.get().and_then(|io| io.of("/")) {
            if let Some(handle) = self.rt.get() {
                let handle = handle.clone();
                handle.spawn(async move {
                    if let Err(e) = ns.to(SOCKET_ROOM).emit(event, &payload).await {
                        tracing::warn!("band scanner emit {} failed: {:?}", event, e);
                    }
                });
            }
        }
    }

    // -- hardware selection -------------------------------------------------

    /// Returns the nodes of each connected ESP32-C5 module; those with
    /// firmware that is not recognized come last.
    fn c5_modules(&self, state: &SharedState) -> Vec<Vec<ScanNode>> {
        let mut order: Vec<String> = Vec::new();
        let mut by_port: HashMap<String, Vec<ScanNode>> = HashMap::new();
        for node in scan_nodes(state) {
            if let Some(serial) = &node.serial {
                let port = serial.port.clone();
                if !by_port.contains_key(&port) {
                    order.push(port.clone());
                }
                by_port.entry(port).or_default().push(node);
            }
        }
        let mut known = Vec::new();
        let mut generic = Vec::new();
        for port in order {
            let nodes = by_port.remove(&port).unwrap();
            let first = &nodes[0];
            let p = first.proctype();
            if is_c5_node(&p) {
                known.push(nodes);
            } else if is_generic_c5_node(&p, first.multi_node_index(), first.feat_flags()) {
                generic.push(nodes);
            }
        }
        known.into_iter().chain(generic).collect()
    }

    /// Highest node with no frequency assigned, or the highest node if all have one.
    fn default_node(&self, state: &SharedState) -> Option<ScanNode> {
        let nodes = scan_nodes(state);
        if nodes.is_empty() {
            return None;
        }
        nodes
            .iter()
            .rev()
            .find(|n| n.frequency == 0)
            .cloned()
            .or_else(|| nodes.last().cloned())
    }

    fn selection_available(&self, state: &SharedState) -> bool {
        let selected = self.inner.lock().unwrap().selected_node;
        match selected {
            Some(idx) => scan_nodes(state).iter().any(|n| n.index == idx),
            None => false,
        }
    }

    fn get_source(&self, state: &SharedState) -> Option<Arc<ScanSource>> {
        let modules = self.c5_modules(state);
        if !modules.is_empty() {
            let sources: Vec<Arc<ScanSource>> = modules
                .into_iter()
                .map(|nodes| {
                    let kind = if is_c5_node(&nodes[0].proctype()) {
                        SourceKind::C5Seats
                    } else {
                        SourceKind::GenericC5
                    };
                    ScanSource::new(state.clone(), kind, nodes)
                })
                .collect();
            if let Some(s) = sources.iter().find(|s| !self.race_conflict(state, s)) {
                return Some(s.clone());
            }
            return sources.into_iter().next();
        }
        let node = if self.selection_available(state) {
            let selected = self.inner.lock().unwrap().selected_node;
            selected.and_then(|idx| scan_nodes(state).into_iter().find(|n| n.index == idx))
        } else {
            self.default_node(state)
        };
        let node = node?;
        let kind = if node.is_mock() {
            SourceKind::Mock
        } else {
            SourceKind::Node
        };
        Some(ScanSource::new(state.clone(), kind, vec![node]))
    }

    fn has_scanner_mode(&self, _source: &ScanSource) -> bool {
        // scanner-mode protocols (FPVGate / Widscan58 monitor mode) are not
        // ported; ESP32-C5 modules are always scanned with their seats
        false
    }

    /// True if the source can't be used because of a race in progress (or
    /// being started): it has a node with a frequency assigned, or is on an
    /// S32_BPill (where tuning one receiver holds up the others).
    pub fn race_conflict(&self, state: &SharedState, source: &ScanSource) -> bool {
        let race_status = state.race.lock().unwrap().race_status;
        {
            let mut inner = self.inner.lock().unwrap();
            if race_status != RACE_STATUS_STAGING && race_status != RACE_STATUS_RACING {
                match inner.race_hold_until {
                    None => return false,
                    Some(until) => {
                        if race_status != RACE_STATUS_READY || monotonic() > until {
                            inner.race_hold_until = None;
                            return false;
                        }
                    }
                }
            } else {
                inner.race_hold_until = None;
            }
        }
        if source.type_name() == "node" && source.nodes[0].multi_node_index() >= 0 {
            return true; // S32_BPill
        }
        let freqs = seat_frequencies(state);
        source
            .nodes
            .iter()
            .any(|n| freqs.get(n.index).copied().unwrap_or(0) != 0)
    }

    /// Returns False if other hardware is to be used: a different node was
    /// selected on the page, or an ESP32-C5 was connected.
    fn is_selected(&self, state: &SharedState, source: &Arc<ScanSource>) -> bool {
        if source.type_name() == "esp32" {
            return true;
        }
        if !self.c5_modules(state).is_empty() {
            return false;
        }
        let selected = self.inner.lock().unwrap().selected_node;
        match selected {
            Some(idx) if self.selection_available(state) => source.nodes[0].index == idx,
            _ => true,
        }
    }

    /// Returns True if scanning with the source is to go on.
    fn is_usable(&self, state: &SharedState, source: &Arc<ScanSource>) -> bool {
        if !self.is_active() {
            return false;
        }
        {
            let inner = self.inner.lock().unwrap();
            match &inner.source {
                Some(current) if Arc::ptr_eq(current, source) => {}
                _ => return false,
            }
        }
        let current = scan_nodes(state);
        source
            .nodes
            .iter()
            .all(|n| current.iter().any(|c| c.index == n.index))
            && self.is_selected(state, source)
            && !self.race_conflict(state, source)
    }

    // -- viewers ------------------------------------------------------------

    pub fn open_viewer(
        &self,
        state: &SharedState,
        sid: &str,
        paused: bool,
        bands: &str,
        freq: Option<i64>,
    ) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.viewers.insert(
                sid.to_string(),
                Viewer {
                    paused,
                    bands: VIEW_BANDS.to_string(),
                    freq: None,
                },
            );
            Self::set_bands_locked(&mut inner, sid, bands, freq);
        }
        let _ = state;
    }

    fn check_bands(bands: &str) -> String {
        let out: String = VIEW_BANDS.chars().filter(|b| bands.contains(*b)).collect();
        if out.is_empty() {
            VIEW_BANDS.to_string()
        } else {
            out
        }
    }

    fn set_bands_locked(inner: &mut Inner, sid: &str, bands: &str, freq: Option<i64>) {
        let (min_freq, max_freq) = single_freq_range("node");
        let single_flag = bands == SINGLE_FREQ_VIEW
            && freq
                .map_or(false, |f| f >= min_freq as i64 && f <= max_freq as i64);
        let checked = if single_flag {
            String::new()
        } else {
            Self::check_bands(bands)
        };
        if let Some(viewer) = inner.viewers.get_mut(sid) {
            viewer.bands = checked;
            viewer.freq = if single_flag { freq.map(|f| f as u16) } else { None };
        }
    }

    pub fn set_paused(&self, sid: &str, paused: bool) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(viewer) = inner.viewers.get_mut(sid) {
            viewer.paused = paused;
        }
    }

    pub fn set_bands(&self, sid: &str, bands: &str, freq: Option<i64>) {
        let mut inner = self.inner.lock().unwrap();
        Self::set_bands_locked(&mut inner, sid, bands, freq);
    }

    pub fn close_viewer(&self, sid: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.viewers.remove(sid);
    }

    /// Returns the (bands, single frequencies) to scan: those shown on any
    /// page that is not paused.
    fn active_bands(&self) -> (BTreeSet<char>, BTreeSet<u16>) {
        let inner = self.inner.lock().unwrap();
        let mut bands = BTreeSet::new();
        let mut freqs = BTreeSet::new();
        for viewer in inner.viewers.values().filter(|v| !v.paused) {
            for c in viewer.bands.chars() {
                bands.insert(c);
            }
            if let Some(f) = viewer.freq {
                if f != 0 {
                    freqs.insert(f);
                }
            }
        }
        (bands, freqs)
    }

    /// Selects the node to scan with (None for the default).
    pub fn select_node(&self, state: &SharedState, node: Option<i64>) {
        let total = state.node_count();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.selected_node = node
                .filter(|n| *n >= 0 && (*n as usize) < total)
                .map(|n| n as usize);
            inner.error_str = None;
        }
        self.emit_status(state);
    }

    /// Sets how an ESP32-C5 is scanned: one of SAMPLE_MODES.
    pub fn set_sample_mode(&self, state: &SharedState, mode: Option<&str>) {
        if let Some(mode) = mode {
            if SAMPLE_MODES.contains(&mode) {
                let mut inner = self.inner.lock().unwrap();
                inner.sample_mode = SAMPLE_MODES.iter().find(|m| **m == mode).unwrap();
                inner.error_str = None;
                drop(inner);
                self.emit_status(state);
            }
        }
    }

    pub fn is_active(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        !inner.stopped && inner.viewers.values().any(|v| !v.paused)
    }

    // -- status and data for the page --------------------------------------

    pub fn get_status(&self, state: &SharedState) -> Value {
        let (stored, sample_mode, error_str) = {
            let inner = self.inner.lock().unwrap();
            (
                inner.source.clone(),
                inner.sample_mode,
                inner.error_str.clone(),
            )
        };
        let source = match stored {
            Some(s) if self.is_selected(state, &s) => Some(s),
            _ => self.get_source(state),
        };
        let mut status = json!({
            "state": "scanning",
            "type": Value::Null,
            "source": Value::Null,
            "nodes": [],
            "mock_only": false,
            "selected": Value::Null,
            "freqs": [],
            "error": Value::Null,
            "sample_mode": sample_mode,
            "port": Value::Null,
            "scanner_mode": false,
        });
        let Some(source) = source else {
            status["state"] = json!("no_nodes");
            return status;
        };
        status["type"] = json!(source.type_name());
        status["source"] = json!(source.label());
        status["scanner_mode"] = json!(self.has_scanner_mode(&source));
        status["freqs"] = json!(labeled_frequencies(&source.freqs));
        if source.type_name() == "node" {
            status["selected"] = json!(source.nodes[0].index);
            status["nodes"] = Value::Array(
                scan_nodes(state)
                    .iter()
                    .map(|n| json!([n.index, n.frequency]))
                    .collect(),
            );
            status["mock_only"] = json!(hw_serial_nodes(state).is_empty());
        }
        if self.race_conflict(state, &source) {
            status["state"] = json!("race");
        } else if let Some(err) = &error_str {
            status["state"] = json!("error");
            status["error"] = json!(err);
        } else if !self.is_active() {
            status["state"] = json!("paused");
        }
        status
    }

    /// Sends the status to the open pages if it changed.
    pub fn emit_status(&self, state: &SharedState) {
        let status = self.get_status(state);
        let mut inner = self.inner.lock().unwrap();
        if inner.last_status.as_ref() != Some(&status) {
            inner.last_status = Some(status.clone());
            drop(inner);
            self.emit_room(state, "band_scan_status", status);
        }
    }

    // -- scanning -----------------------------------------------------------

    fn release(&self) {
        let source = {
            let mut inner = self.inner.lock().unwrap();
            inner.source.take()
        };
        if let Some(source) = source {
            source.close();
        }
    }

    /// To be called when a race is about to start; stops scanning with any
    /// hardware used by the race.
    pub fn prepare_race(&self, state: &SharedState) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.race_hold_until = Some(monotonic() + RACE_HOLD_SECS);
        }
        let source = self.inner.lock().unwrap().source.clone();
        if let Some(source) = source {
            if self.race_conflict(state, &source) {
                tracing::info!("Band scanner stopped for race");
                self.release();
            }
        }
    }

    /// Stops scanning until `start()` is called (server shutdown, fw update).
    #[allow(dead_code)] // server.py calls this on shutdown and before a node fw update
    pub fn stop(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.stopped = true;
        }
        self.release();
    }

    /// Allows scanning (again) after `stop()`.
    #[allow(dead_code)]
    pub fn start(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.stopped = false;
    }

    /// One iteration of the scan thread loop.
    fn run_once(&self, state: &SharedState) -> Result<(), String> {
        let source = match self.get_source(state) {
            Some(s) if self.is_active() && !self.race_conflict(state, &s) => s,
            _ => {
                self.emit_status(state);
                std::thread::sleep(Duration::from_secs_f64(RETRY_SECS));
                return Ok(());
            }
        };
        {
            let mut inner = self.inner.lock().unwrap();
            inner.source = Some(source.clone());
        }
        source.open();
        self.emit_status(state);
        self.scan_source(state, &source);
        Ok(())
    }

    /// The scan loop: runs while a page is watching (until the source is no
    /// longer usable).
    fn scan_source(&self, state: &SharedState, source: &Arc<ScanSource>) {
        tracing::info!(
            "Band scanner using {} {}",
            if source.type_name() == "esp32" {
                "ESP32-C5 module"
            } else {
                "node"
            },
            source.label()
        );
        let mut values: BTreeMap<u16, i32> = BTreeMap::new();
        let mut last_emit_time: f64 = 0.0;
        let mut active: Option<(BTreeSet<char>, BTreeSet<u16>)> = None;
        let mut pass_num: u32 = 0;
        let (min_freq, max_freq) = single_freq_range(source.type_name());
        while self.is_usable(state, source) {
            let now_active = self.active_bands();
            if active.as_ref() != Some(&now_active) {
                active = Some(now_active);
                pass_num = 0;
            }
            let (bands, single_freqs) = active.clone().unwrap();
            let in_bands: Vec<u16> = source
                .freqs
                .iter()
                .copied()
                .filter(|f| {
                    let vb = view_bands(*f);
                    bands.iter().any(|b| vb.contains(*b))
                })
                .collect();
            let freqs = source.pass_freqs(in_bands, pass_num);
            let mut all: BTreeSet<u16> = freqs.into_iter().collect();
            for f in &single_freqs {
                if (*f as i32) >= min_freq && (*f as i32) <= max_freq {
                    all.insert(*f);
                }
            }
            let freqs: Vec<u16> = all.into_iter().collect();
            pass_num += 1;
            let mut idle_flag = true;
            let mut stop_now = false;
            if !freqs.is_empty() {
                let mut cb = |batch: &[(u16, i32)]| -> bool {
                    idle_flag = false;
                    {
                        let mut inner = self.inner.lock().unwrap();
                        inner.logged_error_str = None;
                    }
                    for (freq, rssi) in batch {
                        values.insert(*freq, *rssi);
                    }
                    if !self.is_usable(state, source) {
                        stop_now = true;
                        return false;
                    }
                    let now = monotonic();
                    if now - last_emit_time >= EMIT_INTERVAL_SECS {
                        last_emit_time = now;
                        let payload = json!({
                            "values": values.iter().map(|(f, v)| json!([f, v])).collect::<Vec<_>>()
                        });
                        self.emit_room(state, "band_scan_data", payload);
                        values.clear();
                        self.emit_status(state);
                    }
                    if active.as_ref() != Some(&self.active_bands()) {
                        return false; // bands changed: start a new pass
                    }
                    true
                };
                source.sweep(&freqs, &mut cb);
            }
            if stop_now {
                return;
            }
            if idle_flag {
                std::thread::sleep(Duration::from_secs_f64(EMIT_INTERVAL_SECS));
                self.emit_status(state);
            }
        }
    }

    /// Runs until scanning is no longer active (Python BandScanner._run).
    pub fn run(&self, state: &SharedState) {
        tracing::info!("Band scanner started");
        while self.is_active() {
            match self.run_once(state) {
                Ok(()) => {}
                Err(err) => {
                    let logged = self.inner.lock().unwrap().logged_error_str.clone();
                    if logged.as_deref() != Some(err.as_str()) {
                        tracing::warn!("Error in band scanner: {}", err);
                        self.inner.lock().unwrap().logged_error_str = Some(err.clone());
                    }
                    self.release();
                    self.inner.lock().unwrap().error_str = Some(err);
                    self.emit_status(state);
                    std::thread::sleep(Duration::from_secs_f64(ERROR_RETRY_SECS));
                    self.inner.lock().unwrap().error_str = None;
                }
            }
            self.release();
        }
        tracing::info!("Band scanner stopped");
        self.emit_status(state);
    }
}

/// The scanner's background thread body: runs the scan loop while a page is
/// watching and the hardware can be used.
pub fn scanner_thread(state: SharedState) {
    loop {
        if state.scanner.is_active() {
            state.scanner.run(&state);
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esp32_and_fpvgate_proctypes() {
        assert!(is_esp32_proctype("Widscan58 C5"));
        assert!(is_esp32_proctype("c5zero"));
        assert!(is_esp32_proctype("xiaoc5"));
        assert!(is_esp32_proctype("c5mkaio"));
        assert!(!is_esp32_proctype("c5_generic"));
        assert!(!is_esp32_proctype(""));
        assert_eq!(fpvgate_board_name("c5zero"), Some("c5zero"));
        assert_eq!(fpvgate_board_name("c5_generic"), None);
    }

    #[test]
    fn c5_node_classification() {
        assert!(is_c5_node("Widscan58 C5"));
        assert!(is_c5_node("c5zero"));
        assert!(!is_c5_node("c5_generic")); // unknown firmware -> generic
        assert!(!is_c5_node("STM32F1"));
    }

    #[test]
    fn generic_c5_needs_more_than_one_seat_and_no_known_type() {
        assert!(is_generic_c5_node("c5_generic", 0, 0));
        assert!(is_generic_c5_node("", 0, 0));
        assert!(!is_generic_c5_node("c5_generic", -1, 0)); // a single node
        assert!(!is_generic_c5_node("Widscan58 C5", 0, 0)); // known firmware
        assert!(!is_generic_c5_node("STM32F1", 0, 0)); // S32_BPill by name
        assert!(!is_generic_c5_node("c5_generic", 0, RHFEAT_STM32_MODE)); // S32_BPill by flag
    }

    #[test]
    fn s32_bpill_by_name_or_flag() {
        assert!(is_s32_bpill_node("STM32F1", 0));
        assert!(is_s32_bpill_node("stm32 multi", 0));
        assert!(is_s32_bpill_node("", RHFEAT_STM32_MODE));
        assert!(!is_s32_bpill_node("c5_generic", 0));
    }

    #[test]
    fn check_bands_filters_to_viewable_bands() {
        assert_eq!(BandScanner::check_bands("LR"), "LR");
        assert_eq!(BandScanner::check_bands("R"), "R");
        assert_eq!(BandScanner::check_bands("L"), "L");
        assert_eq!(BandScanner::check_bands("X"), "LR"); // nothing viewable -> default
        assert_eq!(BandScanner::check_bands(""), "LR");
    }
}
