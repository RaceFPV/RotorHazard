//! Node firmware-update flow (/updatenodes): ESP32 firmware packages flashed
//! via esptool and the S32_BPill file checks — server.py's firmware-update
//! handlers, util/esp32_fwupd.py and util/esp32flasher.py.

use crate::serial_ports;
use crate::state::SharedState;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub const FWUPD_TYPE_S32BPILL: &str = "S32_BPill";
pub const FWUPD_TYPE_ESP32: &str = "ESP32";
pub const NODE_FW_PATHNAME: &str = "firmware/RH_S32_BPill_node.bin";
/// for the port selected for node firmware update
pub const FWUPD_PORT_WAIT_SECS: f64 = 2.0;
/// after a failed connection to a port that may be an ESP32
const ESP32_PORT_WAIT_SECS: f64 = 3.0;
/// default S32_BPill firmware URL used by "dev" server versions (stm32loader.py)
const DEF_BINSRC_STR: &str = "http://www.rotorhazard.com/fw/dev/current/RH_S32_BPill_node.bin";

// ---- esp32flasher.py constants ----

/// first esptool version with ESP32-C5 support
pub const ESPTOOL_MIN_VERSION: &str = "4.8.1";
pub const ESPTOOL_REQ_STR: &str = "esptool>=4.8.1";
const MAX_PACKAGE_SIZE: usize = 8_000_000;
const MANIFEST_NAME: &str = "manifest.json";
/// .bin file of at most this size selects an erase of an ESP32 node
const ERASE_SRC_MAX_SIZE: usize = 1;
/// esptool runs, while it fails before writing to flash
const ESPTOOL_ATTEMPTS: u32 = 3;
const ESPTOOL_RETRY_DELAY_SECS: f64 = 1.0;
const ESPTOOL_WRITE_PREFIXES: [&str; 2] = ["Writing at", "Wrote "];
const ESPTOOL_CONNECTED_PREFIXES: [&str; 3] = ["Connected to", "Chip is", "Detecting chip type"];
const ESPTOOL_PART_START_PREFIXES: [&str; 2] = ["Writing '", "Compressed "];
/// write progress shown about every this many percent
const ESPTOOL_PROGRESS_STEP_PCT: f64 = 25.0;
/// time to wait for a missing serial port to appear
const PORT_WAIT_SECS: f64 = 5.0;
/// baud rate of Widscan58 text commands on its UART pins
const FW_TEXT_BAUD: u32 = 921600;
const FW_TEXT_MONITOR_CMD: (&[u8], &[u8]) = (b"PROTOCOL MONITOR\n", b"OK\n");
const FW_TEXT_BOOTLOADER_CMD: (&[u8], &[u8]) = (b"BOOTLOADER\n", b"OK BOOTLOADER\n");
const FW_TEXT_PROTOCOL_CMD: (&[u8], &[u8]) = (b"PROTOCOL?\n", b"PROTOCOL ");
const FW_TEXT_REPLY_SECS: f64 = 1.0;
/// time to wait for the node firmware to answer after a reset
const FW_START_WAIT_SECS: f64 = 6.0;
const FW_START_QUERY_SECS: f64 = 0.5;
const ROM_BAUD: u32 = 115200;
const ROM_OUTPUT_MARKER: &[u8] = b"ESP-ROM:";
const ROM_OUTPUT_WAIT_SECS: f64 = 2.0;
/// time for the chip to restart into ROM download mode
const BOOTLOADER_START_SECS: f64 = 0.5;
const DOWNLOAD_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:87.0) Gecko/20100101 Firefox/87.0";

/// firmware packages for ESP32 nodes, by node processor-type prefix
const NODE_ESP32_FW_PATHNAMES: [(&str, &str); 1] = [("Widscan58", "firmware/widscan58_esp32c5.zip")];
/// FPVGate C5MK release package: .zip file with these parts (no manifest)
const FPVGATE_PARTS: [(&str, u32); 4] = [
    ("bootloader.bin", 0x2000),
    ("partitions.bin", 0x8000),
    ("ota_data_initial.bin", 0xf000),
    ("firmware.bin", 0x20000),
];
const FPVGATE_APP_PART_NAME: &str = "firmware.bin";
const FPVGATE_SUMS_NAME: &str = "SHA256SUMS";
const ESP_IMAGE_MAGIC: u8 = 0xE9;
/// after image header and first segment header
const ESP_APP_DESC_OFFSET: usize = 32;
const ESP_APP_DESC_MAGIC: u32 = 0xABCD5432;

// ---- fw file text markers (RHInterface.py) ----

pub const FW_TEXT_BLOCK_SIZE: usize = 16;
pub const FW_VERSION_PREFIXSTR: &str = "FIRMWARE_VERSION: ";
pub const FW_BUILDDATE_PREFIXSTR: &str = "FIRMWARE_BUILDDATE: ";
pub const FW_BUILDTIME_PREFIXSTR: &str = "FIRMWARE_BUILDTIME: ";
pub const FW_PROCTYPE_PREFIXSTR: &str = "FIRMWARE_PROCTYPE: ";

// ---- selection state (server.py FwupdSelection + interface fwupd serial) ----

/// The node board selected for firmware update.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FwupdSelection {
    pub port: String,
    #[serde(rename = "type")]
    pub fw_type: String,
    pub version: Option<String>,
    pub proctype: Option<String>,
}

/// Firmware-update state kept on the server (Python: interface.fwupd_serial_obj
/// + the FwupdSelection global).
#[derive(Default)]
pub struct FwupdState {
    /// serial port selected for node firmware update
    pub port: Option<String>,
    /// the node board selected for firmware update, if any
    pub selection: Option<FwupdSelection>,
}

/// returns the node board selected for firmware update if its port is the
/// current update port, else None (getFwupdSelection)
pub fn selection(state: &SharedState) -> Option<FwupdSelection> {
    let fw = state.fwupd.lock().unwrap();
    fw.selection
        .clone()
        .filter(|s| fw.port.as_deref() == Some(s.port.as_str()))
}

/// sets the node board selected for firmware update (setFwupdSelection)
pub fn set_selection(
    state: &SharedState,
    port: &str,
    fw_type: &str,
    version: Option<&str>,
    proctype: Option<&str>,
) {
    state.fwupd.lock().unwrap().selection = Some(FwupdSelection {
        port: port.to_string(),
        fw_type: fw_type.to_string(),
        version: version.filter(|v| !v.is_empty()).map(|v| v.to_string()),
        proctype: proctype.filter(|v| !v.is_empty()).map(|v| v.to_string()),
    });
}

/// clears the node board selected for firmware update (clearFwupdSelection);
/// the caller is the serial-ports-change flow (not ported yet)
#[allow(dead_code)]
pub fn clear_selection(state: &SharedState) {
    state.fwupd.lock().unwrap().selection = None;
}

/// sets the serial port for node firmware update
/// (interface.set_fwupd_serial_obj / set_mock_fwupd_serial_obj)
pub fn set_port(state: &SharedState, port: Option<&str>) {
    state.fwupd.lock().unwrap().port = port.map(|p| p.to_string());
}

/// the serial port for node firmware update (interface.get_fwupd_serial_name)
pub fn port_name(state: &SharedState) -> Option<String> {
    state.fwupd.lock().unwrap().port.clone()
}

/// the serial port for node firmware update, or None if none is set or the
/// port is not present (getFwupdPortStr)
pub fn fwupd_port_str(state: &SharedState) -> Option<String> {
    let port = port_name(state)?;
    if !serial_ports::port_present(&port, FWUPD_PORT_WAIT_SECS) {
        return None;
    }
    Some(port)
}

// ---- node classification ----

/// returns True if the given node is an ESP32 node that is flash-updated via
/// esptool (RHInterface.is_esp32_fw_node)
pub fn is_esp32_fw_node(node: &crate::serial::SerialNode) -> bool {
    crate::scanner::is_esp32_proctype(&node.firmware_proctype)
        || serial_ports::is_espressif_usb_port(&node.port, 0.0)
}

/// returns the type of node board for firmware update (ESP32 or S32_BPill)
/// that the given node is on (getFwupdTypeForNode)
pub fn fwupd_type_for_node(node: &crate::serial::SerialNode) -> Option<&'static str> {
    if node.firmware_proctype.to_uppercase().starts_with("STM32") {
        return Some(FWUPD_TYPE_S32BPILL);
    }
    if is_esp32_fw_node(node) {
        return Some(FWUPD_TYPE_ESP32);
    }
    None
}

/// returns True if the host is a Raspberry Pi (RHUtils.is_sys_raspberry_pi)
pub fn is_raspberry_pi() -> bool {
    for path in ["/proc/device-tree/model", "/sys/firmware/devicetree/base/model"] {
        if let Ok(data) = std::fs::read(path) {
            let text = String::from_utf8_lossy(&data).to_lowercase();
            if text.contains("raspberry pi") {
                return true;
            }
        }
    }
    false
}

/// returns True if an ESP32 module is assumed on the given serial port: an
/// on-board UART (such as /dev/serial0) on a Raspberry Pi that is not an
/// S32_BPill board (Esp32Fwupd.is_assumed_port)
pub fn is_assumed_port(port: &str) -> bool {
    serial_ports::is_host_uart_port(port) && is_raspberry_pi()
}

/// returns True if an ESP32 module (without timer firmware) is found or
/// assumed on the given serial port (Esp32Fwupd.is_module_port)
pub fn is_module_port(port: &str) -> bool {
    if is_assumed_port(port) {
        return true;
    }
    if serial_ports::is_host_uart_port(port) {
        return has_esp32_rom_output(port, ROM_OUTPUT_WAIT_SECS);
    }
    serial_ports::is_espressif_usb_port(port, ESP32_PORT_WAIT_SECS)
}

/// returns the pathname of the firmware package for the ESP32 node selected
/// for update (or connected node with the given processor type if none
/// selected), or None if not an ESP32 node (Esp32Fwupd.default_fw_pathname)
pub fn default_fw_pathname(
    fwupd_sel: Option<&FwupdSelection>,
    cur_proctype: Option<&str>,
    esp32_flag: bool,
) -> Option<&'static str> {
    if let Some(sel) = fwupd_sel {
        if sel.fw_type == FWUPD_TYPE_ESP32 {
            return Some(NODE_ESP32_FW_PATHNAMES[0].1);
        }
        return None;
    }
    if cur_proctype.is_some() || esp32_flag {
        if let Some(typ) = cur_proctype {
            for (prefix, path) in NODE_ESP32_FW_PATHNAMES {
                if typ.starts_with(prefix) {
                    return Some(path);
                }
            }
        }
        let is_esp32 = cur_proctype
            .map(crate::scanner::is_esp32_proctype)
            .unwrap_or(false);
        if esp32_flag || is_esp32 {
            return Some(NODE_ESP32_FW_PATHNAMES[0].1);
        }
    }
    None
}

/// (firmware version, processor type) of the node board selected for update
/// (getFwupdCurrentVersionType)
pub fn current_version_type(state: &SharedState) -> (Option<String>, Option<String>) {
    if let Some(sel) = selection(state) {
        return (sel.version, sel.proctype);
    }
    let hw = state.hardware.lock().unwrap();
    match hw.as_ref().and_then(|h| h.nodes.first()) {
        Some(node) => (
            Some(node.firmware_version.clone()).filter(|v| !v.is_empty()),
            Some(node.firmware_proctype.clone()).filter(|v| !v.is_empty()),
        ),
        None => (None, None),
    }
}

/// returns True if the node board selected for firmware update is an ESP32
/// module (Esp32Fwupd.is_board_selected)
pub fn is_board_selected(state: &SharedState) -> bool {
    if let Some(sel) = selection(state) {
        if sel.fw_type == FWUPD_TYPE_ESP32 {
            return true;
        }
    }
    let current_proctype = current_version_type(state).1;
    if let Some(p) = current_proctype.as_deref() {
        if crate::scanner::is_esp32_proctype(p) {
            return true;
        }
    }
    match fwupd_port_str(state) {
        Some(port) => serial_ports::is_espressif_usb_port(&port, 0.0),
        None => false,
    }
}

/// message for a serial port that the server process lacks permission to open
/// (getPortAccessDeniedMsg)
pub fn port_access_denied_msg(port: &str) -> Option<String> {
    match serial_ports::port_access_denied_info(port)? {
        serial_ports::AccessDenied::Denied => {
            Some(format!("Permission denied for serial port {}", port))
        }
        serial_ports::AccessDenied::AddToGroup { user, group } => Some(format!(
            "Permission denied for serial port {}; add the server user ({}) to the '{}' group (for example: sudo usermod -aG {} {}), then log out and back in and restart the server",
            port, user, group, group, user
        )),
    }
}

// ---- firmware package sources ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FwError {
    /// a firmware file was not found (selects the manifest .zip fallback)
    NotFound(String),
    Other(String),
}

impl FwError {
    fn other(msg: impl Into<String>) -> Self {
        FwError::Other(msg.into())
    }
}

impl std::fmt::Display for FwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FwError::NotFound(m) | FwError::Other(m) => write!(f, "{}", m),
        }
    }
}

fn is_url(src: &str) -> bool {
    src.starts_with("http://") || src.starts_with("https://")
}

/// returns True if given source string names a manifest .json file
pub fn is_manifest_src(src: &str) -> bool {
    let s = src.trim().to_ascii_lowercase();
    !s.is_empty() && s.ends_with(".json")
}

/// returns True if given source string names a firmware package (.zip or
/// manifest .json file)
pub fn is_fw_package_src(src: &str) -> bool {
    let s = src.trim().to_ascii_lowercase();
    !s.is_empty() && (s.ends_with(".zip") || is_manifest_src(src))
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// reads given source (URL or local file) to bytes
pub fn load_package_data(src: &str, allow_empty: bool) -> Result<Vec<u8>, FwError> {
    let src = src.trim();
    let data: Vec<u8> = if is_url(src) {
        let response = ureq::get(src)
            .header("User-Agent", DOWNLOAD_UA)
            .config()
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .call();
        match response {
            Ok(resp) => {
                let mut body = Vec::new();
                resp.into_body()
                    .into_reader()
                    .take((MAX_PACKAGE_SIZE + 1) as u64)
                    .read_to_end(&mut body)
                    .map_err(|e| FwError::other(format!("Error reading file data: {}", e)))?;
                body
            }
            Err(ureq::Error::StatusCode(404)) => {
                return Err(FwError::NotFound(format!("File not found: {}", src)));
            }
            Err(e) => {
                return Err(FwError::other(format!(
                    "Error reading file data, HTTP status code: {}",
                    e
                )));
            }
        }
    } else {
        match std::fs::File::open(src) {
            Ok(file) => {
                let mut buf = Vec::new();
                file.take((MAX_PACKAGE_SIZE + 1) as u64)
                    .read_to_end(&mut buf)
                    .map_err(|e| FwError::other(format!("Error reading file data: {}", e)))?;
                buf
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(FwError::NotFound(format!("File not found: {}", src)));
            }
            Err(e) => {
                return Err(FwError::other(format!("Error reading file data: {}", e)));
            }
        }
    };
    if data.is_empty() && !allow_empty {
        return Err(FwError::other("File data size is zero"));
    }
    if data.len() > MAX_PACKAGE_SIZE {
        return Err(FwError::other("File data size too large"));
    }
    Ok(data)
}

/// returns True if given source is a .bin file of at most one byte (such as
/// 'empty.bin'), which selects an erase of the flash memory of an ESP32 node
pub fn is_erase_src(src: &str) -> bool {
    if !src.trim().to_ascii_lowercase().ends_with(".bin") {
        return false;
    }
    match load_package_data(src, true) {
        Ok(data) => data.len() <= ERASE_SRC_MAX_SIZE,
        Err(_) => false,
    }
}

/// firmware package: .zip file with 'manifest.json' (ESP Web Tools format) and
/// the parts it lists, or manifest .json file with the parts at paths relative
/// to it, or FPVGate C5MK release package
#[derive(Clone, Debug, Default)]
pub struct FwPackage {
    pub name: String,
    pub version: String,
    pub date: String,
    pub chip_family: String,
    /// list of (offset, path, data)
    pub parts: Vec<(u32, String, Vec<u8>)>,
    /// .zip file used when manifest files were not found
    pub fallback_src: Option<String>,
    /// FPVGate C5MK board name, if an FPVGate package
    pub board_name: Option<String>,
}

impl FwPackage {
    pub fn chip_arg(&self) -> String {
        self.chip_family.to_lowercase().replace('-', "")
    }
    pub fn total_size(&self) -> usize {
        self.parts.iter().map(|p| p.2.len()).sum()
    }
    pub fn summary_str(&self) -> String {
        format!(
            "{} {}{}, {}",
            self.name,
            self.version,
            if self.date.is_empty() {
                String::new()
            } else {
                format!(" ({})", self.date)
            },
            self.chip_family
        )
    }
}

fn desc_str(data: &[u8]) -> String {
    let end = data.iter().position(|&c| c == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).trim().to_string()
}

/// returns (chip_family, project_name, version, date_time) from given ESP-IDF
/// application image
pub fn parse_app_image(data: &[u8]) -> Result<(String, String, String, String), String> {
    if data.len() < ESP_APP_DESC_OFFSET + 256 || data[0] != ESP_IMAGE_MAGIC {
        return Err("Firmware file is not an ESP32 application image".to_string());
    }
    let chip_id = u16::from_le_bytes([data[12], data[13]]);
    let chip_family = match chip_id {
        23 => "ESP32-C5",
        _ => return Err(format!("Unsupported chip id in firmware file: {}", chip_id)),
    };
    let desc = &data[ESP_APP_DESC_OFFSET..ESP_APP_DESC_OFFSET + 256];
    let magic = u32::from_le_bytes([desc[0], desc[1], desc[2], desc[3]]);
    if magic != ESP_APP_DESC_MAGIC {
        return Err("No application description found in firmware file".to_string());
    }
    let version = desc_str(&desc[16..48]);
    let project_name = desc_str(&desc[48..80]);
    let date_time = format!("{} {}", desc_str(&desc[96..112]), desc_str(&desc[80..96]))
        .trim()
        .to_string();
    Ok((chip_family.to_string(), project_name, version, date_time))
}

fn value_str(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// checks manifest build and parts (read via given function), returns FwPackage
fn parse_manifest(
    manifest: &Value,
    read_part: &mut dyn FnMut(&str) -> Result<Vec<u8>, FwError>,
    chip_family: Option<&str>,
) -> Result<FwPackage, FwError> {
    if !manifest.is_object() {
        return Err(FwError::other(format!("Invalid '{}' data", MANIFEST_NAME)));
    }
    let builds_all: Vec<Value> = manifest
        .get("builds")
        .and_then(|b| b.as_array())
        .cloned()
        .unwrap_or_default();
    let builds: Vec<&Value> = builds_all
        .iter()
        .filter(|b| match chip_family {
            Some(cf) => b
                .get("chipFamily")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case(cf))
                .unwrap_or(false),
            None => true,
        })
        .collect();
    if builds.is_empty() {
        return Err(FwError::other(format!(
            "No matching build found in '{}'",
            MANIFEST_NAME
        )));
    }
    let build = builds[0];
    let build_chip = build
        .get("chipFamily")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !build_chip.to_uppercase().starts_with("ESP32") {
        return Err(FwError::other(format!(
            "Unsupported chip family: '{}'",
            build_chip
        )));
    }
    let mut parts: Vec<(u32, String, Vec<u8>)> = Vec::new();
    let mut total_size = 0usize;
    for part in build
        .get("parts")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let path = part.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let offset = part.get("offset").and_then(|v| v.as_i64());
        let (true, Some(offset)) = (!path.is_empty(), offset.filter(|o| *o >= 0)) else {
            return Err(FwError::other(format!(
                "Invalid part entry in '{}'",
                MANIFEST_NAME
            )));
        };
        let part_data = read_part(path)?;
        total_size += part_data.len();
        if total_size > MAX_PACKAGE_SIZE {
            return Err(FwError::other("Firmware data size too large"));
        }
        if let Some(size) = part.get("size").and_then(|v| v.as_u64()) {
            if size as usize != part_data.len() {
                return Err(FwError::other(format!(
                    "Size mismatch for part file '{}'",
                    path
                )));
            }
        }
        if let Some(sha) = part.get("sha256").and_then(|v| v.as_str()) {
            if !sha256_hex(&part_data).eq_ignore_ascii_case(sha) {
                return Err(FwError::other(format!(
                    "SHA-256 mismatch for part file '{}'",
                    path
                )));
            }
        }
        parts.push((offset as u32, path.to_string(), part_data));
    }
    if parts.is_empty() {
        return Err(FwError::other(format!(
            "No parts listed for build in '{}'",
            MANIFEST_NAME
        )));
    }
    Ok(FwPackage {
        name: value_str(manifest.get("name")),
        version: value_str(manifest.get("version")),
        date: value_str(manifest.get("date")),
        chip_family: build_chip,
        parts,
        fallback_src: None,
        board_name: None,
    })
}

fn load_manifest_json(data: &[u8]) -> Result<Value, FwError> {
    serde_json::from_slice(data)
        .map_err(|_| FwError::other(format!("Invalid '{}' data", MANIFEST_NAME)))
}

/// parses FPVGate C5MK release package (.zip without manifest), checks parts
/// against its SHA256SUMS file
fn parse_fpvgate_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    chip_family: Option<&str>,
) -> Result<FwPackage, FwError> {
    let names: Vec<String> = zip.file_names().map(|s| s.to_string()).collect();
    let mut sums: HashMap<String, String> = HashMap::new();
    if names.iter().any(|n| n == FPVGATE_SUMS_NAME) {
        let mut text = String::new();
        let mut f = zip
            .by_name(FPVGATE_SUMS_NAME)
            .map_err(|_| FwError::other("Unable to read SHA256SUMS"))?;
        let mut raw = Vec::new();
        f.read_to_end(&mut raw)
            .map_err(|e| FwError::other(format!("Unable to read SHA256SUMS: {}", e)))?;
        text.push_str(&String::from_utf8_lossy(&raw));
        text = text.trim_start_matches('\u{feff}').to_string();
        for line in text.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() == 2 {
                sums.insert(
                    fields[1].trim_start_matches('*').to_string(),
                    fields[0].to_ascii_lowercase(),
                );
            }
        }
    }
    let mut parts: Vec<(u32, String, Vec<u8>)> = Vec::new();
    for (path, offset) in FPVGATE_PARTS {
        if !names.iter().any(|n| n == path) {
            return Err(FwError::other(format!(
                "Part file '{}' not found in .zip file",
                path
            )));
        }
        let mut f = zip
            .by_name(path)
            .map_err(|_| FwError::other(format!("Part file '{}' not found in .zip file", path)))?;
        let mut part_data = Vec::new();
        f.read_to_end(&mut part_data)
            .map_err(|e| FwError::other(format!("Error reading part file '{}': {}", path, e)))?;
        if !sums.is_empty() && sums.get(path).map(|s| s.as_str()) != Some(sha256_hex(&part_data).as_str()) {
            return Err(FwError::other(format!(
                "SHA-256 mismatch for part file '{}'",
                path
            )));
        }
        parts.push((offset, path.to_string(), part_data));
    }
    let app_data = &parts.last().unwrap().2;
    let (build_chip, project_name, version, date_time) = parse_app_image(app_data).map_err(FwError::other)?;
    if let Some(cf) = chip_family {
        if !build_chip.eq_ignore_ascii_case(cf) {
            return Err(FwError::other("No matching build found in .zip file"));
        }
    }
    let mut package = FwPackage {
        name: project_name,
        version: version.clone(),
        date: date_time,
        chip_family: build_chip,
        parts,
        fallback_src: None,
        board_name: None,
    };
    if let Some((_, board_str)) = version.rsplit_once('+') {
        if crate::scanner::fpvgate_board_name(board_str).is_some() {
            package.board_name = Some(board_str.to_string());
        }
    }
    Ok(package)
}

/// parses firmware package (.zip) data, checks part sizes and sha256 values,
/// returns FwPackage
pub fn parse_package(data: &[u8], chip_family: Option<&str>) -> Result<FwPackage, FwError> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(data))
        .map_err(|_| FwError::other("File is not a valid .zip file"))?;
    let manifest_bytes: Option<Vec<u8>> = match zip.by_name(MANIFEST_NAME) {
        Ok(mut f) => {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)
                .map_err(|e| FwError::other(format!("Error reading '{}': {}", MANIFEST_NAME, e)))?;
            Some(buf)
        }
        Err(_) => None,
    };
    match manifest_bytes {
        Some(bytes) => {
            let manifest = load_manifest_json(&bytes)?;
            let mut read_part = |path: &str| -> Result<Vec<u8>, FwError> {
                let mut f = zip.by_name(path).map_err(|_| {
                    FwError::other(format!("Part file '{}' not found in .zip file", path))
                })?;
                let mut buf = Vec::new();
                f.read_to_end(&mut buf)
                    .map_err(|e| FwError::other(format!("Error reading part file '{}': {}", path, e)))?;
                Ok(buf)
            };
            parse_manifest(&manifest, &mut read_part, chip_family)
        }
        None => {
            let has_app = zip.file_names().any(|n| n == FPVGATE_APP_PART_NAME);
            if has_app {
                parse_fpvgate_zip(&mut zip, chip_family)
            } else {
                Err(FwError::other(format!(
                    "No '{}' found in .zip file",
                    MANIFEST_NAME
                )))
            }
        }
    }
}

/// returns the source (URL or local file) for a part path given in the
/// manifest at the given source
pub fn manifest_part_src(manifest_src: &str, path: &str) -> String {
    if is_url(path) {
        return path.to_string();
    }
    let p = path.replace('\\', "/");
    if is_url(manifest_src) {
        // urljoin for the two cases that occur: a path relative to the
        // manifest's directory, or an absolute path on the same host
        let scheme_end = manifest_src.find("://").map(|i| i + 3).unwrap_or(0);
        let after_scheme = &manifest_src[scheme_end..];
        if p.starts_with('/') {
            let host_end = after_scheme.find('/').unwrap_or(after_scheme.len());
            return format!("{}{}{}", &manifest_src[..scheme_end], &after_scheme[..host_end], p);
        }
        let dir = match manifest_src.rfind('/') {
            Some(i) if i > scheme_end => &manifest_src[..i],
            _ => manifest_src,
        };
        return format!("{}/{}", dir.trim_end_matches('/'), p.trim_start_matches("./"));
    }
    let abs = std::path::absolute(manifest_src).unwrap_or_else(|_| PathBuf::from(manifest_src));
    let mut out = abs
        .parent()
        .map(|d| d.to_path_buf())
        .unwrap_or_default();
    for comp in p.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        out.push(comp);
    }
    out.to_string_lossy().into_owned()
}

/// loads manifest .json file (URL or local file) and the parts it lists,
/// returns FwPackage
pub fn load_manifest_package(src: &str, chip_family: Option<&str>) -> Result<FwPackage, FwError> {
    let src = src.trim();
    let manifest = load_manifest_json(&load_package_data(src, false)?)?;
    let mut read_part = |path: &str| -> Result<Vec<u8>, FwError> {
        load_package_data(&manifest_part_src(src, path), false)
    };
    parse_manifest(&manifest, &mut read_part, chip_family)
}

/// returns the .zip source named like the given manifest source
pub fn manifest_fallback_src(src: &str) -> String {
    let src = src.trim();
    format!(
        "{}.zip",
        src.strip_suffix(".json")
            .or_else(|| src.strip_suffix(".JSON"))
            .unwrap_or(src)
    )
}

/// loads and parses firmware package from given source (URL or local file);
/// for a manifest .json file whose files are not found, the similarly-named
/// .zip file is used if present
pub fn load_package(src: &str, chip_family: Option<&str>) -> Result<FwPackage, FwError> {
    if !is_manifest_src(src) {
        return parse_package(&load_package_data(src, false)?, chip_family);
    }
    match load_manifest_package(src, chip_family) {
        Ok(package) => Ok(package),
        Err(FwError::NotFound(ex)) => {
            let zip_src = manifest_fallback_src(src);
            match load_package_data(&zip_src, false) {
                Ok(zip_data) => {
                    let mut package = parse_package(&zip_data, chip_family)?;
                    package.fallback_src = Some(zip_src);
                    Ok(package)
                }
                Err(FwError::NotFound(_)) => Err(FwError::other(format!(
                    "{} (and '{}' not found)",
                    ex, zip_src
                ))),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

// ---- version / esptool ----

pub fn version_tuple(ver: &str) -> Vec<u32> {
    let mut nums = Vec::new();
    for item in ver.split('.') {
        let digits: String = item.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        nums.push(digits.parse().unwrap_or(0));
        if nums.len() >= 3 {
            break;
        }
    }
    nums
}

/// a < b, missing components count as 0
pub fn version_lt(a: &str, b: &str) -> bool {
    let (ta, tb) = (version_tuple(a), version_tuple(b));
    for i in 0..ta.len().max(tb.len()).max(1) {
        let x = ta.get(i).copied().unwrap_or(0);
        let y = tb.get(i).copied().unwrap_or(0);
        if x != y {
            return x < y;
        }
    }
    false
}

/// the bundled CPython runtime that runs esptool (the plugin runtime); the
/// embedded runtime is unpacked on demand (plugin autostart only unpacks it
/// when plugins are installed)
pub fn runtime_python(state: &SharedState) -> Option<PathBuf> {
    if let Some(python) = crate::plugin_runtime::python_path(&state.data_dir) {
        return Some(python);
    }
    match crate::plugin_runtime::materialise(&state.data_dir) {
        Ok(python) => python,
        Err(e) => {
            tracing::warn!("firmware update: cannot unpack the Python runtime: {}", e);
            None
        }
    }
}

const ESPTOOL_VERSION_SCRIPT: &str = "import importlib.metadata as m; print(m.version('esptool'))";

/// returns version string of installed esptool in the given Python, or None
pub fn esptool_version(python: &Path) -> Option<String> {
    let out = std::process::Command::new(python)
        .arg("-c")
        .arg(ESPTOOL_VERSION_SCRIPT)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// returns True if esptool needs to be installed (or upgraded) before flashing
pub fn esptool_needs_install(python: &Path) -> bool {
    match esptool_version(python) {
        None => true,
        Some(v) => version_lt(&v, ESPTOOL_MIN_VERSION),
    }
}

const CONSTRAINTS_SCRIPT: &str = "import importlib.metadata as m\nfor d in m.distributions():\n n=d.metadata.get('Name')\n if n: print(f'{n}=={d.version}')";

/// runs given command and sends its output lines to given function; returns
/// exit code (stderr is folded into the output, as in esp32flasher._run_cmd)
pub fn run_cmd(cmd: &mut std::process::Command, output_fn: &dyn Fn(&str)) -> i32 {
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONUNBUFFERED", "1")
        .env("PYTHONIOENCODING", "utf-8");
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            output_fn(&format!("Unable to run command: {}", e));
            return -1;
        }
    };
    let stderr = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut err) = stderr {
            let mut buf = [0u8; 1024];
            loop {
                match err.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => text.push_str(&String::from_utf8_lossy(&buf[..n])),
                }
            }
        }
        text
    });
    if let Some(stdout) = child.stdout.take() {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let text = line.trim_end_matches(['\r', '\n']);
                    // keep the last part of an overwritten progress line
                    let text = text.rsplit('\r').next().unwrap_or("").trim_end();
                    if !text.is_empty() {
                        output_fn(text);
                    }
                }
            }
        }
    }
    let err_text = stderr_thread.join().unwrap_or_default();
    for line in err_text.lines() {
        let text = line.trim_end_matches(['\r', '\n']);
        let text = text.rsplit('\r').next().unwrap_or("").trim_end();
        if !text.is_empty() {
            output_fn(text);
        }
    }
    child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)
}

/// installs esptool into the given Python, without changing installed
/// packages; returns True if successful (esp32flasher.install_esptool)
pub fn install_esptool(python: &Path, output_fn: &dyn Fn(&str)) -> bool {
    output_fn(&format!("Installing {} via pip", ESPTOOL_REQ_STR));
    let constraints = std::process::Command::new(python)
        .arg("-c")
        .arg(CONSTRAINTS_SCRIPT)
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| {
                    !l.trim().to_ascii_lowercase().starts_with("esptool==")
                        && !l.trim().is_empty()
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let tmp_dir = std::env::temp_dir().join(format!("rh_esptool_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let constraints_file = tmp_dir.join("constraints.txt");
    let _ = std::fs::write(&constraints_file, format!("{}\n", constraints));
    let mut cmd = std::process::Command::new(python);
    cmd.arg("-m")
        .arg("pip")
        .arg("install")
        .arg("--upgrade")
        .arg("-c")
        .arg(&constraints_file)
        .arg(ESPTOOL_REQ_STR);
    let ret_val = run_cmd(&mut cmd, output_fn);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    if ret_val != 0 {
        output_fn(&format!("Install of esptool failed (exit code {})", ret_val));
        return false;
    }
    if esptool_needs_install(python) {
        output_fn(&format!(
            "Install of esptool did not provide version {} or later",
            ESPTOOL_MIN_VERSION
        ));
        return false;
    }
    output_fn(&format!(
        "Installed esptool version {}",
        esptool_version(python).unwrap_or_default()
    ));
    true
}

/// returns esptool arguments for running the given command (esptool v5 name)
/// on the given chip (esptool v5 or v4 syntax)
pub fn esptool_cmd_args(
    port: &str,
    chip: &str,
    cmd_str: &str,
    esptool_ver: &str,
    host_uart_flag: bool,
) -> Vec<String> {
    let v5 = version_tuple(esptool_ver).first().copied().unwrap_or(0) >= 5;
    let (before, after): (&str, &str) = if host_uart_flag {
        ("no-reset", if v5 { "watchdog-reset" } else { "no-reset" })
    } else {
        ("default-reset", "hard-reset")
    };
    let (before, after, cmd) = if !v5 {
        (
            before.replace('-', "_"),
            after.replace('-', "_"),
            cmd_str.replace('-', "_"),
        )
    } else {
        (before.to_string(), after.to_string(), cmd_str.to_string())
    };
    vec![
        "--chip".to_string(),
        chip.to_string(),
        "--port".to_string(),
        port.to_string(),
        "--before".to_string(),
        before,
        "--after".to_string(),
        after,
        cmd,
    ]
}

/// returns esptool arguments for writing the given package to flash
pub fn build_esptool_args(
    port: &str,
    package: &FwPackage,
    part_files: &[String],
    esptool_ver: &str,
    host_uart_flag: bool,
) -> Vec<String> {
    let mut args = esptool_cmd_args(port, &package.chip_arg(), "write-flash", esptool_ver, host_uart_flag);
    for ((offset, _, _), file) in package.parts.iter().zip(part_files) {
        args.push(format!("0x{:x}", offset));
        args.push(file.clone());
    }
    args
}

/// returns esptool arguments for erasing all of the flash memory
pub fn build_esptool_erase_args(port: &str, esptool_ver: &str, host_uart_flag: bool) -> Vec<String> {
    esptool_cmd_args(port, "auto", "erase-flash", esptool_ver, host_uart_flag)
}

/// the percentage in an esptool progress line ("Writing at 0x00010000... (12 %)")
pub fn progress_pct(text: &str) -> Option<f64> {
    let idx = text.find('%')?;
    let bytes = text[..idx].as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
        start -= 1;
    }
    if start == end {
        return None;
    }
    text[start..end].parse::<f64>().ok()
}

/// shapes esptool output for display: the output of an attempt is held until
/// connected to the chip (so a failed connection attempt can be shown as one
/// line), write progress is shown about every 25 %, and temporary part-file
/// paths are shown as part names
pub struct EsptoolOutputFilter<'a> {
    output_fn: &'a dyn Fn(&str),
    path_names: Vec<(String, String)>,
    held: Vec<String>,
    pub connected: bool,
    pub write_started: bool,
    next_pct: f64,
}

impl<'a> EsptoolOutputFilter<'a> {
    pub fn new(output_fn: &'a dyn Fn(&str), path_names: Vec<(String, String)>) -> Self {
        EsptoolOutputFilter {
            output_fn,
            path_names,
            held: Vec::new(),
            connected: false,
            write_started: false,
            next_pct: 0.0,
        }
    }

    pub fn feed(&mut self, text: &str) {
        let mut text = text.to_string();
        for (path, name) in &self.path_names {
            text = text.replace(path, name);
        }
        let text = text.as_str();
        if ESPTOOL_WRITE_PREFIXES.iter().any(|p| text.starts_with(p)) {
            self.write_started = true;
        }
        if !self.connected {
            self.held.push(text.to_string());
            if ESPTOOL_CONNECTED_PREFIXES.iter().any(|p| text.starts_with(p)) {
                self.connected = true;
                self.show_held();
            }
            return;
        }
        if ESPTOOL_PART_START_PREFIXES.iter().any(|p| text.starts_with(p)) {
            self.next_pct = 0.0; // (progress of next part)
        } else if text.starts_with("Writing at") {
            if let Some(pct) = progress_pct(text) {
                if pct < self.next_pct && pct < 100.0 {
                    return;
                }
                self.next_pct = ((pct / ESPTOOL_PROGRESS_STEP_PCT).floor() + 1.0)
                    * ESPTOOL_PROGRESS_STEP_PCT;
            }
        }
        (self.output_fn)(text);
    }

    pub fn show_held(&mut self) {
        for line in self.held.drain(..) {
            (self.output_fn)(&line);
        }
    }

    /// returns the line of held output that best describes the error
    pub fn error_summary(&self) -> String {
        for line in self.held.iter().rev() {
            let up = line.to_uppercase();
            if up.starts_with("ERROR") || up.starts_with("A FATAL ERROR") {
                return line.clone();
            }
        }
        for line in self.held.iter().rev() {
            if line.to_lowercase().contains("error") && !line.starts_with("Note") {
                return line.clone();
            }
        }
        self.held.last().cloned().unwrap_or_default()
    }
}

// ---- host UART text commands (Widscan58 firmware) ----

/// reads from the given open serial port until the given reply is received;
/// returns True if received
fn read_reply(sp: &mut Box<dyn serialport::SerialPort>, reply: &[u8], timeout_secs: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
    let mut data: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        let mut buf = [0u8; 256];
        match sp.read(&mut buf) {
            Ok(n) if n > 0 => {
                data.extend_from_slice(&buf[..n]);
                if data.windows(reply.len()).any(|w| w == reply) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn open_text_port(port: &str) -> Result<Box<dyn serialport::SerialPort>, String> {
    serialport::new(port, FW_TEXT_BAUD)
        .timeout(Duration::from_millis(50))
        .open()
        .map_err(|e| format!("{}", e))
}

/// sends the Widscan58 text commands that restart the chip into ROM download
/// mode; returns True if acknowledged
pub fn send_bootloader_command(port: &str, output_fn: &dyn Fn(&str)) -> bool {
    let mut sp = match open_text_port(port) {
        Ok(sp) => sp,
        Err(e) => {
            output_fn(&format!("Error sending bootloader command: {}", e));
            return false;
        }
    };
    let _ = sp.clear(serialport::ClearBuffer::Input);
    for (cmd, reply) in [FW_TEXT_MONITOR_CMD, FW_TEXT_BOOTLOADER_CMD] {
        if sp.write_all(cmd).is_err() || sp.flush().is_err() {
            output_fn("Error sending bootloader command");
            return false;
        }
        if !read_reply(&mut sp, reply, FW_TEXT_REPLY_SECS) {
            output_fn(&format!(
                "No reply from node firmware to '{}' command",
                String::from_utf8_lossy(cmd).trim()
            ));
            return false;
        }
    }
    true
}

/// returns True if the node firmware at the given port answers a text command
/// within the given time
pub fn node_firmware_answers(port: &str, wait_secs: f64) -> bool {
    let Ok(mut sp) = open_text_port(port) else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    while Instant::now() < deadline {
        if sp.write_all(FW_TEXT_PROTOCOL_CMD.0).is_err() || sp.flush().is_err() {
            return false;
        }
        if read_reply(&mut sp, FW_TEXT_PROTOCOL_CMD.1, FW_START_QUERY_SECS) {
            return true;
        }
    }
    false
}

/// returns True if ESP32 boot-ROM output (as from a module without valid
/// firmware, which keeps restarting) is received at the given serial port
pub fn has_esp32_rom_output(port: &str, wait_secs: f64) -> bool {
    match serialport::new(port, ROM_BAUD)
        .timeout(Duration::from_millis(50))
        .open()
    {
        Ok(mut sp) => {
            let _ = sp.clear(serialport::ClearBuffer::Input);
            read_reply(&mut sp, ROM_OUTPUT_MARKER, wait_secs)
        }
        Err(_) => false,
    }
}

/// restart the node on the given on-board UART after flashing; returns True
/// if its firmware answers
pub fn restart_node(port: &str, _esptool_ver: &str, output_fn: &dyn Fn(&str)) -> bool {
    if node_firmware_answers(port, FW_START_WAIT_SECS) {
        output_fn("Node firmware is running");
        return true;
    }
    output_fn("Node firmware is not answering; press the reset button on the module or power-cycle the timer");
    false
}

/// puts the ESP32 on the given on-board UART into ROM download mode, via a
/// firmware command (if 'fw_cmd_flag'); returns True if one was done
pub fn enter_download_mode(port: &str, output_fn: &dyn Fn(&str), fw_cmd_flag: bool) -> bool {
    if fw_cmd_flag && send_bootloader_command(port, output_fn) {
        output_fn("Node firmware restarting into bootloader mode");
        std::thread::sleep(Duration::from_secs_f64(BOOTLOADER_START_SECS));
        return true;
    }
    output_fn("Unable to put node into bootloader mode; hold its BOOT button while pressing its reset button");
    false
}

// ---- esptool runner ----

pub fn check_esptool_version(python: &Path, port: &str, output_fn: &dyn Fn(&str)) -> Option<String> {
    if esptool_needs_install(python) {
        output_fn(&format!(
            "esptool version {} or later is required",
            ESPTOOL_MIN_VERSION
        ));
        return None;
    }
    let ver = esptool_version(python)?;
    output_fn(&format!("Using esptool version {}, port {}", ver, port));
    Some(ver)
}

#[allow(clippy::too_many_arguments)]
fn run_esptool(
    python: &Path,
    port: &str,
    args: &[String],
    host_uart_flag: bool,
    output_fn: &dyn Fn(&str),
    path_names: Vec<(String, String)>,
    fw_cmd_flag: bool,
) -> bool {
    for attempt in 1..=ESPTOOL_ATTEMPTS {
        if host_uart_flag {
            enter_download_mode(port, output_fn, fw_cmd_flag && attempt == 1);
        } else if !serial_ports::port_present(port, PORT_WAIT_SECS) {
            output_fn(&format!("Serial port {} not present", port));
        }
        let filter = std::cell::RefCell::new(EsptoolOutputFilter::new(output_fn, path_names.clone()));
        let mut cmd = std::process::Command::new(python);
        cmd.arg("-m").arg("esptool").args(args);
        let ret_val = run_cmd(&mut cmd, &|line| filter.borrow_mut().feed(line));
        let mut filter = filter.into_inner();
        if ret_val == 0 {
            filter.show_held();
            return true;
        }
        if filter.write_started || attempt >= ESPTOOL_ATTEMPTS {
            filter.show_held(); // (no retry once writing to flash has started)
            output_fn(&format!("esptool failed (exit code {})", ret_val));
            return false;
        }
        let suffix = if !filter.connected {
            format!(": {}", filter.error_summary())
        } else {
            String::new()
        };
        output_fn(&format!(
            "Attempt {} of {} failed{}; retrying",
            attempt, ESPTOOL_ATTEMPTS, suffix
        ));
        std::thread::sleep(Duration::from_secs_f64(ESPTOOL_RETRY_DELAY_SECS));
    }
    false
}

/// writes given firmware package to the ESP32 at the given serial port;
/// 'fw_cmd_flag' selects sending the firmware bootloader command; returns
/// True if successful
pub fn flash_package(
    python: &Path,
    port: &str,
    package: &FwPackage,
    output_fn: &dyn Fn(&str),
    fw_cmd_flag: bool,
) -> bool {
    let Some(esptool_ver) = check_esptool_version(python, port, output_fn) else {
        return false;
    };
    let tmp_dir = std::env::temp_dir().join(format!(
        "rh_esp32fw_{}_{}",
        std::process::id(),
        crate::state::now_epoch_ms()
    ));
    if std::fs::create_dir_all(&tmp_dir).is_err() {
        output_fn("Unable to create a temporary directory for the firmware parts");
        return false;
    }
    let mut part_files: Vec<String> = Vec::new();
    let mut path_names: Vec<(String, String)> = Vec::new();
    for (idx, (_offset, path, data)) in package.parts.iter().enumerate() {
        let base = Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let file_path = tmp_dir.join(format!("{}_{}", idx, base));
        if std::fs::write(&file_path, data).is_err() {
            output_fn("Unable to write a firmware part file");
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return false;
        }
        let file_str = file_path.to_string_lossy().into_owned();
        path_names.push((file_str.clone(), base));
        part_files.push(file_str);
    }
    let host_uart_flag = serial_ports::is_host_uart_port(port);
    let args = build_esptool_args(port, package, &part_files, &esptool_ver, host_uart_flag);
    let ok = run_esptool(
        python,
        port,
        &args,
        host_uart_flag,
        output_fn,
        path_names,
        fw_cmd_flag,
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
    if !ok {
        return false;
    }
    if host_uart_flag {
        restart_node(port, &esptool_ver, output_fn);
    }
    true
}

/// erases all of the flash memory of the ESP32 at the given serial port
pub fn erase_flash(python: &Path, port: &str, output_fn: &dyn Fn(&str), fw_cmd_flag: bool) -> bool {
    let Some(esptool_ver) = check_esptool_version(python, port, output_fn) else {
        return false;
    };
    let host_uart_flag = serial_ports::is_host_uart_port(port);
    let args = build_esptool_erase_args(port, &esptool_ver, host_uart_flag);
    run_esptool(python, port, &args, host_uart_flag, output_fn, Vec::new(), fw_cmd_flag)
}

// ---- server flow helpers ----

/// returns the firmware version / processor-type prefix strings in a firmware
/// .bin file (RHUtils.findPrefixedSubstring)
pub fn find_prefixed_substring(data: &[u8], prefix: &str, max_text_size: usize) -> Option<String> {
    let needle = prefix.as_bytes();
    let pos = data
        .windows(needle.len())
        .position(|w| w == needle)?;
    let start = pos + needle.len();
    let end = data[start..]
        .iter()
        .position(|&b| b == 0)
        .map(|i| start + i)
        .unwrap_or(data.len());
    if end > start && end - start <= max_text_size {
        String::from_utf8(data[start..end].to_vec()).ok()
    } else {
        None
    }
}

/// returns the processor-type string from the given firmware file, or None
/// (server.py getFwfileProctypeStr)
pub fn fwfile_proctype_str(file: &str) -> Option<String> {
    let data = crate::fwupdate::load_source_file(file).ok()?;
    find_prefixed_substring(&data, FW_PROCTYPE_PREFIXSTR, FW_TEXT_BLOCK_SIZE)
}

/// appendToBaseFilename (RHUtils)
fn append_to_base_filename(file_name: &str, add: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((base, ext)) => format!("{}{}.{}", base, add, ext),
        None => format!("{}{}", file_name, add),
    }
}

/// the directory the server runs from (the Rust binary's directory in place
/// of Python's PROGRAM_DIR).
fn program_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// returns the effective DEF_NODE_FWUPDATE_URL config value; if not set, a
/// default based on the server directory and RELEASE_VERSION
/// (server.py getDefNodeFwUpdateUrl)
pub fn get_def_node_fw_update_url(state: &SharedState) -> String {
    let configured = crate::db::get_config_string(state, "GENERAL", "DEF_NODE_FWUPDATE_URL");
    if !configured.is_empty() {
        return configured;
    }
    let dev_flag = crate::state::RELEASE_VERSION
        .to_lowercase()
        .contains("dev");
    let fwupd_sel = selection(state);
    if let Some(sel) = fwupd_sel.as_ref() {
        let _ = sel;
    }
    let (cur_proctype, esp32_flag) = match (fwupd_sel.is_some(), state.hardware.lock().unwrap().as_ref()) {
        (false, Some(hw)) => match hw.nodes.first() {
            Some(node) => (
                Some(node.firmware_proctype.clone()),
                is_esp32_fw_node(node),
            ),
            None => (None, false),
        },
        _ => (None, false),
    };
    if let Some(esp32_path) = default_fw_pathname(
        fwupd_sel.as_ref(),
        cur_proctype.as_deref().filter(|s| !s.is_empty()),
        esp32_flag,
    ) {
        if dev_flag {
            let base = DEF_BINSRC_STR.rsplit_once('/').map(|(b, _)| b).unwrap_or(DEF_BINSRC_STR);
            let name = esp32_path.rsplit_once('/').map(|(_, n)| n).unwrap_or(esp32_path);
            return format!("{}/{}", base, name);
        }
        return absolute_join_up_two(esp32_path);
    }
    let ret = if dev_flag {
        DEF_BINSRC_STR.to_string()
    } else {
        absolute_join_up_two(NODE_FW_PATHNAME)
    };
    let cur_typ = match (&fwupd_sel, state.hardware.lock().unwrap().as_ref()) {
        (Some(sel), _) => sel.proctype.clone(),
        (None, Some(hw)) => hw.nodes.first().map(|n| n.firmware_proctype.clone()),
        _ => None,
    };
    if let Some(cur) = cur_typ.filter(|s| !s.is_empty()) {
        if let Some(fw_typ) = fwfile_proctype_str(&ret) {
            if cur != fw_typ {
                let alt = append_to_base_filename(&ret, &format!("_{}", cur));
                if fwfile_proctype_str(&alt).as_deref() == Some(cur.as_str()) {
                    return alt;
                }
            }
        }
    }
    ret
}

/// os.path.abspath(os.path.join(PROGRAM_DIR, '..', '..', name))
fn absolute_join_up_two(name: &str) -> String {
    let dir = program_dir();
    let mut out = dir;
    out.pop();
    out.pop();
    for comp in name.split('/').filter(|c| !c.is_empty()) {
        out.push(comp);
    }
    out.to_string_lossy().into_owned()
}

/// returns the given source selecting an erase of the flash of the ESP32 node
/// selected for update, or an ESP32 firmware package (Esp32Fwupd.handles_src)
pub fn handles_src(state: &SharedState, src: &str) -> bool {
    is_fw_package_src(src) || (is_board_selected(state) && is_erase_src(src))
}

// ---- check (page info text) ----

fn emit_info(state: &SharedState, text: String) {
    crate::socket::broadcast(state, "upd_set_info_text", json!(text));
}

fn emit_esptool_needed_info(state: &SharedState, mut info: String) {
    let needed = match runtime_python(state) {
        Some(python) => esptool_needs_install(&python),
        None => true,
    };
    if needed {
        info += "<br><br>The 'esptool' package is needed and will be installed when 'Update' is clicked (requires internet access)";
    }
    emit_info(state, info);
    crate::socket::broadcast(state, "upd_set_esptool_needed", json!(needed));
    crate::socket::broadcast(state, "upd_enable_update_button", Value::Null);
}

fn boot_note_str(port_str: &str, cur_ver: Option<&str>) -> String {
    if cur_ver.is_some() || !serial_ports::is_host_uart_port(port_str) {
        return String::new();
    }
    format!(
        "<br><br><b>Note</b>: {}",
        "Before clicking 'Update', hold the module's BOOT button while pressing its reset button, then release BOOT."
    )
}

fn check_package(state: &SharedState, file: &str) {
    let package = match load_package(file, None) {
        Ok(p) => p,
        Err(ex) => {
            emit_info(
                state,
                format!("Error reading firmware package: {}<br><br><br><br>", ex),
            );
            return;
        }
    };
    tracing::debug!(
        "Node update firmware package: {}, size={}",
        package.summary_str(),
        package.total_size()
    );
    let mut info = format!(
        "Firmware update package: {}<br>Firmware update size = {} bytes<br><br>",
        package.summary_str(),
        package.total_size()
    );
    if let Some(fallback) = &package.fallback_src {
        tracing::debug!("Manifest files not found, using package file: {}", fallback);
        info += &format!(
            "Manifest files not found, using package file: {}<br><br>",
            fallback
        );
    }
    let Some(port_str) = fwupd_port_str(state) else {
        info += "No serial port is selected for the update; use 'Select Port' to select one";
        emit_info(state, info);
        return;
    };
    let (cur_ver, cur_typ) = current_version_type(state);
    match &cur_ver {
        Some(v) => {
            info += &format!(
                "Current firmware version: {}{}",
                v,
                cur_typ
                    .as_ref()
                    .map(|t| format!(" ({})", t))
                    .unwrap_or_default()
            );
        }
        None => {
            info += &format!(
                "Current firmware version: (unknown){}",
                boot_note_str(&port_str, None)
            );
        }
    }
    let fpvgate_cur = cur_typ
        .as_deref()
        .and_then(crate::scanner::fpvgate_board_name);
    if cur_typ.is_some() && !is_board_selected(state) {
        info += &format!(
            "<br><br><b>Warning</b>: Firmware package chip type ({}) does not match current processor type ({})",
            package.chip_family,
            cur_typ.clone().unwrap_or_default()
        );
    } else if package.board_name.is_some()
        && fpvgate_cur.is_some()
        && package.board_name != cur_typ
    {
        info += &format!(
            "<br><br><b>Warning</b>: Firmware package board type ({}) does not match current board type ({})",
            package.board_name.clone().unwrap_or_default(),
            cur_typ.clone().unwrap_or_default()
        );
    }
    emit_esptool_needed_info(state, info);
}

fn check_erase(state: &SharedState) {
    let Some(port_str) = fwupd_port_str(state) else {
        emit_info(
            state,
            "No serial port is selected for the update; use 'Select Port' to select one".to_string(),
        );
        return;
    };
    let mut info = format!(
        "<b>Warning</b>: Clicking 'Update' will erase all of the flash memory (firmware and settings) of the ESP32 module on port {}",
        port_str
    );
    let cur_ver = current_version_type(state).0;
    info += &boot_note_str(&port_str, cur_ver.as_deref());
    emit_esptool_needed_info(state, info);
}

/// shows info about the given source on the update-nodes page
/// (Esp32Fwupd.check_src)
pub fn check_src(state: &SharedState, src: &str) {
    if is_fw_package_src(src) {
        check_package(state, src);
    } else {
        check_erase(state);
    }
}

/// checks the firmware file named on the update-nodes page and emits the info
/// text (server.py check_bpillfw_file)
pub fn check_bpillfw_file(state: &SharedState, file: &str) {
    if file.trim().is_empty() {
        emit_info(state, "<br><br><br><br>".to_string());
        return;
    }
    if handles_src(state, file) {
        check_src(state, file);
        return;
    }
    tracing::debug!("Checking node firmware file: {}", file);
    let data = match crate::fwupdate::load_source_file(file) {
        Ok(d) => d,
        Err(ex) => {
            emit_info(
                state,
                format!("Error reading firmware file: {}<br><br><br><br>", ex),
            );
            tracing::debug!("Error reading file '{}' in 'check_bpillfw_file()': {}", file, ex);
            return;
        }
    };
    // find version, processor-type and build-timestamp strings in the firmware file
    let fw_ver_str = find_prefixed_substring(&data, FW_VERSION_PREFIXSTR, FW_TEXT_BLOCK_SIZE)
        .unwrap_or_else(|| "(unknown)".to_string());
    let fw_rtyp_str = find_prefixed_substring(&data, FW_PROCTYPE_PREFIXSTR, FW_TEXT_BLOCK_SIZE);
    let fw_typ_str = fw_rtyp_str
        .as_ref()
        .map(|t| format!("{}, ", t))
        .unwrap_or_default();
    let fw_tim_str = match find_prefixed_substring(&data, FW_BUILDDATE_PREFIXSTR, FW_TEXT_BLOCK_SIZE) {
        Some(date) => {
            let time = find_prefixed_substring(&data, FW_BUILDTIME_PREFIXSTR, FW_TEXT_BLOCK_SIZE);
            match time {
                Some(t) => format!("{} {}", date, t),
                None => date,
            }
        }
        None => "(unknown)".to_string(),
    };
    let file_size = data.len();
    tracing::debug!(
        "Node update firmware file size={}, version={}, {}build timestamp: {}",
        file_size,
        fw_ver_str,
        fw_typ_str,
        fw_tim_str
    );
    let mut info = format!(
        "Firmware update file size = {} bytes<br>Firmware update version: {} ({}{}: {})<br><br>",
        file_size, fw_ver_str, fw_typ_str, "Build timestamp", fw_tim_str
    );
    let hw_nodes: Vec<std::sync::Arc<crate::serial::SerialNode>> = state
        .hardware
        .lock()
        .unwrap()
        .as_ref()
        .map(|hw| hw.nodes.clone())
        .unwrap_or_default();
    if hw_nodes.is_empty() {
        info += "No updatable interfaces are available on this device";
        emit_info(state, info);
        return;
    }
    let Some(_port) = fwupd_port_str(state) else {
        info += "No serial port is selected for the update; use 'Select Port' to select one";
        emit_info(state, info);
        return;
    };
    let fwupd_sel = selection(state);
    let cur_node = if fwupd_sel.is_none() {
        hw_nodes.first()
    } else {
        None
    };
    let mut cur_node_str: Option<String> = cur_node.map(|n| n.firmware_version.clone());
    let mut cur_rtyp_str: Option<String> = None;
    if let Some(sel) = &fwupd_sel {
        if sel.version.is_some() {
            cur_rtyp_str = sel.proctype.clone();
            cur_node_str = sel.version.as_ref().map(|v| {
                format!(
                    "{}{}",
                    v,
                    sel.proctype
                        .as_ref()
                        .map(|t| format!(" ({})", t))
                        .unwrap_or_default()
                )
            });
        }
    } else if let Some(n) = cur_node {
        let ts = &n.firmware_version; // timestamp is not carried separately here
        let _ = ts;
    }
    let shown = match cur_node_str {
        Some(v) if !v.is_empty() => v,
        _ => "(unknown)".to_string(),
    };
    info += &format!("Current firmware version: {}", shown);
    if let (Some(a), Some(b)) = (&fw_rtyp_str, &cur_rtyp_str) {
        if a != b {
            info += &format!(
                "<br><br><b>Warning</b>: Firmware file processor type ({}) does not match current ({})",
                a, b
            );
        }
    }
    emit_info(state, info.clone());
    crate::socket::broadcast(state, "upd_enable_update_button", Value::Null);
}

// ---- run update ----

/// closes the serial ports the server holds for nodes on the firmware-update
/// port so the flasher has the port to itself (interface.close_fwupd_serial_port)
pub fn close_fwupd_serial_port(state: &SharedState) {
    let Some(port) = port_name(state) else {
        return;
    };
    let key = serial_ports::norm_key(&port);
    let mut hw = state.hardware.lock().unwrap();
    if let Some(hw) = hw.as_mut() {
        for node in &hw.nodes {
            if serial_ports::norm_key(&node.port) == key {
                node.close_serial();
            }
        }
    }
}

/// if a different port was selected for the update: removes configured serial
/// ports that are not in use by nodes, then adds the update port to the
/// configuration if no serial ports are configured and there are no nodes
/// (configureFwupdPortIfNone)
pub fn configure_fwupd_port_if_none(state: &SharedState, port_str: &str) {
    if port_str.is_empty() || selection(state).is_none() {
        return;
    }
    let open_ports: Vec<String> = {
        let hw = state.hardware.lock().unwrap();
        hw.as_ref()
            .map(|hw| hw.nodes.iter().map(|n| n.port.clone()).collect())
            .unwrap_or_default()
    };
    let open_keys: Vec<String> = open_ports.iter().map(|p| serial_ports::norm_key(p)).collect();
    let configured = configured_serial_ports(state);
    let port_key = serial_ports::norm_key(port_str);
    let kept: Vec<String> = configured
        .iter()
        .filter(|p| open_keys.contains(&serial_ports::norm_key(p)) || serial_ports::norm_key(p) == port_key)
        .cloned()
        .collect();
    if kept != configured {
        set_configured_serial_ports(state, &kept);
        tracing::info!(
            "Non-operational serial port(s) {:?} removed from configuration (port '{}' selected for update)",
            configured
                .iter()
                .filter(|p| !kept.contains(p))
                .collect::<Vec<_>>(),
            port_str
        );
    }
    let nodes_len = state
        .hardware
        .lock()
        .unwrap()
        .as_ref()
        .map(|hw| hw.nodes.len())
        .unwrap_or(0);
    if configured_serial_ports(state).is_empty() && nodes_len == 0 {
        set_configured_serial_ports(state, &[port_str.to_string()]);
        tracing::info!(
            "Serial port '{}' added to configuration (no serial ports were configured)",
            port_str
        );
    }
}

/// the serial ports configured in GENERAL.SERIAL_PORTS
pub fn configured_serial_ports(state: &SharedState) -> Vec<String> {
    let key = "GENERAL_SERIAL_PORTS".to_string();
    if let Some(v) = state.config_items.lock().unwrap().get(&key) {
        if let Some(list) = v.as_array() {
            return list
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
    }
    let path = format!("{}/config.json", state.data_dir);
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|cfg| cfg.get("GENERAL").and_then(|g| g.get("SERIAL_PORTS")).cloned())
        .and_then(|v| v.as_array().cloned())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// writes GENERAL.SERIAL_PORTS (config.json + runtime config items)
pub fn set_configured_serial_ports(state: &SharedState, ports: &[String]) {
    let value = json!(ports);
    state
        .config_items
        .lock()
        .unwrap()
        .insert("GENERAL_SERIAL_PORTS".to_string(), value.clone());
    crate::phase3::persist_config_item(&state.data_dir, "GENERAL", "SERIAL_PORTS", &value);
}

enum Prepared {
    Flash(FwPackage),
    Erase,
}

/// runs an esptool action on the node at the port selected for update, with
/// messages to the update-messages window
#[allow(clippy::too_many_arguments)]
fn run_esptool_action(
    state: &SharedState,
    init_msg: &str,
    no_port_msg: &str,
    result_name: &str,
    install_flag: bool,
    configure_port_flag: bool,
    prepare: &dyn Fn(&dyn Fn(&str)) -> Result<Prepared, String>,
    action: &dyn Fn(&str, &Prepared, &dyn Fn(&str)) -> Result<bool, String>,
) {
    tracing::info!("{}", init_msg);
    crate::socket::broadcast(state, "upd_messages_init", json!(format!("{}\n", init_msg)));
    let log: &dyn Fn(&str) = &|m: &str| {
        crate::socket::broadcast(state, "upd_messages_append", json!(m));
        tracing::info!("{}", m);
    };
    let mut success = false;
    let mut restart = false;
    let result: Result<bool, String> = (|| {
        let Some(port) = fwupd_port_str(state) else {
            return Err(no_port_msg.to_string());
        };
        let prepared = prepare(log)?;
        let python = match runtime_python(state) {
            Some(p) => p,
            None => return Err("The 'esptool' package is not installed".to_string()),
        };
        if esptool_needs_install(&python) {
            if !install_flag {
                return Err("The 'esptool' package is not installed".to_string());
            }
            if !install_esptool(&python, log) {
                return Err("Unable to install the 'esptool' package".to_string());
            }
        }
        if let Some(msg) = port_access_denied_msg(&port) {
            return Err(msg);
        }
        // stop background polling: the port is closed below and no node is polled
        state.bg_paused.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        if configure_port_flag {
            configure_fwupd_port_if_none(state, &port);
        }
        close_fwupd_serial_port(state);
        restart = true;
        action(&port, &prepared, log)
    })();
    match result {
        Ok(ok) => success = ok,
        Err(e) => log(&format!("Error: {}", e)),
    }
    tracing::info!(
        "{} {}",
        result_name,
        if success { "succeeded" } else { "failed" }
    );
    crate::socket::broadcast(
        state,
        "upd_messages_append",
        json!(format!(
            "\n{} {}",
            result_name,
            if success { "succeeded" } else { "failed" }
        )),
    );
    std::thread::sleep(Duration::from_millis(200));
    if restart {
        state.restart_required.store(true, Ordering::Relaxed);
    }
    crate::socket::broadcast(state, "upd_messages_finish", json!({"restart": restart}));
}

fn is_bootloader_cmd_node(state: &SharedState) -> bool {
    let cur = current_version_type(state).1;
    match cur {
        Some(p) => crate::scanner::is_esp32_proctype(&p),
        None => false,
    }
}

/// flashes or erases the ESP32 node as selected by the given source,
/// installing esptool if needed and allowed (Esp32Fwupd.run_update)
pub fn run_update(state: &SharedState, src: &str, install_flag: bool) {
    let port_for_msg = fwupd_port_str(state);
    if is_fw_package_src(src) {
        let init_msg = format!(
            "Performing ESP32 node update, port='{}', file: {}",
            port_for_msg.as_deref().unwrap_or("None"),
            src
        );
        let src_owned = src.to_string();
        let prepare = move |log: &dyn Fn(&str)| -> Result<Prepared, String> {
            let package = load_package(&src_owned, None).map_err(|e| e.to_string())?;
            if let Some(fallback) = &package.fallback_src {
                log(&format!(
                    "Manifest files not found, using package file: {}",
                    fallback
                ));
            }
            log(&format!("Firmware package: {}", package.summary_str()));
            Ok(Prepared::Flash(package))
        };
        let action = |port: &str, prepared: &Prepared, log: &dyn Fn(&str)| -> Result<bool, String> {
            let Prepared::Flash(package) = prepared else {
                return Ok(false);
            };
            let python = runtime_python(state).ok_or("The 'esptool' package is not installed")?;
            let fw_cmd_flag = is_bootloader_cmd_node(state);
            Ok(flash_package(&python, port, package, log, fw_cmd_flag))
        };
        run_esptool_action(
            state,
            &init_msg,
            "No serial port available for node update",
            "Node update",
            install_flag,
            true,
            &prepare,
            &action,
        );
    } else {
        let init_msg = format!(
            "Performing ESP32 node flash erase, port='{}'",
            port_for_msg.as_deref().unwrap_or("None")
        );
        let prepare = |_log: &dyn Fn(&str)| -> Result<Prepared, String> { Ok(Prepared::Erase) };
        let action = |port: &str, _prepared: &Prepared, log: &dyn Fn(&str)| -> Result<bool, String> {
            let python = runtime_python(state).ok_or("The 'esptool' package is not installed")?;
            let fw_cmd_flag = is_bootloader_cmd_node(state);
            Ok(erase_flash(&python, port, log, fw_cmd_flag))
        };
        run_esptool_action(
            state,
            &init_msg,
            "No serial port available for node flash erase",
            "Node flash erase",
            install_flag,
            false,
            &prepare,
            &action,
        );
    }
}

#[cfg(test)]
pub mod test_support {
    //! Builders for synthetic ESP32 application images / firmware packages.
    use super::*;

    pub fn app_image(chip_id: u16, project: &str, version: &str, date: &str, time: &str) -> Vec<u8> {
        let mut data = vec![0u8; ESP_APP_DESC_OFFSET + 256];
        data[0] = ESP_IMAGE_MAGIC;
        data[12..14].copy_from_slice(&chip_id.to_le_bytes());
        let desc = &mut data[ESP_APP_DESC_OFFSET..ESP_APP_DESC_OFFSET + 256];
        desc[0..4].copy_from_slice(&ESP_APP_DESC_MAGIC.to_le_bytes());
        let put = |buf: &mut [u8], text: &str| {
            let b = text.as_bytes();
            let n = b.len().min(buf.len());
            buf[..n].copy_from_slice(&b[..n]);
        };
        put(&mut desc[16..48], version);
        put(&mut desc[48..80], project);
        put(&mut desc[80..96], time);
        put(&mut desc[96..112], date);
        data
    }

    pub fn sha256_hex_of(data: &[u8]) -> String {
        sha256_hex(data)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::io::Write as _;

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut cursor);
            for (name, data) in files {
                let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
                w.start_file(*name, opts).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn version_tuple_and_compare() {
        assert_eq!(version_tuple("4.8.1"), vec![4, 8, 1]);
        assert_eq!(version_tuple("5.0"), vec![5, 0]);
        assert_eq!(version_tuple("4.8.1.dev0"), vec![4, 8, 1]);
        assert_eq!(version_tuple("x"), Vec::<u32>::new());
        assert!(version_lt("4.8.0", "4.8.1"));
        assert!(version_lt("4.8.1", "4.9"));
        assert!(version_lt("4.9.9", "5"));
        assert!(!version_lt("4.8.1", "4.8.1"));
        assert!(!version_lt("5.0.0", "4.8.1"));
    }

    #[test]
    fn package_source_names() {
        assert!(is_manifest_src("/fw/manifest.json"));
        assert!(is_manifest_src("  https://x/m.JSON "));
        assert!(!is_manifest_src("/fw/app.bin"));
        assert!(is_fw_package_src("fw.zip"));
        assert!(is_fw_package_src("FW.ZIP"));
        assert!(is_fw_package_src("manifest.json"));
        assert!(!is_fw_package_src("app.bin"));
        assert!(!is_fw_package_src(""));
        assert_eq!(manifest_fallback_src("/fw/widscan58_esp32c5_manifest.json"), "/fw/widscan58_esp32c5_manifest.zip");
        assert_eq!(manifest_fallback_src("x.json"), "x.zip");
    }

    #[test]
    fn app_image_parses_c5() {
        let img = app_image(23, "widscan58", "1.2.3", "Dec 26 2026", "12:00:00");
        let (chip, project, ver, dt) = parse_app_image(&img).unwrap();
        assert_eq!(chip, "ESP32-C5");
        assert_eq!(project, "widscan58");
        assert_eq!(ver, "1.2.3");
        assert_eq!(dt, "Dec 26 2026 12:00:00");
    }

    #[test]
    fn app_image_rejects_other_files() {
        assert!(parse_app_image(&[0u8; 400]).is_err());
        let img = app_image(99, "x", "1", "d", "t");
        assert!(parse_app_image(&img).unwrap_err().contains("Unsupported chip id"));
    }

    #[test]
    fn manifest_zip_package_parses_and_verifies() {
        let app = app_image(23, "proj", "2.0.0", "date", "time");
        let boot = vec![1u8; 10];
        let sums = json!({
            "name": "proj",
            "version": "2.0.0",
            "date": "2026-12-26",
            "builds": [{
                "chipFamily": "ESP32-C5",
                "parts": [
                    {"path": "boot.bin", "offset": 0x2000, "size": 10, "sha256": sha256_hex_of(&boot)},
                    {"path": "app.bin", "offset": 0x20000, "sha256": sha256_hex_of(&app)}
                ]
            }]
        });
        let zip = zip_of(&[
            ("manifest.json", sums.to_string().as_bytes()),
            ("boot.bin", &boot),
            ("app.bin", &app),
        ]);
        let pkg = parse_package(&zip, None).unwrap();
        assert_eq!(pkg.name, "proj");
        assert_eq!(pkg.version, "2.0.0");
        assert_eq!(pkg.chip_family, "ESP32-C5");
        assert_eq!(pkg.chip_arg(), "esp32c5");
        assert_eq!(pkg.parts.len(), 2);
        assert_eq!(pkg.parts[0].0, 0x2000);
        assert_eq!(pkg.parts[1].0, 0x20000);
        assert_eq!(pkg.total_size(), 10 + app.len());
        assert_eq!(pkg.summary_str(), "proj 2.0.0 (2026-12-26), ESP32-C5");

        // wrong sha256 is rejected
        let bad = json!({
            "builds": [{"chipFamily": "ESP32-C5",
                "parts": [{"path": "boot.bin", "offset": 0, "sha256": "00"}]}]
        });
        let zip = zip_of(&[("manifest.json", bad.to_string().as_bytes()), ("boot.bin", &boot)]);
        assert!(parse_package(&zip, None).unwrap_err().to_string().contains("SHA-256 mismatch"));

        // wrong size is rejected
        let bad = json!({
            "builds": [{"chipFamily": "ESP32-C5",
                "parts": [{"path": "boot.bin", "offset": 0, "size": 99}]}]
        });
        let zip = zip_of(&[("manifest.json", bad.to_string().as_bytes()), ("boot.bin", &boot)]);
        assert!(parse_package(&zip, None).unwrap_err().to_string().contains("Size mismatch"));

        // chip-family filter
        assert!(parse_package(&zip_of(&[("manifest.json", sums.to_string().as_bytes()),
            ("boot.bin", &boot), ("app.bin", &app)]), Some("ESP32-S3")).is_err());
    }

    #[test]
    fn missing_manifest_in_zip_is_an_error() {
        let zip = zip_of(&[("readme.txt", b"hello")]);
        assert!(parse_package(&zip, None).unwrap_err().to_string().contains("No 'manifest.json'"));
    }

    #[test]
    fn not_a_zip() {
        assert!(parse_package(b"not a zip file at all", None).unwrap_err().to_string().contains("not a valid .zip"));
    }

    #[test]
    fn fpvgate_zip_without_manifest_parses() {
        let app = app_image(23, "fpvgate", "1.2.3+xiaoc5", "d", "t");
        let sums = format!(
            "{}  bootloader.bin\n{}  partitions.bin\n{}  ota_data_initial.bin\n{}  firmware.bin\n",
            sha256_hex_of(b"bl"), sha256_hex_of(b"pt"), sha256_hex_of(b"ota"), sha256_hex_of(&app)
        );
        let zip = zip_of(&[
            ("bootloader.bin", b"bl"),
            ("partitions.bin", b"pt"),
            ("ota_data_initial.bin", b"ota"),
            ("firmware.bin", &app),
            ("SHA256SUMS", sums.as_bytes()),
        ]);
        let pkg = parse_package(&zip, None).unwrap();
        assert_eq!(pkg.name, "fpvgate");
        assert_eq!(pkg.version, "1.2.3+xiaoc5");
        assert_eq!(pkg.chip_family, "ESP32-C5");
        assert_eq!(pkg.board_name.as_deref(), Some("xiaoc5"));
        assert_eq!(pkg.parts.len(), 4);
        assert_eq!(pkg.parts[3].0, 0x20000);

        // a SHA256SUMS mismatch is reported
        let bad_sums = "0000000000000000000000000000000000000000000000000000000000000000  bootloader.bin\n";
        let zip = zip_of(&[
            ("bootloader.bin", b"bl"),
            ("partitions.bin", b"pt"),
            ("ota_data_initial.bin", b"ota"),
            ("firmware.bin", &app),
            ("SHA256SUMS", bad_sums.as_bytes()),
        ]);
        assert!(parse_package(&zip, None).unwrap_err().to_string().contains("SHA-256 mismatch"));
    }

    #[test]
    fn manifest_part_src_relative_and_url() {
        assert_eq!(manifest_part_src("https://ex.com/fw/m.json", "app.bin"), "https://ex.com/fw/app.bin");
        assert_eq!(manifest_part_src("https://ex.com/fw/m.json", "/other/app.bin"), "https://ex.com/other/app.bin");
        assert_eq!(manifest_part_src("https://ex.com/fw/m.json", "https://cdn.ex/app.bin"), "https://cdn.ex/app.bin");
        let local = manifest_part_src("/tmp/fwdir/m.json", "app.bin");
        assert!(local.ends_with("/tmp/fwdir/app.bin"), "{}", local);
        let local = manifest_part_src("/tmp/fwdir/m.json", "sub/app.bin");
        assert!(local.ends_with("/tmp/fwdir/sub/app.bin"), "{}", local);
    }

    #[test]
    fn load_package_falls_back_to_zip_for_missing_manifest_parts() {
        let dir = std::env::temp_dir().join(format!("rh_fwupd_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = app_image(23, "fpvgate", "9.9.9", "d", "t");
        let zip_bytes = zip_of(&[
            ("bootloader.bin", b"bl"),
            ("partitions.bin", b"pt"),
            ("ota_data_initial.bin", b"ota"),
            ("firmware.bin", &app),
        ]);
        let zip_path = dir.join("widscan58_esp32c5.zip");
        std::fs::write(&zip_path, &zip_bytes).unwrap();
        let manifest_path = dir.join("widscan58_esp32c5.json");
        let manifest = json!({"builds": [{"chipFamily": "ESP32-C5",
            "parts": [{"path": "missing_app.bin", "offset": 0}]}]});
        std::fs::write(&manifest_path, manifest.to_string()).unwrap();
        let pkg = load_package(manifest_path.to_str().unwrap(), None).unwrap();
        assert!(pkg.fallback_src.as_deref().unwrap().ends_with("widscan58_esp32c5.zip"));
        assert_eq!(pkg.name, "fpvgate");
        // a missing manifest with no .zip gives both names
        let nope = dir.join("nothing.json");
        std::fs::write(&nope, manifest.to_string()).unwrap();
        std::fs::remove_file(dir.join("nothing.zip")).ok();
        let err = load_package(nope.to_str().unwrap(), None).unwrap_err().to_string();
        assert!(err.contains("File not found") && err.contains("nothing.zip"), "{}", err);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn manifest_json_local_package_parses() {
        let dir = std::env::temp_dir().join(format!("rh_fwupd_man_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = app_image(23, "proj", "3.1", "d", "t");
        std::fs::write(dir.join("app.bin"), &app).unwrap();
        let manifest = json!({"name": "proj", "version": "3.1",
            "builds": [{"chipFamily": "ESP32-C5",
                "parts": [{"path": "app.bin", "offset": 0x10000, "sha256": sha256_hex_of(&app)}]}]});
        let mpath = dir.join("manifest.json");
        std::fs::write(&mpath, manifest.to_string()).unwrap();
        let pkg = load_package(mpath.to_str().unwrap(), None).unwrap();
        assert_eq!(pkg.parts.len(), 1);
        assert_eq!(pkg.parts[0].0, 0x10000);
        assert!(pkg.fallback_src.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn erase_source_is_a_tiny_bin() {
        let dir = std::env::temp_dir().join(format!("rh_fwupd_erase_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        assert!(is_erase_src(empty.to_str().unwrap()));
        let one = dir.join("one.bin");
        std::fs::write(&one, b"x").unwrap();
        assert!(is_erase_src(one.to_str().unwrap()));
        let two = dir.join("two.bin");
        std::fs::write(&two, b"xx").unwrap();
        assert!(!is_erase_src(two.to_str().unwrap()));
        assert!(!is_erase_src("/definitely/not/here.bin"));
        assert!(!is_erase_src("empty.hex"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn esptool_args_v4_and_v5() {
        assert_eq!(
            esptool_cmd_args("/dev/ttyUSB0", "esp32c5", "write-flash", "5.0.0", false),
            vec!["--chip", "esp32c5", "--port", "/dev/ttyUSB0", "--before", "default-reset",
                 "--after", "hard-reset", "write-flash"]
        );
        assert_eq!(
            esptool_cmd_args("/dev/ttyUSB0", "esp32c5", "write-flash", "4.8.1", false),
            vec!["--chip", "esp32c5", "--port", "/dev/ttyUSB0", "--before", "default_reset",
                 "--after", "hard_reset", "write_flash"]
        );
        assert_eq!(
            esptool_cmd_args("/dev/serial0", "esp32c5", "erase-flash", "5.0", true),
            vec!["--chip", "esp32c5", "--port", "/dev/serial0", "--before", "no-reset",
                 "--after", "watchdog-reset", "erase-flash"]
        );
        let pkg = FwPackage {
            chip_family: "ESP32-C5".into(),
            parts: vec![(0x2000, "bootloader.bin".into(), vec![1]), (0x20000, "app.bin".into(), vec![2])],
            ..Default::default()
        };
        let args = build_esptool_args("/p", &pkg, &["/tmp/0_bootloader.bin".into(), "/tmp/1_app.bin".into()], "5.0", false);
        assert_eq!(&args[args.len() - 4..], &["0x2000", "/tmp/0_bootloader.bin", "0x20000", "/tmp/1_app.bin"]);
        assert_eq!(
            build_esptool_erase_args("/p", "4.8.1", false),
            vec!["--chip", "auto", "--port", "/p", "--before", "default_reset", "--after", "hard_reset", "erase_flash"]
        );
    }

    #[test]
    fn output_filter_holds_until_connected_and_thins_progress() {
        let shown = std::cell::RefCell::new(Vec::<String>::new());
        let out = |s: &str| shown.borrow_mut().push(s.to_string());
        let mut f = EsptoolOutputFilter::new(&out, vec![("/tmp/x/0_app.bin".into(), "app.bin".into())]);
        f.feed("esptool.py v4.8.1");
        assert!(shown.borrow().is_empty(), "held until connected");
        assert!(!f.connected);
        f.feed("Connected to ESP32-C5 on /dev/ttyUSB0:");
        assert!(f.connected);
        assert_eq!(shown.borrow().len(), 2);

        f.feed("Writing at 0x00010000... (3 %)");
        f.feed("Writing at 0x00010000... (10 %)");
        f.feed("Writing at 0x00010000... (26 %)");
        let after_progress = shown.borrow().len();
        assert_eq!(after_progress, 4, "{:?}", shown.borrow());
        f.feed("Writing '/tmp/x/0_app.bin'..."); // part start resets progress + path replaced
        assert_eq!(shown.borrow().last().unwrap(), "Writing 'app.bin'...");
        f.feed("Writing at 0x0... (1 %)");
        assert!(shown.borrow().last().unwrap().contains("(1 %)"), "after a part start progress shows again");
        assert!(f.write_started);
    }

    #[test]
    fn output_filter_error_summary() {
        let out = |_: &str| {};
        let mut f = EsptoolOutputFilter::new(&out, Vec::new());
        f.feed("Connecting...");
        f.feed("A fatal error occurred: Failed to connect to ESP32: No serial data received");
        assert!(f.error_summary().contains("fatal error"));
        let mut f = EsptoolOutputFilter::new(&out, Vec::new());
        f.feed("warning: something odd");
        f.feed("Note: error-like text");
        f.feed("plain line");
        assert_eq!(f.error_summary(), "plain line");
    }

    #[test]
    fn progress_pct_extraction() {
        assert_eq!(progress_pct("Writing at 0x00010000... (12 %)"), Some(12.0));
        assert_eq!(progress_pct("Writing at 0x0 (12.5%)"), Some(12.5));
        assert_eq!(progress_pct("no percent here"), None);
        assert_eq!(progress_pct("50%"), Some(50.0));
    }

    #[test]
    fn find_prefixed_substring_parses_fw_strings() {
        let mut data = b"junk".to_vec();
        data.extend_from_slice(b"FIRMWARE_VERSION: 2.1.0\0");
        data.extend_from_slice(b"FIRMWARE_PROCTYPE: STM32F1\0");
        assert_eq!(
            find_prefixed_substring(&data, FW_VERSION_PREFIXSTR, 16),
            Some("2.1.0".to_string())
        );
        assert_eq!(
            find_prefixed_substring(&data, FW_PROCTYPE_PREFIXSTR, 16),
            Some("STM32F1".to_string())
        );
        let long = b"FIRMWARE_VERSION: a-string-that-is-way-too-long\0";
        assert_eq!(find_prefixed_substring(long, FW_VERSION_PREFIXSTR, 16), None);
    }

    #[test]
    fn default_fw_pathname_rules() {
        let sel = FwupdSelection {
            port: "/dev/x".into(),
            fw_type: FWUPD_TYPE_ESP32.into(),
            ..Default::default()
        };
        assert_eq!(default_fw_pathname(Some(&sel), None, false), Some("firmware/widscan58_esp32c5.zip"));
        let sel_s32 = FwupdSelection {
            port: "/dev/x".into(),
            fw_type: FWUPD_TYPE_S32BPILL.into(),
            ..Default::default()
        };
        assert_eq!(default_fw_pathname(Some(&sel_s32), Some("Widscan58-x"), false), None);
        assert_eq!(default_fw_pathname(None, Some("Widscan58-ESP32C5"), false), Some("firmware/widscan58_esp32c5.zip"));
        assert_eq!(default_fw_pathname(None, Some("c5zero"), false), Some("firmware/widscan58_esp32c5.zip"));
        assert_eq!(default_fw_pathname(None, Some("STM32F1"), false), None);
        assert_eq!(default_fw_pathname(None, None, true), Some("firmware/widscan58_esp32c5.zip"));
        assert_eq!(default_fw_pathname(None, None, false), None);
    }

    #[test]
    fn raspberry_pi_and_uart_helpers_do_not_panic() {
        let _ = is_raspberry_pi();
        assert!(!is_module_port("/dev/rh-not-a-port-xyz"));
        assert!(!has_esp32_rom_output("/dev/rh-not-a-port-xyz", 0.0));
        assert!(port_access_denied_msg("/dev/rh-not-a-port-xyz").is_none());
    }
}
