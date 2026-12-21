//! Controller discovery, battery telemetry, Bluetooth power-off, and HID slot reordering.

use crate::config::AppConfig;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tracing::{debug, info};
use zbus::Connection;
use zbus::fdo::PropertiesProxy;
use zbus::names::InterfaceName;
use zbus::zvariant::Value;

pub const PROC_INPUT_DEVICES: &str = "/proc/bus/input/devices";
const SYS_POWER_SUPPLY: &str = "/sys/class/power_supply";
const SYS_HID_DEVICES: &str = "/sys/bus/hid/devices";

const EXCLUDED_NAME_TOKENS: &[&str] = &[
    "motion sensors",
    "touchpad",
    "accelerometer",
    "gyro",
    "consumer control",
    "system control",
    "system multi axis",
    "multi axis",
    "keyboard",
    "mouse",
];

#[derive(Debug, Clone, Serialize)]
pub struct ControllerInfo {
    pub slot: usize,
    pub js_index: u32,
    pub js_dev: String,
    pub event_dev: Option<String>,
    pub name: String,
    pub raw_name: String,
    pub icon: String,
    pub mac: String,
    pub connection: String,
    pub bus: String,
    pub vendor: String,
    pub product: String,
    pub hid_id: Option<String>,
    pub hid_driver: Option<String>,
    pub battery_percent: Option<u8>,
    pub battery_status: String,
    pub connected_since: f64,
    pub session_seconds: u64,
}

impl ControllerInfo {
    /// Stable unique key across reorders/polls.
    pub fn identifier(&self) -> &str {
        if !self.mac.is_empty() {
            &self.mac
        } else if let Some(ref hid) = self.hid_id {
            hid
        } else {
            &self.js_dev
        }
    }

    pub fn is_bluetooth(&self) -> bool {
        self.connection == "BT"
    }

    pub fn is_charging(&self) -> bool {
        self.battery_status.eq_ignore_ascii_case("charging")
    }

    pub fn is_full(&self) -> bool {
        self.battery_status.eq_ignore_ascii_case("full")
    }

    pub fn session_seconds_at(&self, now: f64) -> u64 {
        let diff = now - self.connected_since;
        if diff <= 0.0 { 0 } else { diff as u64 }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionResult {
    pub ok: bool,
    pub message: String,
    pub code: String,
}

impl ActionResult {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            code: "ok".to_string(),
        }
    }

    pub fn err(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            code: code.into(),
        }
    }
}

pub fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Format duration cleanly (e.g. `<1m`, `14m`, `1h 05m`).
pub fn format_duration(seconds: u64) -> String {
    if seconds < 60 {
        return "<1m".to_string();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    let rem_min = minutes % 60;
    format!("{hours}h {rem_min:02}m")
}

fn read_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn parse_proc_input_blocks(text: &str) -> Vec<HashMap<String, String>> {
    let mut blocks = Vec::new();
    let mut current: HashMap<String, String> = HashMap::new();

    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b':' {
            let key = &line[..1];
            let val = line[3..].trim();
            if key == "B" {
                if let Some((subkey, subval)) = val.split_once('=') {
                    current.insert(
                        format!("B_{}", subkey.trim().to_ascii_uppercase()),
                        subval.trim().to_string(),
                    );
                }
            } else {
                current.insert(key.to_string(), val.to_string());
            }
        }
    }

    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

fn has_any_bit_in_range(words_le: &[usize], start_bit: usize, end_bit_inclusive: usize) -> bool {
    let bits_per_word = usize::BITS as usize;
    for bit in start_bit..=end_bit_inclusive {
        let word_idx = bit / bits_per_word;
        let bit_off = bit % bits_per_word;
        if let Some(&word) = words_le.get(word_idx)
            && ((word >> bit_off) & 1) != 0
        {
            return true;
        }
    }
    false
}

/// Return true if a `/proc/bus/input/devices` `KEY` bitmap includes joystick/gamepad buttons.
fn has_gamepad_key_bits(key_bitmap: &str) -> bool {
    let mut words_be: Vec<usize> = Vec::new();
    for token in key_bitmap.split_whitespace() {
        match usize::from_str_radix(token, 16) {
            Ok(w) => words_be.push(w),
            Err(_) => return false,
        }
    }
    if words_be.is_empty() {
        return false;
    }
    words_be.reverse();

    // BTN_JOYSTICK..=BTN_THUMBR (0x120..=0x13f)
    // BTN_DPAD_* (0x220..=0x223)
    // BTN_TRIGGER_HAPPY* (0x2c0..=0x2e7)
    has_any_bit_in_range(&words_be, 0x120, 0x13f)
        || has_any_bit_in_range(&words_be, 0x220, 0x223)
        || has_any_bit_in_range(&words_be, 0x2c0, 0x2e7)
}

fn extract_handler_index(handlers: &str, prefix: &str) -> Option<u32> {
    let list = handlers.strip_prefix("Handlers=").unwrap_or(handlers);
    for token in list.split_whitespace() {
        if let Some(rest) = token.strip_prefix(prefix)
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(num) = rest.parse::<u32>()
        {
            return Some(num);
        }
    }
    None
}

fn extract_quoted_name(n_line: &str) -> Option<String> {
    let start = n_line.find("Name=\"")? + "Name=\"".len();
    let rest = &n_line[start..];
    let end = rest.rfind('"')?;
    Some(rest[..end].to_string())
}

fn is_primary_gamepad(block: &HashMap<String, String>) -> bool {
    let handlers = block.get("H").map(|s| s.as_str()).unwrap_or("");
    if extract_handler_index(handlers, "js").is_none() {
        return false;
    }

    let name_lower = block
        .get("N")
        .and_then(|n| extract_quoted_name(n))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if EXCLUDED_NAME_TOKENS
        .iter()
        .any(|tok| name_lower.contains(tok))
    {
        return false;
    }

    // When capability bitmaps are present, require genuine joystick/gamepad button capabilities
    // so non-gamepad HID interfaces (e.g. 2.4G keyboard dongles) are ignored.
    if block.contains_key("B_KEY") || block.contains_key("B_EV") {
        let key_bitmap = block.get("B_KEY").map(|s| s.as_str()).unwrap_or("");
        if key_bitmap.is_empty() || !has_gamepad_key_bits(key_bitmap) {
            return false;
        }
    }

    true
}

fn is_hex4(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_hid_id(seg: &str) -> bool {
    // Format: XXXX:XXXX:XXXX.XXXX (19 bytes)
    let b = seg.as_bytes();
    b.len() == 19
        && b[4] == b':'
        && b[9] == b':'
        && b[14] == b'.'
        && is_hex4(&seg[0..4])
        && is_hex4(&seg[5..9])
        && is_hex4(&seg[10..14])
        && is_hex4(&seg[15..19])
}

fn is_valid_mac(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 17 {
        return false;
    }
    for i in 0..17 {
        if i % 3 == 2 {
            if b[i] != b':' {
                return false;
            }
        } else if !b[i].is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn extract_hid_info(sysfs_rel: &str) -> (Option<String>, Option<String>, Option<PathBuf>) {
    let hid_id = match sysfs_rel.split('/').find(|seg| is_hid_id(seg)) {
        Some(seg) => seg.to_string(),
        None => return (None, None, None),
    };

    let hid_link = Path::new(SYS_HID_DEVICES).join(&hid_id);
    let hid_dir = if hid_link.exists() {
        fs::canonicalize(&hid_link).ok().or(Some(hid_link))
    } else if let Some(idx) = sysfs_rel.find(&hid_id) {
        let rel = sysfs_rel[..idx + hid_id.len()].trim_start_matches('/');
        let direct = Path::new("/sys").join(rel);
        if direct.exists() { Some(direct) } else { None }
    } else {
        None
    };

    let mut driver: Option<String> = None;
    if let Some(ref dir) = hid_dir {
        let driver_link = dir.join("driver");
        if driver_link.is_symlink() {
            driver = fs::canonicalize(&driver_link)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
        } else if let Some(uevent) = read_text(&dir.join("uevent")) {
            for uline in uevent.lines() {
                if let Some(drv) = uline.strip_prefix("DRIVER=") {
                    driver = Some(drv.trim().to_string());
                    break;
                }
            }
        }
    }

    (Some(hid_id), driver, hid_dir)
}

fn read_battery_from_dir(ps_dir: &Path) -> (Option<u8>, String) {
    let cap_str = read_text(&ps_dir.join("capacity"));
    let status = read_text(&ps_dir.join("status")).unwrap_or_else(|| "Unknown".to_string());
    let capacity = cap_str.and_then(|s| s.parse::<i32>().ok()).map(|v| {
        v.clamp(0, 100) as u8
    });
    (capacity, status)
}

async fn read_bluez_battery_percent(sys_conn: Option<&Connection>, mac: &str) -> Option<u8> {
    let owned_conn;
    let conn = match sys_conn {
        Some(c) => c,
        None => {
            owned_conn = Connection::system().await.ok()?;
            &owned_conn
        }
    };

    let dev_path = format!("/org/bluez/hci0/dev_{}", mac.to_ascii_uppercase().replace(':', "_"));
    let proxy = PropertiesProxy::builder(conn)
        .destination("org.bluez")
        .ok()?
        .path(dev_path)
        .ok()?
        .build()
        .await
        .ok()?;

    let iface = InterfaceName::from_static_str("org.bluez.Battery1").ok()?;
    let val = proxy.get(iface, "Percentage").await.ok()?;
    u8::try_from(val).ok()
}

async fn read_battery(
    hid_dir: Option<&Path>,
    mac: &str,
    sys_conn: Option<&Connection>,
    allow_bluez_fallback: bool,
) -> (Option<u8>, String) {
    // 1. Direct child power_supply inside the HID device sysfs directory
    if let Some(dir) = hid_dir {
        let ps_root = dir.join("power_supply");
        if ps_root.is_dir()
            && let Ok(entries) = fs::read_dir(&ps_root)
        {
            let mut children: Vec<PathBuf> =
                entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
            children.sort();
            for child in children {
                let (cap, st) = read_battery_from_dir(&child);
                if cap.is_some() || st != "Unknown" {
                    return (cap, st);
                }
            }
        }
    }

    // 2. Match /sys/class/power_supply/* by MAC address
    let sys_ps = Path::new(SYS_POWER_SUPPLY);
    if !mac.is_empty()
        && sys_ps.is_dir()
        && let Ok(entries) = fs::read_dir(sys_ps)
    {
        let mac_lower = mac.to_ascii_lowercase();
        let mut children: Vec<PathBuf> =
            entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        children.sort();
        for child in children {
            let fname = child
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if fname.contains(&mac_lower) {
                let (cap, st) = read_battery_from_dir(&child);
                if cap.is_some() || st != "Unknown" {
                    return (cap, st);
                }
            }
        }
    }

    // 3. Optional BlueZ org.bluez.Battery1 fallback for generic BLE gamepads
    if allow_bluez_fallback
        && !mac.is_empty()
        && let Some(cap) = read_bluez_battery_percent(sys_conn, mac).await
    {
        return (Some(cap), "Discharging".to_string());
    }

    (None, "Unknown".to_string())
}

fn estimate_connected_since(hid_dir: Option<&Path>, js_dev: &str, now: f64) -> f64 {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
    if let Some(dir) = hid_dir {
        candidates.push(dir.to_path_buf());
    }
    candidates.push(PathBuf::from(js_dev));

    for path in candidates {
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
        {
            return dur.as_secs_f64();
        }
    }
    now
}

fn extract_ident_field(ident: &str, key: &str) -> String {
    for token in ident.split_whitespace() {
        if let Some(val) = token.strip_prefix(key) {
            return val.to_ascii_lowercase();
        }
    }
    String::new()
}

pub async fn discover_controllers(
    cfg: &AppConfig,
    session_starts: Option<&HashMap<String, f64>>,
    sys_conn: Option<&Connection>,
) -> Vec<ControllerInfo> {
    discover_controllers_from(
        cfg,
        Path::new(PROC_INPUT_DEVICES),
        session_starts,
        sys_conn,
        true,
    )
    .await
}

pub async fn discover_controllers_from(
    cfg: &AppConfig,
    proc_input_path: &Path,
    session_starts: Option<&HashMap<String, f64>>,
    sys_conn: Option<&Connection>,
    allow_bluez_fallback: bool,
) -> Vec<ControllerInfo> {
    let raw_text = match read_text(proc_input_path) {
        Some(t) if !t.is_empty() => t,
        _ => return Vec::new(),
    };

    let now = now_epoch_secs();
    let mut found: Vec<ControllerInfo> = Vec::new();

    for block in parse_proc_input_blocks(&raw_text) {
        if !is_primary_gamepad(&block) {
            continue;
        }

        let handlers = block.get("H").map(|s| s.as_str()).unwrap_or("");
        let Some(js_index) = extract_handler_index(handlers, "js") else {
            continue;
        };
        let js_dev = format!("/dev/input/js{js_index}");
        let event_dev =
            extract_handler_index(handlers, "event").map(|ev| format!("/dev/input/event{ev}"));

        let ident = block.get("I").map(|s| s.as_str()).unwrap_or("");
        let bus = extract_ident_field(ident, "Bus=");
        let vendor = extract_ident_field(ident, "Vendor=");
        let product = extract_ident_field(ident, "Product=");
        let raw_name = block
            .get("N")
            .and_then(|n| extract_quoted_name(n))
            .unwrap_or_else(|| format!("Controller {js_index}"));

        let is_virtual = raw_name.starts_with("UziGamepad Virtual");
        let connection = if is_virtual {
            "Virtual"
        } else if bus == "0005" {
            "BT"
        } else {
            "USB"
        }
        .to_string();

        let uniq_raw = block
            .get("U")
            .and_then(|u| u.strip_prefix("Uniq="))
            .map(str::trim)
            .unwrap_or("");
        let mac = if is_valid_mac(uniq_raw) {
            uniq_raw.to_ascii_uppercase()
        } else {
            String::new()
        };

        let sysfs_rel = block
            .get("S")
            .and_then(|s| s.strip_prefix("Sysfs="))
            .map(str::trim)
            .unwrap_or("");
        let (hid_id, hid_driver, hid_dir) = extract_hid_info(sysfs_rel);

        let (battery_percent, battery_status) = if is_virtual {
            (None, "Phone".to_string())
        } else {
            read_battery(hid_dir.as_deref(), &mac, sys_conn, allow_bluez_fallback).await
        };

        let mut profile = cfg.get_profile(&mac, &raw_name);
        if is_virtual && profile.icon == "🎮" {
            profile.icon = "📱".to_string();
        }
        let key = if !mac.is_empty() {
            mac.clone()
        } else if let Some(ref hid) = hid_id {
            hid.clone()
        } else {
            js_dev.clone()
        };

        let connected_since = session_starts
            .and_then(|m| m.get(&key).copied())
            .unwrap_or_else(|| estimate_connected_since(hid_dir.as_deref(), &js_dev, now));

        let session_seconds = if now > connected_since {
            (now - connected_since) as u64
        } else {
            0
        };

        found.push(ControllerInfo {
            slot: 0,
            js_index,
            js_dev,
            event_dev,
            name: profile.name,
            raw_name,
            icon: profile.icon,
            mac,
            connection,
            bus,
            vendor,
            product,
            hid_id,
            hid_driver,
            battery_percent,
            battery_status,
            connected_since,
            session_seconds,
        });
    }

    found.sort_by_key(|c| c.js_index);
    for (idx, ctrl) in found.iter_mut().enumerate() {
        ctrl.slot = idx + 1;
    }
    found
}

/// Match a controller by slot (`1`, `p1`), MAC, js device, or case-insensitive name substring.
pub fn find_controller<'a>(
    controllers: &'a [ControllerInfo],
    query: &str,
) -> Option<&'a ControllerInfo> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }

    // Exact slot match: "1" or "p1"
    let slot_q = q
        .strip_prefix('p')
        .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(&q);
    if !slot_q.is_empty()
        && slot_q.bytes().all(|b| b.is_ascii_digit())
        && let Ok(slot_num) = slot_q.parse::<usize>()
        && let Some(c) = controllers.iter().find(|c| c.slot == slot_num)
    {
        return Some(c);
    }

    if let Some(c) = controllers.iter().find(|c| {
        let base = Path::new(&c.js_dev)
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        c.mac.eq_ignore_ascii_case(&q) || c.js_dev.eq_ignore_ascii_case(&q) || base == q
    }) {
        return Some(c);
    }

    controllers.iter().find(|c| {
        c.name.to_ascii_lowercase().contains(&q) || c.raw_name.to_ascii_lowercase().contains(&q)
    })
}

/// Core pure decision logic for BlueZ Adapter1.Connectable guard.
pub fn should_enable_connectable(powered: bool, connectable: bool) -> bool {
    powered && !connectable
}

/// Ensure BlueZ `Adapter1.Connectable` (Page Scan) is enabled while `Powered` is `true`.
///
/// BlueZ 5.8x may start up or drop `Connectable=false` after discoverable timeouts,
/// preventing paired PlayStation controllers from reconnecting via the PS button.
/// Leaves `Discoverable` untouched and never powers on a turned-off adapter.
/// Returns `true` if `Connectable` was flipped from `false` -> `true`.
pub async fn ensure_bluetooth_connectable(
    sys_conn: Option<&Connection>,
    adapter_path: &str,
) -> bool {
    let owned_conn;
    let conn = match sys_conn {
        Some(c) => c,
        None => match Connection::system().await {
            Ok(c) => {
                owned_conn = c;
                &owned_conn
            }
            Err(e) => {
                debug!("ensure_bluetooth_connectable skipped (no system bus): {}", e);
                return false;
            }
        },
    };

    let proxy = match PropertiesProxy::builder(conn)
        .destination("org.bluez")
        .and_then(|b| b.path(adapter_path))
    {
        Ok(b) => match b.build().await {
            Ok(p) => p,
            Err(e) => {
                debug!("ensure_bluetooth_connectable skipped on {}: {}", adapter_path, e);
                return false;
            }
        },
        Err(e) => {
            debug!("ensure_bluetooth_connectable invalid path {}: {}", adapter_path, e);
            return false;
        }
    };

    let iface = InterfaceName::from_static_str("org.bluez.Adapter1").expect("valid iface");
    let powered = match proxy.get(iface.clone(), "Powered").await {
        Ok(v) => bool::try_from(v).unwrap_or(false),
        Err(e) => {
            debug!("ensure_bluetooth_connectable failed reading Powered: {}", e);
            return false;
        }
    };
    if !powered {
        return false;
    }

    let connectable = match proxy.get(iface.clone(), "Connectable").await {
        Ok(v) => bool::try_from(v).unwrap_or(true),
        Err(e) => {
            debug!("ensure_bluetooth_connectable failed reading Connectable: {}", e);
            return false;
        }
    };

    if !should_enable_connectable(powered, connectable) {
        return false;
    }

    match proxy.set(iface, "Connectable", Value::Bool(true)).await {
        Ok(()) => {
            info!(
                "Re-enabled BlueZ Adapter1.Connectable (Page Scan) on {}",
                adapter_path
            );
            true
        }
        Err(e) => {
            debug!(
                "ensure_bluetooth_connectable failed setting Connectable on {}: {}",
                adapter_path, e
            );
            false
        }
    }
}

/// Disconnect (and power off) a Bluetooth controller via BlueZ D-Bus, with `bluetoothctl` fallback.
pub async fn disconnect_bluetooth(mac: &str, sys_conn: Option<&Connection>) -> ActionResult {
    if mac.is_empty() {
        return ActionResult::err("Controller has no Bluetooth MAC address.", "no_mac");
    }

    let norm_mac = mac.to_ascii_uppercase();
    let dev_path = format!("/org/bluez/hci0/dev_{}", norm_mac.replace(':', "_"));

    // 1. Preferred: direct BlueZ SystemBus D-Bus call (fast, no subprocess overhead)
    let dbus_res = async {
        let owned_conn;
        let conn = match sys_conn {
            Some(c) => c,
            None => {
                owned_conn = Connection::system().await?;
                &owned_conn
            }
        };
        conn.call_method(
            Some("org.bluez"),
            dev_path.as_str(),
            Some("org.bluez.Device1"),
            "Disconnect",
            &(),
        )
        .await
    }
    .await;

    match dbus_res {
        Ok(_) => return ActionResult::ok(format!("Disconnected {norm_mac}.")),
        Err(e) => {
            debug!(
                "BlueZ D-Bus Disconnect failed for {} ({}); trying bluetoothctl",
                norm_mac, e
            );
        }
    }

    // 2. Fallback: bluetoothctl
    let fut = Command::new("bluetoothctl")
        .args(["--timeout", "8", "disconnect", &norm_mac])
        .output();

    match tokio::time::timeout(Duration::from_secs(12), fut).await {
        Ok(Ok(out)) if out.status.success() => ActionResult::ok(format!("Disconnected {norm_mac}.")),
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("exit code {:?}", out.status.code())
            };
            ActionResult::err(format!("Failed to disconnect {norm_mac}: {err}"), "bt_error")
        }
        Ok(Err(e)) => ActionResult::err(format!("Failed to disconnect {norm_mac}: {e}"), "bt_error"),
        Err(_) => ActionResult::err(
            format!("Failed to disconnect {norm_mac}: timed out"),
            "bt_error",
        ),
    }
}

/// Rebind HID drivers in the requested P1, P2, ... order without disconnecting Bluetooth.
pub async fn reorder_controllers(cfg: &AppConfig, ordered: &[&ControllerInfo]) -> ActionResult {
    if ordered.len() < 2 {
        return ActionResult::err(
            "At least two controllers are required to reorder.",
            "too_few",
        );
    }

    let helper = &cfg.reorder_helper;
    if !Path::new(helper).exists() {
        return ActionResult::err(
            format!("Reorder helper not installed ({helper}). Run scripts/install.sh first."),
            "missing_helper",
        );
    }

    let mut args: Vec<String> = Vec::with_capacity(ordered.len());
    for ctrl in ordered {
        match (&ctrl.hid_driver, &ctrl.hid_id) {
            (Some(drv), Some(hid)) if !drv.is_empty() && !hid.is_empty() => {
                args.push(format!("{drv}:{hid}"));
            }
            _ => {
                return ActionResult::err(
                    format!(
                        "Controller '{}' does not expose a rebindable HID driver.",
                        ctrl.name
                    ),
                    "unsupported_hid",
                );
            }
        }
    }

    let fut = Command::new("sudo")
        .arg("-n")
        .arg(helper)
        .args(&args)
        .output();

    let out = match tokio::time::timeout(Duration::from_secs(15), fut).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return ActionResult::err(
                format!("Failed to invoke reorder helper: {e}"),
                "helper_error",
            );
        }
        Err(_) => {
            return ActionResult::err("Reorder helper timed out.", "helper_error");
        }
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let err = if !stderr.is_empty() { stderr } else { stdout };
        if err.to_ascii_lowercase().contains("password is required") {
            return ActionResult::err(
                "Passwordless sudo rule for uzigamepad-hid-reorder is not installed. Run scripts/install.sh.",
                "sudo_required",
            );
        }
        let detail = if err.is_empty() {
            format!("{:?}", out.status.code())
        } else {
            err
        };
        return ActionResult::err(format!("Reorder failed: {detail}"), "helper_error");
    }

    let names = ordered
        .iter()
        .enumerate()
        .map(|(i, c)| format!("P{} {}", i + 1, c.name))
        .collect::<Vec<_>>()
        .join(" → ");
    ActionResult::ok(format!("Reordered controllers: {names}"))
}

/// Swap Player 1 and Player 2 slots.
pub async fn swap_p1_p2(cfg: &AppConfig, controllers: &[ControllerInfo]) -> ActionResult {
    if controllers.len() < 2 {
        return ActionResult::err(
            "Need at least 2 connected controllers to swap P1 and P2.",
            "too_few",
        );
    }
    let mut new_order: Vec<&ControllerInfo> = Vec::with_capacity(controllers.len());
    new_order.push(&controllers[1]);
    new_order.push(&controllers[0]);
    for ctrl in &controllers[2..] {
        new_order.push(ctrl);
    }
    reorder_controllers(cfg, &new_order).await
}

/// Move a specific controller to Player 1, preserving the relative order of others.
pub async fn make_player_one(
    cfg: &AppConfig,
    controllers: &[ControllerInfo],
    target: &ControllerInfo,
) -> ActionResult {
    if controllers.len() < 2 {
        return ActionResult::err("Only one controller is connected.", "too_few");
    }
    if controllers[0].identifier() == target.identifier() {
        return ActionResult::ok(format!("{} is already P1.", target.name));
    }
    let mut new_order: Vec<&ControllerInfo> = Vec::with_capacity(controllers.len());
    new_order.push(target);
    for c in controllers {
        if c.identifier() != target.identifier() {
            new_order.push(c);
        }
    }
    reorder_controllers(cfg, &new_order).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ControllerConfigEntry;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    const SAMPLE_PROC_INPUT: &str = r#"I: Bus=0005 Vendor=054c Product=09cc Version=8100
N: Name="Wireless Controller"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:09CC.0012/input/input65
U: Uniq=aa:bb:cc:dd:ee:02
H: Handlers=event17 js0 

I: Bus=0005 Vendor=054c Product=09cc Version=8100
N: Name="Wireless Controller Motion Sensors"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:09CC.0012/input/input66
U: Uniq=aa:bb:cc:dd:ee:02
H: Handlers=event18 

I: Bus=0005 Vendor=054c Product=09cc Version=8100
N: Name="Wireless Controller Touchpad"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:09CC.0012/input/input67
U: Uniq=aa:bb:cc:dd:ee:02
H: Handlers=mouse5 event19 

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name="DualSense Wireless Controller"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:0CE6.0013/input/input68
U: Uniq=aa:bb:cc:dd:ee:01
H: Handlers=event20 js1 

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name="DualSense Wireless Controller Motion Sensors"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:0CE6.0013/input/input69
U: Uniq=aa:bb:cc:dd:ee:01
H: Handlers=event21 js2 

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name="DualSense Wireless Controller"
P: Phys=usb-0000:00:14.0-1/input3
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-1/0003:054C:0CE6.0014/input/input72
U: Uniq=11:22:33:44:55:66
H: Handlers=event25 js3 
"#;

    fn test_cfg() -> AppConfig {
        let mut controllers = BTreeMap::new();
        controllers.insert(
            "AA:BB:CC:DD:EE:01".into(),
            ControllerConfigEntry {
                name: "DualSense (Black)".into(),
                icon: "⚫".into(),
            },
        );
        controllers.insert(
            "AA:BB:CC:DD:EE:02".into(),
            ControllerConfigEntry {
                name: "DualShock 4 (Green Camo)".into(),
                icon: "🟢".into(),
            },
        );
        AppConfig {
            controllers,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn discover_filters_motion_and_touchpad_and_assigns_slots() {
        let tmp = TempDir::new().unwrap();
        let proc_file = tmp.path().join("devices");
        fs::write(&proc_file, SAMPLE_PROC_INPUT).unwrap();

        let cfg = test_cfg();
        let ctrls = discover_controllers_from(&cfg, &proc_file, None, None, false).await;

        assert_eq!(ctrls.len(), 3);
        assert_eq!(
            ctrls.iter().map(|c| c.slot).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            ctrls.iter().map(|c| c.js_index).collect::<Vec<_>>(),
            vec![0, 1, 3]
        );

        assert_eq!(ctrls[0].name, "DualShock 4 (Green Camo)");
        assert_eq!(ctrls[0].connection, "BT");
        assert_eq!(ctrls[0].event_dev.as_deref(), Some("/dev/input/event17"));

        assert_eq!(ctrls[1].name, "DualSense (Black)");
        assert_eq!(ctrls[1].connection, "BT");
        assert_eq!(ctrls[1].event_dev.as_deref(), Some("/dev/input/event20"));

        assert_eq!(ctrls[2].connection, "USB");
        assert_eq!(ctrls[2].mac, "11:22:33:44:55:66");
    }

    #[tokio::test]
    async fn discover_ignores_24g_keyboard_dongle_and_non_gamepad_js_devices() {
        let proc_sample = r#"I: Bus=0003 Vendor=0c45 Product=fdfd Version=0100
N: Name="2.4G Dongle System Multi Axis"
P: Phys=usb-0000:00:14.0-2.2/input2
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2.2/1-2.2:1.2/0003:0C45:FDFD.004C/input/input184
U: Uniq=
H: Handlers=event22 js0 
B: PROP=0
B: EV=1f
B: KEY=1 0 0 0 0
B: REL=80
B: ABS=3
B: MSC=10

I: Bus=0003 Vendor=1234 Product=5678 Version=0100
N: Name="Generic Wireless Dial"
P: Phys=usb-0000:00:14.0-2.1/input0
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2.1/0003:1234:5678.0001/input/input185
U: Uniq=
H: Handlers=event23 js1 
B: PROP=0
B: EV=1f
B: KEY=1 0 0 0 0
B: ABS=3

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name="DualSense Wireless Controller"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:0CE6.0013/input/input186
U: Uniq=aa:bb:cc:dd:ee:01
H: Handlers=event24 js2 
B: PROP=0
B: EV=20000b
B: KEY=7fdb000000000000 0 0 0 0
B: ABS=3003f
"#;
        let tmp = TempDir::new().unwrap();
        let proc_file = tmp.path().join("devices");
        fs::write(&proc_file, proc_sample).unwrap();

        let cfg = test_cfg();
        let ctrls = discover_controllers_from(&cfg, &proc_file, None, None, false).await;

        assert_eq!(ctrls.len(), 1);
        assert_eq!(ctrls[0].slot, 1);
        assert_eq!(ctrls[0].js_index, 2);
        assert_eq!(ctrls[0].name, "DualSense (Black)");
    }

    #[test]
    fn find_controller_matching() {
        let ctrls = vec![
            ControllerInfo {
                slot: 1,
                js_index: 0,
                js_dev: "/dev/input/js0".into(),
                event_dev: Some("/dev/input/event17".into()),
                name: "DualShock 4 (Green Camo)".into(),
                raw_name: "Wireless Controller".into(),
                icon: "🟢".into(),
                mac: "AA:BB:CC:DD:EE:02".into(),
                connection: "BT".into(),
                bus: "0005".into(),
                vendor: "054c".into(),
                product: "09cc".into(),
                hid_id: Some("0005:054C:09CC.0012".into()),
                hid_driver: Some("playstation".into()),
                battery_percent: Some(75),
                battery_status: "Discharging".into(),
                connected_since: 1000.0,
                session_seconds: 10,
            },
            ControllerInfo {
                slot: 2,
                js_index: 1,
                js_dev: "/dev/input/js1".into(),
                event_dev: Some("/dev/input/event20".into()),
                name: "DualSense (Black)".into(),
                raw_name: "DualSense Wireless Controller".into(),
                icon: "⚫".into(),
                mac: "AA:BB:CC:DD:EE:01".into(),
                connection: "BT".into(),
                bus: "0005".into(),
                vendor: "054c".into(),
                product: "0ce6".into(),
                hid_id: Some("0005:054C:0CE6.0013".into()),
                hid_driver: Some("playstation".into()),
                battery_percent: Some(25),
                battery_status: "Discharging".into(),
                connected_since: 1000.0,
                session_seconds: 10,
            },
        ];

        assert_eq!(find_controller(&ctrls, "1").unwrap().mac, "AA:BB:CC:DD:EE:02");
        assert_eq!(find_controller(&ctrls, "p2").unwrap().mac, "AA:BB:CC:DD:EE:01");
        assert_eq!(find_controller(&ctrls, "dualsense").unwrap().slot, 2);
        assert_eq!(find_controller(&ctrls, "green camo").unwrap().slot, 1);
        assert_eq!(
            find_controller(&ctrls, "aa:bb:cc:dd:ee:01").unwrap().slot,
            2
        );
        assert!(find_controller(&ctrls, "nonexistent").is_none());
    }

    #[test]
    fn format_duration_cases() {
        assert_eq!(format_duration(0), "<1m");
        assert_eq!(format_duration(45), "<1m");
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(840), "14m");
        assert_eq!(format_duration(3900), "1h 05m");
    }

    #[test]
    fn bluetooth_connectable_decision() {
        // Powered=true, Connectable=false -> flip to true
        assert!(should_enable_connectable(true, false));
        // Powered=true, Connectable=true -> no-op
        assert!(!should_enable_connectable(true, true));
        // Powered=false, Connectable=false -> never touch off adapter
        assert!(!should_enable_connectable(false, false));
    }
}
