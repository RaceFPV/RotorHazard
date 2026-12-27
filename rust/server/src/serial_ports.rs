//! Serial-port discovery for the "List Ports" popups and the firmware-update
//! flow (util/SerialPortInfo.py + esp32flasher.py's port helpers).
//!
//! Ports are never opened here: opening a port toggles DTR on many
//! USB-serial adapters, which resets Arduino-based nodes.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Espressif's USB vendor id (native USB of an ESP32 chip)
pub const ESPRESSIF_USB_VID: u16 = 0x303A;
/// an ESP32 without firmware keeps restarting, so its USB port comes and goes
const RECENT_ESPRESSIF_SECS: f64 = 30.0;
/// time to keep checking for a port that is expected but missing
const PORT_RECHECK_SECS: f64 = 2.0;
const PORT_RECHECK_INTERVAL_SECS: f64 = 0.2;

fn recent_espressif_ports() -> &'static Mutex<HashMap<String, Instant>> {
    static RECENT: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    RECENT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// SerialPortInfo._norm_key: a key for comparing port names (resolves
/// symlinks on POSIX, upper-cases Windows names).
pub fn norm_key(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    if cfg!(windows) {
        let mut p = path.to_uppercase();
        if let Some(rest) = p.strip_prefix("\\\\.\\") {
            p = rest.to_string();
        }
        p
    } else {
        std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string())
    }
}

/// One serial port visible to the server process (a pyserial ListPortInfo).
#[derive(Clone, Debug, Default)]
pub struct PortInfo {
    pub device: String,
    pub description: Option<String>,
    pub hwid: Option<String>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial_number: Option<String>,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub location: Option<String>,
}

/// The serial ports visible to the server process (pyserial's list_ports.comports()).
/// None when enumeration is unavailable.
pub fn comports() -> Option<Vec<PortInfo>> {
    let ports = serialport::available_ports().ok()?;
    let now = Instant::now();
    let mut out = Vec::new();
    for p in ports {
        let mut info = PortInfo {
            device: p.port_name.clone(),
            ..Default::default()
        };
        if let serialport::SerialPortType::UsbPort(usb) = &p.port_type {
            info.vid = Some(usb.vid);
            info.pid = Some(usb.pid);
            info.serial_number = usb.serial_number.clone();
            info.manufacturer = usb.manufacturer.clone();
            info.product = usb.product.clone();
            info.description = usb.product.clone().or_else(|| usb.manufacturer.clone());
            let mut hwid = format!("USB VID:PID={:04X}:{:04X}", usb.vid, usb.pid);
            if let Some(sn) = &usb.serial_number {
                if !sn.is_empty() {
                    hwid.push_str(&format!(" SER={}", sn));
                }
            }
            info.hwid = Some(hwid);
            if usb.vid == ESPRESSIF_USB_VID {
                recent_espressif_ports()
                    .lock()
                    .unwrap()
                    .insert(norm_key(&p.port_name), now);
            }
        }
        out.push(info);
    }
    Some(out)
}

fn comports_with_recheck() -> Option<Vec<PortInfo>> {
    let port_infos = comports()?;
    let mut found: HashMap<String, PortInfo> = port_infos
        .iter()
        .map(|p| (norm_key(&p.device), p.clone()))
        .collect();
    let deadline = Instant::now() + Duration::from_secs_f64(PORT_RECHECK_SECS);
    loop {
        let now = Instant::now();
        let recent = recent_espressif_ports().lock().unwrap().clone();
        let missing = recent.iter().any(|(key, seen)| {
            now.duration_since(*seen).as_secs_f64() < RECENT_ESPRESSIF_SECS
                && !found.contains_key(key)
        });
        if !missing || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_secs_f64(PORT_RECHECK_INTERVAL_SECS));
        for p in comports().unwrap_or_default() {
            found.entry(norm_key(&p.device)).or_insert(p);
        }
    }
    let mut list: Vec<PortInfo> = found.into_values().collect();
    list.sort_by(|a, b| a.device.cmp(&b.device));
    Some(list)
}

/// Returns True if the device name is an on-board UART name: /dev/ttyS* or /dev/ttyAMA*
/// on Linux, cu.* on macOS.
fn is_host_uart_name(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    if let Some(rest) = name.strip_prefix("ttyAMA") {
        return digits(rest);
    }
    if let Some(rest) = name.strip_prefix("ttyS") {
        return digits(rest);
    }
    false
}

#[allow(dead_code)]
fn is_onboard_uart_name(name: &str) -> bool {
    if is_host_uart_name(name) {
        return true;
    }
    if let Some(rest) = name.strip_prefix("serial") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    false
}

/// esp32flasher.is_host_uart_port: True if the serial port is an on-board
/// (host) UART such as /dev/serial0 on a Raspberry Pi.
pub fn is_host_uart_port(port: &str) -> bool {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return false;
    }
    let port = port.trim();
    if port.is_empty() {
        return false;
    }
    let resolved = std::fs::canonicalize(port).unwrap_or_else(|_| std::path::PathBuf::from(port));
    let name = resolved
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    is_host_uart_name(&name)
}

/// is_onboard_uart_port: True if the serial port is an on-board UART by
/// name (so it does not need to be present).
#[allow(dead_code)]
pub fn is_onboard_uart_port(port: &str) -> bool {
    let port = port.trim();
    let resolved = std::fs::canonicalize(port).unwrap_or_else(|_| std::path::PathBuf::from(port));
    let name = Path::new(port)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rname = resolved
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    is_onboard_uart_name(&name) || is_onboard_uart_name(&rname)
}

/// Returns True if the given device is a Linux on-board UART device node
/// (/dev/ttySN) with no hardware behind it (its sysfs 'type' is 0).
fn is_absent_linux_uart(device: &str) -> bool {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return false;
    }
    let name = Path::new(device)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_host_uart_name(&name) || name.starts_with("ttyAMA") {
        return false;
    }
    match std::fs::read_to_string(format!("/sys/class/tty/{}/type", name)) {
        Ok(t) => t.trim() == "0",
        Err(_) => false,
    }
}

fn port_present_now(port: &str) -> bool {
    if !cfg!(windows) {
        let p = port.trim();
        return !p.is_empty() && Path::new(p).exists();
    }
    match comports() {
        Some(ports) => {
            let key = norm_key(port);
            ports.iter().any(|p| norm_key(&p.device) == key)
        }
        None => false,
    }
}

/// Returns True if the given serial port currently exists (without opening it);
/// a missing port is checked again for up to 'wait_secs'.
pub fn port_present(port: &str, wait_secs: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    loop {
        if port_present_now(port) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs_f64(PORT_RECHECK_INTERVAL_SECS));
    }
}

/// Returns True if the given serial port is the native USB port of an
/// Espressif chip (such as an ESP32-C5), without opening it.
pub fn is_espressif_usb_port(port: &str, wait_secs: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    loop {
        let Some(port_infos) = comports() else {
            return false;
        };
        let key = norm_key(port);
        for info in &port_infos {
            if norm_key(&info.device) == key {
                return info.vid == Some(ESPRESSIF_USB_VID);
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs_f64(PORT_RECHECK_INTERVAL_SECS));
    }
}

/// Permission state of a serial port for the server process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessDenied {
    /// adding the user to a group would not give access
    Denied,
    /// adding the user to the group would give access
    AddToGroup { user: String, group: String },
}

#[cfg(unix)]
fn proc_status_numbers(key: &str) -> Vec<u32> {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
                .collect();
        }
    }
    Vec::new()
}

#[cfg(unix)]
fn my_fs_uid() -> Option<u32> {
    proc_status_numbers("Uid:").get(3).copied()
}

#[cfg(unix)]
fn my_group_ids() -> Vec<u32> {
    let mut groups = proc_status_numbers("Groups:");
    if let Some(egid) = proc_status_numbers("Gid:").get(1) {
        groups.push(*egid);
    }
    groups
}

#[cfg(unix)]
fn name_for_id(path: &str, want_id: u32) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 3 {
            continue;
        }
        if fields[2].trim() == want_id.to_string() {
            return Some(fields[0].to_string());
        }
    }
    None
}

/// The access check (mode bits) for a POSIX file, given the process identity.
#[cfg(unix)]
fn access_allows(euid: u32, groups: &[u32], file_uid: u32, file_gid: u32, mode: u32) -> bool {
    if euid == 0 {
        return true;
    }
    if file_uid == euid && (mode & 0o600) == 0o600 {
        return true;
    }
    if groups.contains(&file_gid) && (mode & 0o060) == 0o060 {
        return true;
    }
    (mode & 0o006) == 0o006
}

/// port_access_denied_info: None unless the given serial port exists and is
/// not readable and writable by the server process (POSIX only).
#[cfg(unix)]
pub fn port_access_denied_info(port: &str) -> Option<AccessDenied> {
    use std::os::unix::fs::MetadataExt;
    let port = port.trim();
    let meta = std::fs::metadata(port).ok()?;
    let euid = my_fs_uid().unwrap_or(0);
    let groups = my_group_ids();
    if access_allows(euid, &groups, meta.uid(), meta.gid(), meta.mode()) {
        return None;
    }
    let mode = meta.mode();
    let gid = meta.gid();
    if (mode & 0o060) == 0o060 && gid != 0 && !groups.contains(&gid) {
        if let (Some(user), Some(group)) = (
            name_for_id("/etc/passwd", euid),
            name_for_id("/etc/group", gid),
        ) {
            return Some(AccessDenied::AddToGroup { user, group });
        }
    }
    Some(AccessDenied::Denied)
}

#[cfg(not(unix))]
pub fn port_access_denied_info(_port: &str) -> Option<AccessDenied> {
    None
}

/// Returns {real_device_path: [alias, ...]} for serial-port symlinks (POSIX).
#[cfg(not(windows))]
fn collect_posix_aliases() -> HashMap<String, Vec<String>> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    let mut add = |link_path: &str| {
        let p = Path::new(link_path);
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if !meta.file_type().is_symlink() {
            return;
        }
        let Ok(target) = std::fs::canonicalize(p) else {
            return;
        };
        let name = target
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with("tty")
            || name.starts_with("cu.")
            || name.starts_with("rfcomm")
            || name.starts_with("serial")
        {
            let key = target.to_string_lossy().into_owned();
            let list = aliases.entry(key).or_default();
            if !list.iter().any(|a| a == link_path) {
                list.push(link_path.to_string());
            }
        }
    };
    for dir in ["/dev/serial/by-id", "/dev/serial/by-path"] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut names: Vec<String> = rd
                .flatten()
                .map(|e| e.path().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for n in names {
                add(&n);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir("/dev") {
        let mut paths: Vec<String> = rd
            .flatten()
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        paths.sort();
        for p in paths {
            add(&p);
        }
    }
    aliases
}

/// list_serial_ports: a dict describing the serial ports available to this
/// process: pyserial (bool), ports (list), configured_missing (list).
/// 'open_ports' is {port: connected} for the ports in use (network ports
/// are not supported here and are ignored).
pub fn list_serial_ports(configured_ports: &[String], _open_ports: &HashMap<String, bool>) -> Value {
    let configured: Vec<String> = configured_ports
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let configured_keys: HashMap<String, String> = configured
        .iter()
        .map(|p| (norm_key(p), p.clone()))
        .collect();

    let port_infos_opt = comports_with_recheck();
    let pyserial = port_infos_opt.is_some();
    let port_infos = port_infos_opt.unwrap_or_default();
    #[cfg(not(windows))]
    let aliases = collect_posix_aliases();
    #[cfg(windows)]
    let aliases: HashMap<String, Vec<String>> = HashMap::new();

    let mut ports: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let make_entry = |device: &str, pinfo: Option<&PortInfo>| -> (String, Value) {
        let key = norm_key(device);
        let alias_list: Vec<String> = aliases.get(&key).cloned().unwrap_or_default();
        let by_id: Vec<&String> = alias_list
            .iter()
            .filter(|a| a.starts_with("/dev/serial/by-id/"))
            .collect();
        let by_path: Vec<&String> = alias_list
            .iter()
            .filter(|a| a.starts_with("/dev/serial/by-path/"))
            .collect();
        let serial_n: Vec<&String> = alias_list
            .iter()
            .filter(|a| {
                a.strip_prefix("/dev/serial")
                    .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
                    .unwrap_or(false)
            })
            .collect();
        let serial_number = pinfo.and_then(|p| p.serial_number.clone());
        let recommended = if !by_id.is_empty() && serial_number.is_some() {
            by_id[0].clone()
        } else if !by_path.is_empty() {
            by_path[0].clone()
        } else if !by_id.is_empty() {
            by_id[0].clone()
        } else if !serial_n.is_empty() {
            serial_n[0].clone()
        } else {
            device.to_string()
        };
        let entry = json!({
            "device": device,
            "aliases": alias_list,
            "description": pinfo.and_then(|p| p.description.clone()),
            "hwid": pinfo.and_then(|p| p.hwid.clone()),
            "manufacturer": pinfo.and_then(|p| p.manufacturer.clone()),
            "product": pinfo.and_then(|p| p.product.clone()),
            "serial_number": serial_number,
            "vid": pinfo.and_then(|p| p.vid).map(|v| format!("{:04X}", v)),
            "pid": pinfo.and_then(|p| p.pid).map(|v| format!("{:04X}", v)),
            "location": pinfo.and_then(|p| p.location.clone()),
            "recommended": recommended,
            "configured": configured_keys.get(&key).cloned(),
        });
        (key, entry)
    };

    for pinfo in &port_infos {
        let dev = pinfo.device.clone();
        if dev.is_empty() {
            continue;
        }
        let key = norm_key(&dev);
        if seen.contains(&key) {
            continue;
        }
        if is_absent_linux_uart(&dev) && !configured_keys.contains_key(&key) {
            continue;
        }
        let (key, entry) = make_entry(&dev, Some(pinfo));
        seen.insert(key);
        ports.push(entry);
    }

    // Linux: pyserial skips some on-board UARTs (e.g. /dev/ttyS0 behind
    // /dev/serial0 on Raspberry Pi); include any aliased tty device not yet listed
    if !cfg!(windows) {
        let mut targets: Vec<String> = aliases.keys().cloned().collect();
        targets.sort();
        for target in targets {
            if !seen.contains(&target) && Path::new(&target).exists() {
                let (key, entry) = make_entry(&target, None);
                seen.insert(key);
                ports.push(entry);
            }
        }
    }

    ports.sort_by(|a, b| {
        a["device"]
            .as_str()
            .unwrap_or("")
            .cmp(b["device"].as_str().unwrap_or(""))
    });

    let configured_missing: Vec<String> = configured_keys
        .iter()
        .filter(|(key, _)| !seen.contains(*key))
        .map(|(_, port)| port.clone())
        .collect();

    json!({
        "pyserial": pyserial,
        "ports": ports,
        "configured_missing": configured_missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_key_trims_and_resolves() {
        assert_eq!(norm_key(""), "");
        assert_eq!(norm_key("   "), "");
        assert!(!norm_key(" /dev/definitely-absent-port ").is_empty());
        if cfg!(windows) {
            assert_eq!(norm_key("com5"), "COM5");
            assert_eq!(norm_key("\\\\.\\COM7"), "COM7");
        }
    }

    #[test]
    fn uart_names() {
        assert!(is_host_uart_name("ttyAMA0"));
        assert!(is_host_uart_name("ttyS0"));
        assert!(is_host_uart_name("ttyS12"));
        assert!(!is_host_uart_name("ttyUSB0"));
        assert!(!is_host_uart_name("ttyS"));
        assert!(!is_host_uart_name("ttyS0x"));
        assert!(is_onboard_uart_name("serial0"));
        assert!(is_onboard_uart_name("ttyAMA0"));
        assert!(!is_onboard_uart_name("serial"));
        assert!(!is_onboard_uart_name("serialx"));
        assert!(is_onboard_uart_port("/dev/serial0") || !cfg!(windows));
        assert!(is_host_uart_port("/dev/ttyAMA0") || cfg!(windows) || cfg!(target_os = "macos"));
    }

    #[test]
    fn list_has_expected_shape() {
        let configured = vec!["/dev/rh-not-a-port".to_string(), "".to_string()];
        let out = list_serial_ports(&configured, &HashMap::new());
        assert!(out["pyserial"].is_boolean(), "{}", out);
        assert!(out["ports"].is_array(), "{}", out);
        assert_eq!(out["configured_missing"], json!(["/dev/rh-not-a-port"]));
        for port in out["ports"].as_array().unwrap() {
            for key in [
                "device",
                "aliases",
                "description",
                "hwid",
                "manufacturer",
                "product",
                "serial_number",
                "vid",
                "pid",
                "location",
                "recommended",
                "configured",
            ] {
                assert!(port.get(key).is_some(), "port entry missing {}: {}", key, port);
            }
            assert!(port["aliases"].is_array());
        }
    }

    #[cfg(unix)]
    #[test]
    fn access_check_uses_mode_bits() {
        // root can do anything
        assert!(access_allows(0, &[], 1000, 20, 0o660));
        // owner rw
        assert!(access_allows(1000, &[1000], 1000, 20, 0o660));
        assert!(!access_allows(1001, &[1001], 1000, 20, 0o600));
        // group rw
        assert!(access_allows(1001, &[20], 1000, 20, 0o660));
        assert!(!access_allows(1001, &[30], 1000, 20, 0o660));
        // other rw
        assert!(access_allows(1001, &[30], 1000, 20, 0o666));
        assert!(!access_allows(1001, &[30], 1000, 20, 0o644));
    }

    #[cfg(unix)]
    #[test]
    fn name_for_id_reads_passwd_style_files() {
        let dir = std::env::temp_dir().join(format!("rh_sp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("passwd");
        std::fs::write(&path, "root:x:0:0:root:/root:/bin/sh\ndialout:x:20:\n").unwrap();
        assert_eq!(name_for_id(path.to_str().unwrap(), 20), Some("dialout".to_string()));
        assert_eq!(name_for_id(path.to_str().unwrap(), 999), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn espressif_usb_port_is_false_for_a_missing_port() {
        assert!(!is_espressif_usb_port("/dev/rh-no-such-port", 0.0));
    }
}
