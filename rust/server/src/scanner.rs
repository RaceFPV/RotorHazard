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
    GenericC5, // ESP32-C5 module with unrecognized firmware (seats, or a
               // scanner mode found by checking the known ones)
    Fpvgate,   // ESP32-C5 module running FPVGate firmware, its scanner mode
    Widscan58, // ESP32-C5 module running Widscan58 firmware, its monitor mode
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
    /// True while the module is in its scanner mode (FPVGate/Widscan58)
    scanning: bool,
    /// True while the module's port is reserved for the scanner mode
    held: bool,
    fg_status: Option<FgStatus>,
    ws_monitor: Option<Value>,
    /// raw receive buffer for the scanner-mode protocols
    buffer: Vec<u8>,
    /// scanner-mode protocol error (ends the scan loop like an IOError)
    error: Option<String>,
}

pub struct ScanSource {
    pub kind: SourceKind,
    pub nodes: Vec<ScanNode>,
    pub freqs: Vec<u16>,
    state: SharedState,
    closed: AtomicBool,
    st: Mutex<SrcState>,
    /// GenericC5: source for the scanner mode in use, if any
    mode_source: Mutex<Option<Arc<ScanSource>>>,
    /// per-port scanner-mode check results (shared by all BandScanner sources)
    modes: ModeCache,
    /// set if the nodes are those of a port used only for scanning
    pub scan_port: Option<Arc<ScanPort>>,
}

impl ScanSource {
    pub fn new(
        state: SharedState,
        kind: SourceKind,
        nodes: Vec<ScanNode>,
        modes: ModeCache,
        scan_port: Option<Arc<ScanPort>>,
    ) -> Arc<ScanSource> {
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
            mode_source: Mutex::new(None),
            modes,
            scan_port,
        })
    }

    pub fn type_name(&self) -> &'static str {
        self.kind.type_name()
    }

    pub fn label(&self) -> String {
        match self.kind {
            SourceKind::Node | SourceKind::Mock => {
                if let Some(port) = &self.scan_port {
                    return port.label.lock().unwrap().clone();
                }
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
            SourceKind::C5Seats => Self::seat_pass_freqs(freqs, pass_num),
            SourceKind::Fpvgate | SourceKind::Widscan58 => {
                if self.is_scanning_mode() {
                    return freqs;
                }
                Self::seat_pass_freqs(freqs, pass_num)
            }
            SourceKind::GenericC5 => {
                let child = self.mode_source.lock().unwrap().clone();
                match child {
                    Some(child) => child.pass_freqs(freqs, pass_num),
                    None => Self::seat_pass_freqs(freqs, pass_num),
                }
            }
        }
    }

    /// C5Seats: only the channels are scanned on the passes between the
    /// fill-in passes
    fn seat_pass_freqs(freqs: Vec<u16>, pass_num: u32) -> Vec<u16> {
        if pass_num % FILL_PASS_INTERVAL == 0 {
            return freqs;
        }
        let channels = channel_frequencies(LABEL_BANDS);
        freqs.into_iter().filter(|f| channels.contains_key(f)).collect()
    }

    /// Takes the hardware into use (scan_begin: reserve the nodes).
    pub fn open(&self) {
        match self.kind {
            SourceKind::Fpvgate | SourceKind::Widscan58 => self.open_scanner_source(),
            SourceKind::GenericC5 => self.open_generic_c5(),
            _ => self.open_seats(),
        }
    }

    fn open_seats(&self) {
        for node in &self.nodes {
            if let Some(serial) = &node.serial {
                serial.set_scan_hold(true);
            }
        }
    }

    /// Returns the hardware to normal use (scan_end: restore frequency/levels).
    pub fn close(&self) {
        match self.kind {
            SourceKind::GenericC5 => {
                let child = self.mode_source.lock().unwrap().clone();
                if let Some(child) = child {
                    self.closed.store(true, Ordering::Relaxed);
                    child.close();
                    return;
                }
            }
            SourceKind::Fpvgate | SourceKind::Widscan58 => {
                let (held, scanning) = {
                    let st = self.st.lock().unwrap();
                    (st.held, st.scanning)
                };
                if held {
                    if scanning {
                        if let Err(ex) = self.end_scanner() {
                            tracing::warn!(
                                "Error ending band scan on port '{}': {}",
                                self.port_name(),
                                ex
                            );
                        }
                    }
                    let mut st = self.st.lock().unwrap();
                    st.held = false;
                    st.scanning = false;
                }
            }
            _ => {}
        }
        self.closed.store(true, Ordering::Relaxed);
        for node in &self.nodes {
            if let Some(serial) = &node.serial {
                if self.scan_port.is_some() {
                    // ScanPortInterface.scan_end: put back the frequency the
                    // node had (it is not one of the timer's nodes)
                    serial.set_scan_hold(false);
                    serial.scan_tune(node.frequency);
                } else {
                    scan_end(&self.state, serial, node.index);
                }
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
            SourceKind::C5Seats => self.sweep_seats(freqs, cb),
            SourceKind::GenericC5 => {
                let child = self.mode_source.lock().unwrap().clone();
                match child {
                    Some(child) => child.sweep(freqs, cb),
                    None => self.sweep_seats(freqs, cb),
                }
            }
            SourceKind::Fpvgate | SourceKind::Widscan58 => {
                if !self.is_scanning_mode() {
                    return self.sweep_seats(freqs, cb);
                }
                let groups: Vec<Vec<u16>> = if self.kind == SourceKind::Fpvgate {
                    freqs.chunks(GATE_GROUP_SIZE).map(|c| c.to_vec()).collect()
                } else {
                    ws_groups(freqs)
                };
                for group in groups {
                    if self.is_closed() {
                        return;
                    }
                    let result = if self.kind == SourceKind::Fpvgate {
                        self.fg_measure(&group)
                    } else {
                        self.ws_measure(&group)
                    };
                    match result {
                        Ok(values) => {
                            if !cb(&values) {
                                return;
                            }
                        }
                        Err(e) => {
                            self.set_error(e);
                            return;
                        }
                    }
                }
            }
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
            if serial.scan_read_frequency() != Some(freq) {
                serial.scan_tune(freq); // (in case the command was lost)
                let ok = serial.scan_read_frequency() == Some(freq);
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

/// scan_port.py ScanPort: a serial port with a node that is used only by the
/// band scanner, and is not one of the nodes of the timer.
pub struct ScanPort {
    pub port: String,
    /// for the page; includes the type of node once that is known
    pub label: Mutex<String>,
    /// type of scan source last used with the port
    pub type_name: Mutex<&'static str>,
    /// True if the sample mode could be selected for it
    pub scanner_mode: AtomicBool,
    pub nodes: Mutex<Vec<ScanNode>>,
    /// held while opening/closing the port (scan_port.py's `scan_port.lock`:
    /// the scan thread must not open it at the same time as the page)
    open_lock: Mutex<()>,
}

impl ScanPort {
    pub fn new(port: &str) -> Arc<ScanPort> {
        Arc::new(ScanPort {
            port: port.to_string(),
            label: Mutex::new(port.to_string()),
            type_name: Mutex::new("esp32"),
            scanner_mode: AtomicBool::new(true),
            nodes: Mutex::new(Vec::new()),
            open_lock: Mutex::new(()),
        })
    }

    /// True if the port is open and its connection was not lost.
    pub fn is_usable(&self) -> bool {
        !self.nodes.lock().unwrap().is_empty()
    }

    /// Opens the port and finds the node(s) on it; Err if there are none.
    pub fn open(&self) -> Result<(), String> {
        let _guard = self.open_lock.lock().unwrap();
        self.open_locked()
    }

    fn open_locked(&self) -> Result<(), String> {
        if self.is_usable() {
            return Ok(());
        }
        self.close_locked();
        let discovered = crate::serial::discover_nodes(std::slice::from_ref(&self.port), None);
        let mut nodes: Vec<ScanNode> = Vec::new();
        for (idx, serial_node) in discovered.into_iter().enumerate() {
            if serial_node.api_level < 18 {
                continue; // scan_supported
            }
            let frequency = serial_node.frequency;
            nodes.push(ScanNode {
                index: idx,
                serial: Some(Arc::new(serial_node)),
                frequency,
            });
        }
        if nodes.is_empty() {
            return Err(format!(
                "Unable to connect to a node on port '{}'",
                self.port
            ));
        }
        let first = nodes[0].serial.as_ref().unwrap();
        let name = if first.firmware_proctype.is_empty() {
            "USB".to_string()
        } else {
            first.firmware_proctype.clone()
        };
        *self.label.lock().unwrap() = format!("{} ({})", name, self.port);
        *self.nodes.lock().unwrap() = nodes;
        Ok(())
    }

    pub fn close(&self) {
        let _guard = self.open_lock.lock().unwrap();
        self.close_locked();
    }

    fn close_locked(&self) {
        let nodes = std::mem::take(&mut *self.nodes.lock().unwrap());
        if !nodes.is_empty() {
            tracing::info!("Band scanner closed serial port '{}'", self.port);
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
    /// port added on the page, to use instead of the nodes of the timer
    scan_port: Option<Arc<ScanPort>>,
}

pub struct BandScanner {
    inner: Mutex<Inner>,
    /// per-port C5 scanner-mode check results (checked once per connection)
    modes: ModeCache,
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
                scan_port: None,
            }),
            modes: Arc::new(Mutex::new(HashMap::new())),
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

    /// BandScanner._get_port_source
    fn get_port_source(&self, state: &SharedState, port: &Arc<ScanPort>) -> Option<Arc<ScanSource>> {
        if !port.is_usable() {
            return None;
        }
        let nodes = port.nodes.lock().unwrap().clone();
        let first = &nodes[0];
        let proctype = first.proctype();
        let kind = if is_c5_node(&proctype)
            || is_generic_c5_node(&proctype, first.multi_node_index(), first.feat_flags())
        {
            self.c5_source_kind(first)
        } else {
            SourceKind::Node
        };
        let source = ScanSource::new(
            state.clone(),
            kind,
            if kind == SourceKind::Node {
                vec![first.clone()]
            } else {
                nodes
            },
            self.modes.clone(),
            Some(port.clone()),
        );
        *port.type_name.lock().unwrap() = source.type_name();
        Some(source)
    }

    fn get_source(&self, state: &SharedState) -> Option<Arc<ScanSource>> {
        let scan_port = self.inner.lock().unwrap().scan_port.clone();
        if let Some(port) = scan_port {
            return self.get_port_source(state, &port);
        }
        let modules = self.c5_modules(state);
        if !modules.is_empty() {
            let sources: Vec<Arc<ScanSource>> = modules
                .into_iter()
                .map(|nodes| {
                    let kind = self.c5_source_kind(&nodes[0]);
                    ScanSource::new(state.clone(), kind, nodes, self.modes.clone(), None)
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
        Some(ScanSource::new(
            state.clone(),
            kind,
            vec![node],
            self.modes.clone(),
            None,
        ))
    }

    /// BandScanner._c5_scanner_class: the scanner-mode source class for a C5
    /// module by its firmware.
    fn c5_scanner_kind(node: &ScanNode) -> SourceKind {
        let proctype = node.proctype();
        if fpvgate_board_name(&proctype).is_some() {
            SourceKind::Fpvgate
        } else if is_esp32_proctype(&proctype) {
            SourceKind::Widscan58
        } else {
            SourceKind::GenericC5
        }
    }

    /// BandScanner._c5_source_class: the C5 source class to use with the
    /// current sample mode.
    fn c5_source_kind(&self, node: &ScanNode) -> SourceKind {
        if self.inner.lock().unwrap().sample_mode == "race" {
            SourceKind::C5Seats
        } else {
            Self::c5_scanner_kind(node)
        }
    }

    /// BandScanner._has_scanner_mode: True if the sample mode can be selected
    /// for the source; until the module was checked this is True for known
    /// firmware, or if 'race' is selected (as the module is not checked then).
    fn has_scanner_mode(&self, source: &ScanSource) -> bool {
        if source.type_name() != "esp32" {
            return false;
        }
        let modes = checked_modes(&self.modes, &source.nodes[0]);
        match Self::c5_scanner_kind(&source.nodes[0]) {
            SourceKind::Fpvgate => modes.fpvgate.unwrap_or(true),
            SourceKind::Widscan58 => modes.widscan58.unwrap_or(true),
            _ => {
                let any = modes.fpvgate == Some(true) || modes.widscan58 == Some(true);
                let none_checked = modes.fpvgate.is_none() && modes.widscan58.is_none();
                any || (self.inner.lock().unwrap().sample_mode == "race" && none_checked)
            }
        }
    }

    /// True if the source can't be used because of a race in progress (or
    /// being started): it has a node with a frequency assigned, or is on an
    /// S32_BPill (where tuning one receiver holds up the others).
    pub fn race_conflict(&self, state: &SharedState, source: &ScanSource) -> bool {
        if source.scan_port.is_some() {
            return false;
        }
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
        let scan_port = self.inner.lock().unwrap().scan_port.clone();
        if scan_port.is_some() || source.scan_port.is_some() {
            return match (&scan_port, &source.scan_port) {
                (Some(current), Some(selected)) => {
                    Arc::ptr_eq(current, selected)
                        && (source.type_name() != "esp32"
                            || source.kind == self.c5_source_kind(&source.nodes[0]))
                }
                _ => false,
            };
        }
        if source.type_name() == "esp32" {
            // type(source) is self._c5_source_class(source.nodes[0])
            return source.kind == self.c5_source_kind(&source.nodes[0]);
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
        let current: Vec<ScanNode> = match &source.scan_port {
            Some(port) => port.nodes.lock().unwrap().clone(),
            None => scan_nodes(state),
        };
        !current.is_empty()
            && source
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

    /// BandScanner._close_unused_port: closes the added port if no page is
    /// open; it stays selected.
    fn close_unused_port(&self) {
        let (scan_port, should_close) = {
            let inner = self.inner.lock().unwrap();
            (
                inner.scan_port.clone(),
                inner.stopped || inner.viewers.is_empty(),
            )
        };
        if let Some(port) = scan_port {
            if should_close {
                port.close();
            }
        }
    }

    /// SerialPortInfo._norm_key: a key for comparing port names.
    pub fn norm_key(path: &str) -> String {
        let path = path.trim();
        if path.is_empty() {
            return String::new();
        }
        if path.contains("://") {
            return path.to_lowercase(); // network port: compared as given
        }
        if cfg!(windows) {
            let upper = path.to_uppercase();
            return upper.strip_prefix("\\\\.\\").map(|s| s.to_string()).unwrap_or(upper);
        }
        std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| path.to_string())
    }

    /// BandScanner.set_port (scan_port.py): selects a serial port to scan with
    /// (None for the nodes of the timer); Err if there is no node on it, and
    /// then goes back to what was used before.
    pub fn set_port(&self, state: &SharedState, port: Option<&str>) -> Result<(), String> {
        let port = port
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        let previous = self.inner.lock().unwrap().scan_port.clone();
        if let (Some(new_port), Some(prev)) = (&port, &previous) {
            if prev.is_usable() && Self::norm_key(&prev.port) == Self::norm_key(new_port) {
                return Ok(());
            }
        }
        let Some(port) = port else {
            self.change_port(state, None);
            return Ok(());
        };
        let scan_port = ScanPort::new(&port);
        self.change_port(state, Some(scan_port.clone()));
        if let Err(e) = self.open_port(state, &scan_port) {
            let still_selected = self
                .inner
                .lock()
                .unwrap()
                .scan_port
                .as_ref()
                .map_or(false, |p| Arc::ptr_eq(p, &scan_port));
            if still_selected {
                self.change_port(state, previous);
            }
            return Err(e);
        }
        Ok(())
    }

    fn change_port(&self, state: &SharedState, new_port: Option<Arc<ScanPort>>) {
        let previous = {
            let mut inner = self.inner.lock().unwrap();
            let prev = std::mem::replace(&mut inner.scan_port, new_port);
            inner.error_str = None;
            prev
        };
        if let Some(prev) = &previous {
            let in_use = {
                let inner = self.inner.lock().unwrap();
                inner.source.as_ref().map_or(false, |s| {
                    s.scan_port
                        .as_ref()
                        .map_or(false, |p| Arc::ptr_eq(p, prev))
                })
            };
            if in_use {
                self.release();
            }
        }
        self.emit_status(state);
        if let Some(prev) = previous {
            prev.close();
        }
    }

    /// BandScanner._open_port: opens the port if needed.
    fn open_port(&self, state: &SharedState, scan_port: &Arc<ScanPort>) -> Result<(), String> {
        let is_current = self
            .inner
            .lock()
            .unwrap()
            .scan_port
            .as_ref()
            .map_or(false, |p| Arc::ptr_eq(p, scan_port));
        if is_current && !scan_port.is_usable() {
            scan_port.open()?;
            let still_current = self
                .inner
                .lock()
                .unwrap()
                .scan_port
                .as_ref()
                .map_or(false, |p| Arc::ptr_eq(p, scan_port));
            if !still_current {
                scan_port.close(); // another one was selected meanwhile
            }
        }
        self.close_unused_port();
        let _ = state;
        Ok(())
    }

    /// BandScanner.release_ports: to be called when the given serial ports are
    /// about to be opened for another use.
    #[allow(dead_code)] // server.py calls this from the fw-update / port-change flows
    pub fn release_ports(&self, state: &SharedState, ports: &[String]) {
        let Some(scan_port) = self.inner.lock().unwrap().scan_port.clone() else {
            return;
        };
        let keys: Vec<String> = ports.iter().map(|p| Self::norm_key(p)).collect();
        if keys.contains(&Self::norm_key(&scan_port.port)) {
            tracing::info!(
                "Serial port '{}' is no longer used by band scanner",
                scan_port.port
            );
            self.change_port(state, None);
        }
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
        let (stored, sample_mode, error_str, scan_port) = {
            let inner = self.inner.lock().unwrap();
            (
                inner.source.clone(),
                inner.sample_mode,
                inner.error_str.clone(),
                inner.scan_port.clone(),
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
            "port": scan_port.as_ref().map(|p| p.port.clone()),
            "scanner_mode": false,
        });
        let Some(source) = source else {
            if let Some(port) = &scan_port {
                // not open (yet), or its connection was lost
                let type_name = *port.type_name.lock().unwrap();
                status["type"] = json!(type_name);
                status["source"] = json!(port.label.lock().unwrap().clone());
                status["scanner_mode"] = json!(port.scanner_mode.load(Ordering::Relaxed));
                status["freqs"] = json!(local_scan_frequencies()[type_name]);
                status["state"] = json!(if error_str.is_some() {
                    "error"
                } else if self.is_active() {
                    "connecting"
                } else {
                    "paused"
                });
                status["error"] = json!(error_str);
                return status;
            }
            status["state"] = json!("no_nodes");
            return status;
        };
        status["type"] = json!(source.type_name());
        status["source"] = json!(source.label());
        status["scanner_mode"] = json!(self.has_scanner_mode(&source));
        if let Some(port) = &source.scan_port {
            port.scanner_mode
                .store(status["scanner_mode"].as_bool().unwrap_or(false), Ordering::Relaxed);
        }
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
        // BandScanner._reopen_port: a scan port that is not open is reopened
        let scan_port = self.inner.lock().unwrap().scan_port.clone();
        if let Some(port) = scan_port {
            if !port.is_usable() {
                port.open()?;
            }
        }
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
        self.scan_source(state, &source)?;
        Ok(())
    }

    /// The scan loop: runs while a page is watching (until the source is no
    /// longer usable).
    fn scan_source(&self, state: &SharedState, source: &Arc<ScanSource>) -> Result<(), String> {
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
                if let Some(err) = source.take_error() {
                    return Err(err);
                }
            }
            if stop_now {
                return Ok(());
            }
            if idle_flag {
                std::thread::sleep(Duration::from_secs_f64(EMIT_INTERVAL_SECS));
                self.emit_status(state);
            }
        }
        Ok(())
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
            state.scanner.close_unused_port();
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

// ---------------------------------------------------------------------------
// ESP32-C5 scanner modes: FPVGate's scanner mode (binary frames) and
// Widscan58's monitor mode (text commands + frames).  These are used when the
// module's firmware has one of those scanner modes; otherwise (and in 'race'
// sample mode) the module is scanned with its seats.
// ---------------------------------------------------------------------------

const C5_REPLY_TIMEOUT_SECS: f64 = 0.4;
const C5_MAX_ATTEMPTS: usize = 3; // a command is sent again if there is no reply
const C5_NODE_MODE_ATTEMPTS: usize = 20;
const C5_NODE_MODE_WAIT_SECS: f64 = 0.05;
const C5_REVISION_REQUEST: &[u8] = &[0x22];

/// Which C5 scanner modes a module was found to have (checked once per
/// connection; reset when the serial port is reopened).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ModeCheck {
    pub fpvgate: Option<bool>,
    pub widscan58: Option<bool>,
}

pub type ModeCache = Arc<Mutex<HashMap<String, (u32, ModeCheck)>>>;

/// C5ScannerSource.checked_modes
fn checked_modes(modes: &ModeCache, node: &ScanNode) -> ModeCheck {
    let Some(serial) = &node.serial else {
        return ModeCheck::default();
    };
    let reopen = serial.reopen_count();
    let mut cache = modes.lock().unwrap();
    match cache.get(&serial.port) {
        Some((count, m)) if *count == reopen => *m,
        _ => {
            let m = ModeCheck::default();
            cache.insert(serial.port.clone(), (reopen, m));
            m
        }
    }
}

fn set_mode_check(modes: &ModeCache, node: &ScanNode, kind: SourceKind, value: bool) {
    let Some(serial) = &node.serial else {
        return;
    };
    let reopen = serial.reopen_count();
    let mut cache = modes.lock().unwrap();
    let entry = cache
        .entry(serial.port.clone())
        .or_insert((reopen, ModeCheck::default()));
    if entry.0 != reopen {
        *entry = (reopen, ModeCheck::default());
    }
    // modes[type(self)] = scanning_flag or modes.get(type(self), False)
    match kind {
        SourceKind::Fpvgate => {
            entry.1.fpvgate = Some(value || entry.1.fpvgate.unwrap_or(false));
        }
        SourceKind::Widscan58 => {
            entry.1.widscan58 = Some(value || entry.1.widscan58.unwrap_or(false));
        }
        _ => {}
    }
}

/// url_port.is_revision_reply: a valid reply to READ_REVISION_CODE
fn is_revision_reply(data: &[u8]) -> bool {
    data.len() == 3 && (data[0] != 0 || data[1] != 0) && data[0].wrapping_add(data[1]) == data[2]
}

/// statistics.median of the values
fn median(values: &mut Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

// ---- FPVGate scanner mode ------------------------------------------------

const FG_READ_SLEEP_SECS: f64 = 0.002;
const FG_FRAME_SYNC: [u8; 2] = [0xa5, 0x5a];
const FG_MAX_FRAME_LEN: usize = 2048;
const FG_RECORD_HEADER_LEN: usize = 12;
const FG_RECORD_COUNT_POS: usize = 2;
const FG_RECORD_LEVEL_LEN: usize = 14; // struct '<IhhHBBBB'
const FG_FAILED_FLAG: u8 = 1;

#[derive(Clone)]
struct FgStatus {
    pilots: String,
    gain: i64,
    mode: Option<String>,
    node_gain: i64,
    min_db: f64,
    max_db: f64,
}

fn find_sync(data: &[u8], sync: [u8; 2], from: usize) -> Option<usize> {
    if data.len() < 2 || from + 2 > data.len() {
        return None;
    }
    (from..=data.len() - 2).find(|&i| data[i] == sync[0] && data[i + 1] == sync[1])
}

/// FPVGateSource.crc16 (CRC-16/X-25, table form)
fn fg_crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &val in data {
        crc ^= val as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x8408;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFF
}

/// FPVGateSource.read_frames: takes the frames out of the receive buffer,
/// as (type, payload).
fn fg_read_frames(buffer: &mut Vec<u8>, incoming: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut data = std::mem::take(buffer);
    data.extend_from_slice(incoming);
    let mut frames: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut pos: usize = 0;
    loop {
        match find_sync(&data, FG_FRAME_SYNC, pos) {
            Some(p) => pos = p,
            None => {
                pos = data.len().saturating_sub(1).max(pos);
                break;
            }
        }
        if data.len() < pos + 5 {
            break;
        }
        let frame_type = data[pos + 2];
        let length = (data[pos + 3] as usize) | ((data[pos + 4] as usize) << 8);
        let start = pos + 5;
        let end = start + length;
        if length <= FG_MAX_FRAME_LEN {
            if data.len() < end + 2 {
                break;
            }
            let crc = (data[end] as u16) | ((data[end + 1] as u16) << 8);
            if fg_crc16(&data[pos + 2..end]) == crc {
                frames.push((frame_type, data[start..end].to_vec()));
                pos = end + 2;
                continue;
            }
        }
        pos += 1; // not a valid frame
    }
    *buffer = data[pos..].to_vec();
    frames
}

/// FPVGateSource.parse_record: [(frequency, level in dB), ...] of a record,
/// or None if not complete (or a level failed).
fn fg_parse_record(payload: &[u8]) -> Option<Vec<(u16, f64)>> {
    let count = if payload.len() >= FG_RECORD_HEADER_LEN {
        payload[FG_RECORD_COUNT_POS] as usize
    } else {
        0
    };
    if count == 0 || payload.len() != FG_RECORD_HEADER_LEN + count * FG_RECORD_LEVEL_LEN {
        return None;
    }
    let mut out: Vec<(u16, f64)> = Vec::with_capacity(count);
    for i in 0..count {
        let lvl = &payload[FG_RECORD_HEADER_LEN + i * FG_RECORD_LEVEL_LEN..][..FG_RECORD_LEVEL_LEN];
        if lvl[12] & FG_FAILED_FLAG != 0 {
            return None;
        }
        let level = i16::from_le_bytes([lvl[4], lvl[5]]);
        let freq = u16::from_le_bytes([lvl[8], lvl[9]]);
        out.push((freq, level as f64 / 100.0));
    }
    Some(out)
}

/// FPVGateSource.parse_status: the values from the text of a 'status' command
/// (possibly in more than one part), or None if not complete.
fn fg_parse_status(text: &str) -> Option<FgStatus> {
    let mut pilots: Option<String> = None;
    let mut gain: Option<i64> = None;
    let mut mode: Option<String> = None;
    let mut node_gain: Option<i64> = None;
    let mut min_db: Option<f64> = None;
    let mut max_db: Option<f64> = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("pilots ") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == ',') {
                pilots = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("gain ") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() && rest[digits.len()..].starts_with(' ') {
                gain = digits.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("scanmode ") {
            let word: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !word.is_empty() {
                mode = Some(word);
            }
        } else if line.starts_with("node ") {
            if let Some(pos) = line.rfind(" gain ") {
                let rest = &line[pos + " gain ".len()..];
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() {
                    let after = &rest[digits.len()..];
                    let trimmed = after.trim_start_matches(' ');
                    if trimmed.len() < after.len() {
                        if let Some(r) = trimmed.strip_prefix("map ") {
                            if let Some((a, b)) = r.split_once("..") {
                                let num_prefix = |text: &str| -> String {
                                    text.trim_start()
                                        .chars()
                                        .take_while(|c| {
                                            c.is_ascii_digit() || *c == '-' || *c == '.'
                                        })
                                        .collect()
                                };
                                let lo_num = num_prefix(a);
                                let hi_num = num_prefix(b);
                                let b_trim = b.trim_start();
                                if !lo_num.is_empty()
                                    && !hi_num.is_empty()
                                    && b_trim[hi_num.len()..].starts_with(" dB")
                                {
                                    node_gain = digits.parse().ok();
                                    min_db = lo_num.parse().ok();
                                    max_db = hi_num.parse().ok();
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Some(FgStatus {
        pilots: pilots?,
        gain: gain?,
        mode,
        node_gain: node_gain?,
        min_db: min_db?,
        max_db: max_db?,
    })
}

/// FPVGateSource.to_rssi: a level in dB to the RSSI values the firmware gives
/// as a node
fn fg_to_rssi(status: &FgStatus, level_db: f64) -> i32 {
    let value = (((level_db - status.min_db) * 1023.0 / (status.max_db - status.min_db)) + 0.5)
        as i32
        / 4;
    value.clamp(1, 254)
}

// ---- Widscan58 monitor mode ----------------------------------------------

const WS_READ_SLEEP_SECS: f64 = 0.004;
const WS_MAX_FRAME_LEN: usize = 8192;
const WS_FRAME_SYNC: [u8; 2] = [0xa5, 0x52];
const WS_LEVELS_HEADER_LEN: usize = 32; // struct '<IIIIIIHBBBBBB'
const WS_LEVELS_CHANNEL_LEN: usize = 4; // struct '<BBBB'

/// zlib.crc32
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Widscan58Source.read_items: the (lines, frames) in the received data.
fn ws_read_items(buffer: &mut Vec<u8>, incoming: &[u8]) -> (Vec<String>, Vec<(u8, Vec<u8>)>) {
    buffer.extend_from_slice(incoming);
    let mut lines: Vec<String> = Vec::new();
    let mut frames: Vec<(u8, Vec<u8>)> = Vec::new();
    while !buffer.is_empty() {
        if buffer[0] == WS_FRAME_SYNC[0] {
            if buffer.len() < 6 {
                break;
            }
            let frame_type = buffer[2];
            let length = (buffer[4] as usize) | ((buffer[5] as usize) << 8);
            let end = 6 + length;
            if buffer[1] == WS_FRAME_SYNC[1] && length <= WS_MAX_FRAME_LEN {
                if buffer.len() < end + 4 {
                    break;
                }
                let crc = u32::from_le_bytes([
                    buffer[end],
                    buffer[end + 1],
                    buffer[end + 2],
                    buffer[end + 3],
                ]);
                if crc32(&buffer[..end]) == crc {
                    frames.push((frame_type, buffer[6..end].to_vec()));
                    buffer.drain(..end + 4);
                    continue;
                }
            }
            buffer.remove(0); // not a valid frame
        } else {
            let line_end = buffer.iter().position(|&b| b == b'\n');
            let sync_pos = buffer.iter().position(|&b| b == WS_FRAME_SYNC[0]);
            match (line_end, sync_pos) {
                (Some(le), sp) if sp.map_or(true, |sp| le < sp) => {
                    let line = String::from_utf8_lossy(&buffer[..le])
                        .trim_end_matches('\r')
                        .to_string();
                    lines.push(line);
                    buffer.drain(..le + 1);
                }
                (_, Some(sp)) if sp > 0 => {
                    // partial line before a frame
                    buffer.drain(..sp);
                }
                _ => {
                    if buffer.len() > WS_MAX_FRAME_LEN {
                        buffer.clear();
                    }
                    break;
                }
            }
        }
    }
    (lines, frames)
}

/// Widscan58Source.receiver_commands: the commands for the receiver settings
/// in the given configuration (of either mode).
fn ws_receiver_commands(config: &Value) -> Vec<String> {
    let mut cmds: Vec<String> = Vec::new();
    if config.get("gain_mode").and_then(|v| v.as_str()) == Some("HARDWARE") {
        cmds.push("GAIN HARDWARE".to_string());
    } else if let Some(gain) = config.get("gain").filter(|v| !v.is_null()) {
        cmds.push(format!("GAIN MANUAL {}", gain));
    }
    if let Some(nfft) = config.get("nfft").and_then(|v| v.as_i64()).filter(|v| *v != 0) {
        cmds.push(format!("FFT {}", nfft));
    }
    cmds
}

/// Widscan58Source.read_json: the JSON object in a reply line.
fn ws_read_json(cmd: &str, reply: &str) -> Result<Value, String> {
    let err = || format!("Unexpected reply from band-scanner module for '{}': {}", cmd, reply);
    let at = reply.find('{').ok_or_else(err)?;
    serde_json::from_str(&reply[at..]).map_err(|_| err())
}

/// Widscan58Source.parse_levels: the RSSI values in a levels frame if it is
/// for the given frequencies, else None.
fn ws_parse_levels(payload: &[u8], freqs: &[u16]) -> Option<Vec<i32>> {
    if payload.len() < WS_LEVELS_HEADER_LEN {
        return None;
    }
    let tuned_mhz =
        u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]) as f64 / 1000.0;
    let count = payload[31] as usize;
    if count != freqs.len()
        || payload.len() < WS_LEVELS_HEADER_LEN + count * WS_LEVELS_CHANNEL_LEN
        || freqs
            .iter()
            .any(|f| ((*f as f64) - tuned_mhz).abs() > C5_MAX_OFFSET_MHZ as f64)
    {
        return None;
    }
    let mut values: Vec<Option<i32>> = vec![None; count];
    for idx in 0..count {
        let off = WS_LEVELS_HEADER_LEN + idx * WS_LEVELS_CHANNEL_LEN;
        let channel = payload[off] as usize;
        if channel >= count {
            return None;
        }
        values[channel] = Some(payload[off + 2] as i32);
    }
    values.into_iter().collect()
}

/// Widscan58Source.groups: the groups of frequencies measured together; some
/// on each side of the receiver's tuning, not near it, and groups after each
/// other far apart so that a late measurement can be recognized.
fn ws_groups(freqs: &[u16]) -> Vec<Vec<u16>> {
    let mut groups: Vec<Vec<u16>> = Vec::new();
    if freqs.is_empty() {
        return groups;
    }
    let block = C5_BLOCK_MHZ as i32;
    let names = C5_CHANNEL_NAMES.len();
    let first_freq = freqs[0] as i32;
    let last_freq = freqs[freqs.len() - 1] as i32;
    let mut start = first_freq;
    while start <= last_freq {
        for first in [start, start + block] {
            let group: Vec<u16> = freqs
                .iter()
                .copied()
                .filter(|freq| {
                    let d = *freq as i32 - first;
                    (0..block).contains(&d) || (0..block).contains(&(d - 2 * block))
                })
                .collect();
            let parts = (group.len() + names - 1) / names;
            for part in 0..parts {
                groups.push(group.iter().skip(part).step_by(parts).copied().collect());
            }
        }
        start += 4 * block;
    }
    let half = (groups.len() + 1) / 2;
    let left: Vec<Vec<u16>> = groups[..half].to_vec();
    let right: Vec<Vec<u16>> = groups[half..].to_vec();
    let mut out: Vec<Vec<u16>> = Vec::new();
    for i in 0..half {
        out.push(left[i].clone());
        if i < right.len() {
            out.push(right[i].clone());
        }
    }
    out
}

// ---- scanner-mode plumbing on ScanSource ---------------------------------

impl ScanSource {
    fn node_raw_read(&self) -> Vec<u8> {
        self.nodes[0]
            .serial
            .as_ref()
            .map(|s| s.raw_read())
            .unwrap_or_default()
    }

    fn node_raw_write(&self, data: &[u8]) {
        if let Some(serial) = &self.nodes[0].serial {
            let _ = serial.raw_write(data);
        }
    }

    fn port_name(&self) -> String {
        self.nodes[0]
            .serial
            .as_ref()
            .map(|s| s.port.clone())
            .unwrap_or_default()
    }

    pub fn take_error(&self) -> Option<String> {
        self.st.lock().unwrap().error.take()
    }

    fn set_error(&self, e: String) {
        self.st.lock().unwrap().error = Some(e);
    }

    fn is_scanning_mode(&self) -> bool {
        self.st.lock().unwrap().scanning
    }

    /// C5ScannerSource.wait_node_mode: waits until the module answers as a
    /// node; Err if it does not.
    fn wait_node_mode(&self) -> Result<(), String> {
        for _ in 0..C5_NODE_MODE_ATTEMPTS {
            let _ = self.node_raw_read();
            self.node_raw_write(C5_REVISION_REQUEST);
            std::thread::sleep(Duration::from_secs_f64(C5_NODE_MODE_WAIT_SECS));
            if is_revision_reply(&self.node_raw_read()) {
                return Ok(());
            }
        }
        Err("Unable to return band-scanner module to node mode".to_string())
    }

    /// Puts the module into its scanner mode; Err if it can't be used.
    fn start_scanner(&self) -> Result<(), String> {
        match self.kind {
            SourceKind::Fpvgate => self.fg_start_scanner(),
            SourceKind::Widscan58 => self.ws_start_scanner(),
            _ => Err("not a scanner-mode source".to_string()),
        }
    }

    /// Returns the module to node mode (also if the scanner mode was not started).
    fn end_scanner(&self) -> Result<(), String> {
        match self.kind {
            SourceKind::Fpvgate => self.fg_end_scanner(),
            SourceKind::Widscan58 => self.ws_end_scanner(),
            _ => Ok(()),
        }
    }

    /// C5ScannerSource.open for the scanner-mode sources
    fn open_scanner_source(&self) {
        self.open_seats();
        {
            let mut st = self.st.lock().unwrap();
            st.held = true;
            st.scanning = true;
        }
        if let Err(ex) = self.start_scanner() {
            tracing::info!(
                "Scanner mode not used with module on port '{}': {}",
                self.port_name(),
                ex
            );
            let _ = self.end_scanner();
            let mut st = self.st.lock().unwrap();
            st.scanning = false;
            st.held = false;
        }
        let scanning = self.is_scanning_mode();
        set_mode_check(&self.modes, &self.nodes[0], self.kind, scanning);
    }

    /// GenericC5Source.open: uses the scanner mode of one of the known types if
    /// the module has it (checked once after the module is connected), else
    /// the module is scanned with its seats.
    fn open_generic_c5(&self) {
        self.open_seats();
        let modes = checked_modes(&self.modes, &self.nodes[0]);
        let known: Vec<SourceKind> = [SourceKind::Fpvgate, SourceKind::Widscan58]
            .into_iter()
            .filter(|k| match k {
                SourceKind::Fpvgate => modes.fpvgate == Some(true),
                _ => modes.widscan58 == Some(true),
            })
            .collect();
        let candidates: Vec<SourceKind> = if !known.is_empty() {
            known
        } else {
            [SourceKind::Fpvgate, SourceKind::Widscan58]
                .into_iter()
                .filter(|k| match k {
                    SourceKind::Fpvgate => modes.fpvgate.is_none(),
                    _ => modes.widscan58.is_none(),
                })
                .collect()
        };
        for kind in candidates {
            let child = ScanSource::new(
                self.state.clone(),
                kind,
                self.nodes.clone(),
                self.modes.clone(),
                None,
            );
            child.open();
            if child.is_scanning_mode() {
                *self.mode_source.lock().unwrap() = Some(child);
                return;
            }
        }
    }

    // -- FPVGate -----------------------------------------------------------

    fn fg_command<T>(
        &self,
        cmd: &str,
        check: &mut dyn FnMut(u8, &[u8]) -> Option<T>,
    ) -> Result<T, String> {
        for _ in 0..C5_MAX_ATTEMPTS {
            self.node_raw_write(format!("{}\n", cmd).as_bytes());
            let deadline = Instant::now() + Duration::from_secs_f64(C5_REPLY_TIMEOUT_SECS);
            while Instant::now() < deadline {
                let frames = {
                    let mut st = self.st.lock().unwrap();
                    let incoming = self.node_raw_read();
                    fg_read_frames(&mut st.buffer, &incoming)
                };
                for (frame_type, payload) in frames {
                    if let Some(result) = check(frame_type, &payload) {
                        return Ok(result);
                    }
                }
                std::thread::sleep(Duration::from_secs_f64(FG_READ_SLEEP_SECS));
            }
        }
        Err(format!(
            "No reply from band-scanner module to command '{}'",
            cmd
        ))
    }

    fn fg_start_scanner(&self) -> Result<(), String> {
        self.st.lock().unwrap().buffer.clear();
        self.fg_command("scan on", &mut |frame_type, _| {
            if frame_type == b'R' {
                Some(())
            } else {
                None
            }
        })?;
        let mut text_parts = String::new();
        let status = self.fg_command("status", &mut |frame_type, payload| {
            if frame_type == b'T' {
                text_parts.push_str(&String::from_utf8_lossy(payload));
            }
            fg_parse_status(&text_parts)
        })?;
        if status.mode.as_deref() != Some("fast") || status.max_db <= status.min_db {
            return Err("Band-scanner module does not have a fast scanner mode".to_string());
        }
        self.st.lock().unwrap().fg_status = Some(status.clone());
        if status.node_gain != status.gain {
            // so that the RSSI values are the same
            let cmd = format!("gain {}", status.node_gain);
            self.fg_command(&cmd, &mut |frame_type, _| {
                if frame_type == b'T' {
                    Some(())
                } else {
                    None
                }
            })?;
        }
        Ok(())
    }

    /// (this resets the seats of the module)
    fn fg_end_scanner(&self) -> Result<(), String> {
        let status = self.st.lock().unwrap().fg_status.clone();
        if let Some(status) = status {
            if status.node_gain != status.gain {
                self.node_raw_write(format!("gain {}\n", status.gain).as_bytes());
            }
            self.node_raw_write(format!("pilots {}\n", status.pilots).as_bytes());
            std::thread::sleep(Duration::from_secs_f64(C5_NODE_MODE_WAIT_SECS));
        }
        self.wait_node_mode()
    }

    fn fg_measure(&self, freqs: &[u16]) -> Result<Vec<(u16, i32)>, String> {
        let mut readings: Vec<Vec<f64>> = Vec::new();
        let cmd = format!(
            "pilots {}",
            freqs
                .iter()
                .map(|f| f.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        {
            let mut check = |frame_type: u8, payload: &[u8]| -> Option<()> {
                if frame_type == b'R' {
                    if let Some(record) = fg_parse_record(payload) {
                        if record.len() == freqs.len()
                            && record.iter().zip(freqs.iter()).all(|((f, _), want)| f == want)
                        {
                            readings.push(record.iter().map(|(_, db)| *db).collect());
                        }
                    }
                }
                if readings.len() >= GATE_READINGS {
                    Some(())
                } else {
                    None
                }
            };
            self.fg_command(&cmd, &mut check)?;
        }
        let status = self
            .st
            .lock()
            .unwrap()
            .fg_status
            .clone()
            .ok_or_else(|| "band-scanner module status is not known".to_string())?;
        let mut out: Vec<(u16, i32)> = Vec::new();
        for (idx, freq) in freqs.iter().enumerate() {
            let mut levels: Vec<f64> = readings.iter().map(|r| r[idx]).collect();
            let med = median(&mut levels);
            out.push((*freq, fg_to_rssi(&status, med)));
        }
        Ok(out)
    }

    // -- Widscan58 ---------------------------------------------------------

    fn ws_command(&self, cmd: &str, reply_start: &str) -> Result<String, String> {
        let mut error_str = String::new();
        for _ in 0..C5_MAX_ATTEMPTS {
            self.node_raw_write(format!("{}\n", cmd).as_bytes());
            error_str = "no reply".to_string();
            let deadline = Instant::now() + Duration::from_secs_f64(C5_REPLY_TIMEOUT_SECS);
            while Instant::now() < deadline && error_str == "no reply" {
                let lines = {
                    let mut st = self.st.lock().unwrap();
                    let incoming = self.node_raw_read();
                    ws_read_items(&mut st.buffer, &incoming).0
                };
                for line in lines {
                    if line.starts_with(reply_start) {
                        return Ok(line);
                    }
                    if line.starts_with("ERR") {
                        error_str = line;
                    }
                }
                std::thread::sleep(Duration::from_secs_f64(WS_READ_SLEEP_SECS));
            }
        }
        Err(format!(
            "Band-scanner module command '{}' failed: {}",
            cmd, error_str
        ))
    }

    fn ws_start_scanner(&self) -> Result<(), String> {
        self.st.lock().unwrap().buffer.clear();
        let node_config = {
            let reply = self.ws_command("CONFIG?", "CONFIG ")?;
            ws_read_json("CONFIG?", &reply)?
        };
        self.ws_command("PROTOCOL MONITOR", "OK")?;
        let monitor_status = {
            let reply = self.ws_command("STATUS?", "STATUS ")?;
            ws_read_json("STATUS?", &reply)?
        };
        self.st.lock().unwrap().ws_monitor = Some(monitor_status);
        let mut cmds = ws_receiver_commands(&node_config);
        cmds.push("METRICS RSSI".to_string());
        cmds.push("SPEC 0 256 40000000 MAX".to_string());
        cmds.push("MODE GROUP".to_string());
        cmds.push(format!("THROTTLE {}", C5_ROTATION_HZ));
        cmds.push("SCAN START".to_string());
        for cmd in cmds {
            self.ws_command(&cmd, "OK")?;
        }
        Ok(())
    }

    /// Puts back the monitor-mode settings (for other programs using the
    /// module), then the node mode.
    fn ws_end_scanner(&self) -> Result<(), String> {
        let status = self.st.lock().unwrap().ws_monitor.clone();
        let Some(status) = status else {
            self.node_raw_write(b"PROTOCOL RH\n");
            std::thread::sleep(Duration::from_secs_f64(C5_NODE_MODE_WAIT_SECS));
            return self.wait_node_mode();
        };
        let mut cmds = vec!["CHANNELS DEFAULT".to_string()];
        cmds.extend(ws_receiver_commands(&status));
        if let Some(mode) = status.get("mode").filter(|v| !v.is_null()) {
            cmds.push(format!("MODE {}", mode));
        }
        if status.get("spec_every").is_some() {
            let detector = if status
                .get("spec_detector")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                != 0
            {
                "MAX"
            } else {
                "MEAN"
            };
            cmds.push(format!(
                "SPEC {} {} {} {}",
                status.get("spec_every").cloned().unwrap_or(Value::Null),
                status.get("spec_bins").cloned().unwrap_or(Value::Null),
                status.get("spec_span_hz").cloned().unwrap_or(Value::Null),
                detector
            ));
        }
        if let Some(throttle) = status.get("throttle_hz").filter(|v| !v.is_null()) {
            cmds.push(format!("THROTTLE {}", throttle));
        }
        let mut result: Result<(), String> = Ok(());
        for cmd in cmds {
            if let Err(e) = self.ws_command(&cmd, "OK") {
                result = Err(e);
                break;
            }
        }
        let restore = self.ws_command("PROTOCOL RH", "OK").map(|_| ());
        if restore.is_err() {
            return restore;
        }
        result
    }

    fn ws_measure(&self, freqs: &[u16]) -> Result<Vec<(u16, i32)>, String> {
        let names = C5_CHANNEL_NAMES.as_bytes();
        let cmd_str = format!(
            "CHANNELS {}",
            freqs
                .iter()
                .enumerate()
                .map(|(i, f)| format!("{}={}", names[i] as char, f))
                .collect::<Vec<_>>()
                .join(" ")
        );
        for _ in 0..C5_MAX_ATTEMPTS {
            self.ws_command(&cmd_str, "OK")?;
            let mut readings: Vec<Vec<i32>> = Vec::new();
            let deadline = Instant::now() + Duration::from_secs_f64(C5_REPLY_TIMEOUT_SECS);
            while Instant::now() < deadline {
                let frames = {
                    let mut st = self.st.lock().unwrap();
                    let incoming = self.node_raw_read();
                    ws_read_items(&mut st.buffer, &incoming).1
                };
                for (frame_type, payload) in frames {
                    if frame_type == C5_FRAME_LEVELS {
                        if let Some(values) = ws_parse_levels(&payload, freqs) {
                            readings.push(values);
                        }
                    }
                }
                if readings.len() >= C5_READINGS {
                    let mut out: Vec<(u16, i32)> = Vec::new();
                    for (idx, freq) in freqs.iter().enumerate() {
                        let sum: i32 = readings.iter().map(|r| r[idx]).sum();
                        let mean = (sum as f64 / readings.len() as f64).round() as i32;
                        out.push((*freq, mean));
                    }
                    return Ok(out);
                }
                std::thread::sleep(Duration::from_secs_f64(WS_READ_SLEEP_SECS));
            }
        }
        Err("No data from band-scanner module".to_string())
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

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn fpvgate_crc16_and_crc32_reference_vectors() {
        assert_eq!(fg_crc16(b"123456789"), 0x906e);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn fpvgate_frames_are_found_validated_and_reassembled() {
        // a record with two levels: 5658 MHz -55.0 dB, 5695 MHz -60.5 dB
        let frame = hex(
            "a55a5228000000020000000000000000000000000084ea00001a160000000000000000\
             5ee800003f16000000009c13",
        );
        let mut buf = vec![0x00, 0x01]; // garbage before the frame
        let frames = fg_read_frames(&mut buf, &frame);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, b'R');
        assert_eq!(
            fg_parse_record(&frames[0].1),
            Some(vec![(5658, -55.0), (5695, -60.5)])
        );
        assert!(buf.is_empty(), "nothing is kept after the frame");

        // a corrupted crc is not a frame
        let mut bad = frame.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        assert!(fg_read_frames(&mut Vec::new(), &bad).is_empty());

        // a frame split across reads is reassembled
        let mut split = Vec::new();
        assert!(fg_read_frames(&mut split, &frame[..10]).is_empty());
        let frames = fg_read_frames(&mut split, &frame[10..]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, b'R');

        // an incomplete record is not parsed
        assert!(fg_parse_record(&frame[7..20]).is_none());
    }

    #[test]
    fn fpvgate_status_text_is_parsed() {
        let text = "pilots 5658,5695\ngain 30  something\nscanmode fast\n\
                    node idle: ERR_FREQ 0 MHz gain 30  map -80.0..-20.0 dB  uart\n";
        let st = fg_parse_status(text).expect("status");
        assert_eq!(st.pilots, "5658,5695");
        assert_eq!(st.gain, 30);
        assert_eq!(st.mode.as_deref(), Some("fast"));
        assert_eq!(st.node_gain, 30);
        assert_eq!(st.min_db, -80.0);
        assert_eq!(st.max_db, -20.0);
        // incomplete text is not a status yet
        assert!(fg_parse_status("pilots 5658\ngain 30 x\n").is_none());
        // a status without a scan mode line has no mode
        let slow = fg_parse_status(
            "pilots 1\ngain 25 y\nnode x gain 25  map -90.0..-30.0 dB\n",
        )
        .expect("status");
        assert!(slow.mode.is_none());
        assert_eq!(slow.node_gain, 25);
    }

    #[test]
    fn fpvgate_levels_convert_to_rssi() {
        let st = FgStatus {
            pilots: String::new(),
            gain: 25,
            mode: Some("fast".to_string()),
            node_gain: 25,
            min_db: -80.0,
            max_db: -20.0,
        };
        assert_eq!(fg_to_rssi(&st, -80.0), 1);
        assert_eq!(fg_to_rssi(&st, -20.0), 254);
        assert_eq!(fg_to_rssi(&st, -50.0), 128); // 511.5 + 0.5 = 512; 512 // 4
        assert_eq!(fg_to_rssi(&st, -200.0), 1); // clamped
    }

    #[test]
    fn widscan_items_split_lines_and_frames() {
        // a levels frame: tuned 5800 MHz, channel 1 = 90, channel 0 = 120
        let frame = hex(
            "a5520600280000000000000000004080580000000000000000000000000000000000\
             0000000201005a0000007800ef48e5f2",
        );
        let mut buf = Vec::new();
        let (lines, frames) = ws_read_items(&mut buf, b"OK now\r\nSCAN ");
        assert_eq!(lines, vec!["OK now".to_string()]);
        assert!(frames.is_empty());

        let incoming = [frame.clone(), b"START\n".to_vec()].concat();
        let (lines, frames) = ws_read_items(&mut buf, &incoming);
        assert_eq!(lines, vec!["START".to_string()]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, C5_FRAME_LEVELS);
        let values = ws_parse_levels(&frames[0].1, &[5790, 5810]).expect("levels");
        assert_eq!(values, vec![120, 90]);
        // a frame for other frequencies is not taken
        assert!(ws_parse_levels(&frames[0].1, &[5658, 5695]).is_none());
    }

    #[test]
    fn widscan_groups_cover_the_frequencies_and_are_far_apart() {
        for bands in ["L", "R", "LR"] {
            let freqs: Vec<u16> = c5_scan_frequencies()
                .into_iter()
                .filter(|f| view_bands(*f).chars().any(|c| bands.contains(c)))
                .collect();
            let groups = ws_groups(&freqs);
            let mut flat: Vec<u16> = groups.iter().flatten().copied().collect();
            flat.sort_unstable();
            assert_eq!(flat, freqs, "every frequency is in exactly one group");
            for i in 0..groups.len() {
                let group = &groups[i];
                let next = &groups[(i + 1) % groups.len()];
                assert!(group.len() <= 8, "group too large: {:?}", group);
                assert!(
                    group[group.len() - 1] - group[0] <= 40,
                    "group spans too much: {:?}",
                    group
                );
                assert!(
                    (next[0] as i32 - group[0] as i32).abs() > 60,
                    "groups {:?} and {:?} are too close",
                    group,
                    next
                );
            }
        }
    }

    #[test]
    fn widscan_receiver_commands_follow_the_config() {
        let hardware = ws_receiver_commands(&json!({"gain_mode": "HARDWARE", "gain": 30, "nfft": 256}));
        assert_eq!(hardware, vec!["GAIN HARDWARE".to_string(), "FFT 256".to_string()]);
        let manual = ws_receiver_commands(&json!({"gain_mode": "MANUAL", "gain": 30, "nfft": 0}));
        assert_eq!(manual, vec!["GAIN MANUAL 30".to_string()]);
        assert!(ws_receiver_commands(&json!({})).is_empty());
    }

    #[test]
    fn widscan_json_replies() {
        let cfg = ws_read_json("CONFIG?", "CONFIG {\"gain_mode\": \"MANUAL\", \"gain\": 30}").expect("json");
        assert_eq!(cfg["gain"], 30);
        assert!(ws_read_json("CONFIG?", "CONFIG no-json").is_err());
    }

    #[test]
    fn revision_reply_validation() {
        assert!(is_revision_reply(&[0x25, 0x24, 0x49]));
        assert!(!is_revision_reply(&[0x00, 0x00, 0x00]));
        assert!(!is_revision_reply(&[0x25, 0x24]));
        assert!(!is_revision_reply(&[0x25, 0x24, 0x48]));
    }

    #[test]
    fn median_matches_statistics() {
        assert_eq!(median(&mut vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&mut vec![4.0, 1.0, 2.0, 3.0]), 2.5);
    }

    #[test]
    fn mode_checks_are_cached_per_port_and_reopen() {
        let modes: ModeCache = Arc::new(Mutex::new(HashMap::new()));
        // no serial node -> nothing checked, nothing recorded
        let mock_node = ScanNode { index: 0, serial: None, frequency: 0 };
        assert_eq!(checked_modes(&modes, &mock_node), ModeCheck::default());
        set_mode_check(&modes, &mock_node, SourceKind::Fpvgate, true);
        assert!(modes.lock().unwrap().is_empty());
    }
}
