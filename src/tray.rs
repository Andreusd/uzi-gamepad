//! Native Linux system tray indicator (StatusNotifierItem + DBusMenu) in pure Rust via `zbus`.

use crate::auth::AuthManager;
use crate::config::{AppConfig, config_path, icons_dir, load_config, project_root, save_config};
use crate::devices::{
    ControllerInfo, disconnect_bluetooth, discover_controllers, ensure_bluetooth_connectable,
    format_duration, make_player_one, now_epoch_secs, swap_p1_p2,
};
use crate::idle::IdleMonitor;
use crate::notifications::{send_info_notification, send_notification};
use crate::server::run_web_server;
use crate::state::AppBridge;
use crate::tls::detect_lan_ip;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, watch};
use tracing::{debug, info, warn};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str, StructureBuilder, Value};
use zbus::{Connection, MatchRule, MessageStream, interface};

// Fixed, non-overlapping DBusMenu item IDs so GNOME AppIndicator never recycles a
// separator widget for a clickable item when dynamic rows appear/disappear.
const ID_HEADER: i32 = 10;
const ID_EMPTY: i32 = 15;
const ID_SEP_TOP: i32 = 20;
// Per-controller block: 100 + slot_idx * 10 (+0 title, +1 subline, +2 off, +3 make P1)
const ID_CTRL_BASE: i32 = 100;
const ID_SEP_ACTIONS: i32 = 200;
const ID_ACT_SWAP: i32 = 210;
const ID_ACT_OFF_ALL: i32 = 211;
const ID_ACT_IDLE_TOGGLE: i32 = 212;
const ID_SEP_WEB: i32 = 229;
const ID_WEB_TOGGLE: i32 = 230;
const ID_WEB_OPEN: i32 = 231;
const ID_WEB_PIN: i32 = 232;
const ID_WEB_RESET_PIN: i32 = 233;
const ID_SEP_UTIL: i32 = 250;
const ID_UTIL_LOGS: i32 = 260;
const ID_UTIL_CFG: i32 = 261;
const ID_UTIL_AUTOSTART: i32 = 262;
const ID_UTIL_RESTART: i32 = 263;
const ID_UTIL_STOP: i32 = 264;

#[derive(Clone)]
enum TrayAction {
    TurnOffOne { mac: String },
    TurnOffAll,
    SwapSlots,
    MakeP1 { key: String },
    ToggleIdleAutoOff,
    ToggleWeb,
    OpenWeb,
    CopyPin,
    ResetPin,
    OpenLogs,
    OpenConfig,
    ToggleAutostart,
    RestartService,
    StopService,
}

#[derive(Clone)]
struct MenuItemSpec {
    id: i32,
    is_separator: bool,
    label: String,
    enabled: bool,
    toggle_checked: Option<bool>,
}

fn battery_badge(ctrl: &ControllerInfo) -> String {
    let pct = ctrl
        .battery_percent
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "N/A".to_string());
    if ctrl.is_charging() {
        format!("⚡ {pct}")
    } else if ctrl.is_full() {
        format!("🔋 {pct}")
    } else if ctrl.battery_percent.is_some_and(|p| p <= 25) {
        format!("🪫 {pct}")
    } else {
        format!("🔋 {pct}")
    }
}

fn connection_and_charge_text(ctrl: &ControllerInfo) -> String {
    let mut parts = vec![ctrl.connection.as_str()];
    if ctrl.is_charging() {
        parts.push("Charging ⚡");
    } else if ctrl.is_full() {
        parts.push("Full");
    } else if !ctrl.battery_status.is_empty() && ctrl.battery_status != "Unknown" {
        parts.push(ctrl.battery_status.as_str());
    }
    parts.join(" · ")
}

struct TrayShared {
    cfg: AppConfig,
    controllers: Vec<ControllerInfo>,
    icon_name: String,
    title: String,
    status: String,
    icons_dir: String,
    web_enabled: bool,
    web_url: String,
    pairing_pin: String,
    autostart_enabled: bool,
    revision: u32,
    menu_items: Vec<MenuItemSpec>,
    callbacks: HashMap<i32, TrayAction>,
}

impl TrayShared {
    fn new(cfg: AppConfig, icons_dir: String, web_enabled: bool, web_url: String, pairing_pin: String) -> Self {
        let mut s = Self {
            cfg,
            controllers: Vec::new(),
            icon_name: "uzigamepad-ok".to_string(),
            title: "UziGamepad".to_string(),
            status: "Passive".to_string(), // Hidden until 1+ controllers connect
            icons_dir,
            web_enabled,
            web_url,
            pairing_pin,
            autostart_enabled: is_linux_autostart_enabled(),
            revision: 1,
            menu_items: Vec::new(),
            callbacks: HashMap::new(),
        };
        s.rebuild_menu(now_epoch_secs());
        s
    }

    fn rebuild_menu(&mut self, now: f64) {
        let mut items: Vec<MenuItemSpec> = Vec::new();
        let mut callbacks: HashMap<i32, TrayAction> = HashMap::new();

        let mut add = |id: i32,
                       is_separator: bool,
                       label: String,
                       enabled: bool,
                       action: Option<TrayAction>| {
            if let Some(act) = action {
                callbacks.insert(id, act);
            }
            items.push(MenuItemSpec {
                id,
                is_separator,
                label,
                enabled,
                toggle_checked: None,
            });
        };

        let count = self.controllers.len();

        // 1. Header
        add(
            ID_HEADER,
            false,
            "🎮 UziGamepad - Gamepad Manager".to_string(),
            false,
            None,
        );
        add(ID_SEP_TOP, true, String::new(), true, None);

        // 2. Per-controller entries
        if count == 0 {
            add(
                ID_EMPTY,
                false,
                "    ⚪ No Controllers Connected".to_string(),
                false,
                None,
            );
        }

        for (idx, ctrl) in self.controllers.iter().take(8).enumerate() {
            let base = ID_CTRL_BASE + (idx as i32) * 10;
            let bat = battery_badge(ctrl);
            let title_line = format!("{} P{} · {} — {}", ctrl.icon, ctrl.slot, ctrl.name, bat);
            add(base, false, title_line, false, None);

            let dur = format_duration(ctrl.session_seconds_at(now));
            let sub_line = format!(
                "    {} · Connected {}",
                connection_and_charge_text(ctrl),
                dur
            );
            add(base + 1, false, sub_line, false, None);

            if ctrl.is_bluetooth() && !ctrl.mac.is_empty() {
                add(
                    base + 2,
                    false,
                    format!("    ⏻ Turn Off {}", ctrl.name),
                    true,
                    Some(TrayAction::TurnOffOne {
                        mac: ctrl.mac.clone(),
                    }),
                );
            }

            if count >= 3 && ctrl.slot > 1 {
                add(
                    base + 3,
                    false,
                    format!("    ⬆️ Move {} to P1", ctrl.name),
                    true,
                    Some(TrayAction::MakeP1 {
                        key: ctrl.identifier().to_string(),
                    }),
                );
            }
        }

        if count > 0 {
            add(ID_SEP_ACTIONS, true, String::new(), true, None);
        }

        // 3. Group / global controller actions
        if count == 2 {
            add(
                ID_ACT_SWAP,
                false,
                "🔀 Swap P1 ↔ P2".to_string(),
                true,
                Some(TrayAction::SwapSlots),
            );
        }

        let bt_count = self
            .controllers
            .iter()
            .filter(|c| c.is_bluetooth() && !c.mac.is_empty())
            .count();
        if bt_count >= 2 {
            add(
                ID_ACT_OFF_ALL,
                false,
                "⏻ Turn Off All Controllers".to_string(),
                true,
                Some(TrayAction::TurnOffAll),
            );
        }

        add(
            ID_ACT_IDLE_TOGGLE,
            false,
            format!("⏱️ Auto-Off Idle ({} min)", self.cfg.idle_timeout_minutes),
            true,
            Some(TrayAction::ToggleIdleAutoOff),
        );

        add(ID_SEP_WEB, true, String::new(), true, None);
        add(
            ID_WEB_TOGGLE,
            false,
            "🌐 Web Interface".to_string(),
            true,
            Some(TrayAction::ToggleWeb),
        );
        if self.web_enabled {
            add(
                ID_WEB_OPEN,
                false,
                "↗️ Open UziGamepad Web".to_string(),
                true,
                Some(TrayAction::OpenWeb),
            );
            if self.cfg.web_require_pin && !self.pairing_pin.is_empty() {
                add(
                    ID_WEB_PIN,
                    false,
                    format!("🔑 Pairing PIN: {} (Copy)", self.pairing_pin),
                    true,
                    Some(TrayAction::CopyPin),
                );
                add(
                    ID_WEB_RESET_PIN,
                    false,
                    "♻️ Reset Pairing PIN".to_string(),
                    true,
                    Some(TrayAction::ResetPin),
                );
            }
        }

        add(ID_SEP_UTIL, true, String::new(), true, None);

        // 4. Utility & Service actions
        add(
            ID_UTIL_LOGS,
            false,
            "📋 View Live Logs (Terminal)".to_string(),
            true,
            Some(TrayAction::OpenLogs),
        );
        add(
            ID_UTIL_CFG,
            false,
            "⚙️ Edit Configuration".to_string(),
            true,
            Some(TrayAction::OpenConfig),
        );
        add(
            ID_UTIL_AUTOSTART,
            false,
            "🚀 Start with Linux".to_string(),
            true,
            Some(TrayAction::ToggleAutostart),
        );
        add(
            ID_UTIL_RESTART,
            false,
            "🔄 Restart Service".to_string(),
            true,
            Some(TrayAction::RestartService),
        );
        add(
            ID_UTIL_STOP,
            false,
            "⏹️ Stop Service".to_string(),
            true,
            Some(TrayAction::StopService),
        );
        if let Some(it) = items.iter_mut().find(|m| m.id == ID_ACT_IDLE_TOGGLE) {
            it.toggle_checked = Some(self.cfg.idle_auto_off_enabled);
        }
        if let Some(it) = items.iter_mut().find(|m| m.id == ID_WEB_TOGGLE) {
            it.toggle_checked = Some(self.web_enabled);
        }
        if let Some(it) = items.iter_mut().find(|m| m.id == ID_UTIL_AUTOSTART) {
            it.toggle_checked = Some(self.autostart_enabled);
        }

        self.menu_items = items;
        self.callbacks = callbacks;
    }
}

fn item_props_map(spec: &MenuItemSpec) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    if spec.is_separator {
        map.insert("type".to_string(), OwnedValue::from(Str::from("separator")));
        map.insert("label".to_string(), OwnedValue::from(Str::from("")));
        map.insert("visible".to_string(), OwnedValue::from(true));
    } else {
        map.insert("type".to_string(), OwnedValue::from(Str::from("standard")));
        map.insert(
            "label".to_string(),
            OwnedValue::from(Str::from(spec.label.clone())),
        );
        map.insert("enabled".to_string(), OwnedValue::from(spec.enabled));
        map.insert("visible".to_string(), OwnedValue::from(true));
        if let Some(checked) = spec.toggle_checked {
            map.insert(
                "toggle-type".to_string(),
                OwnedValue::from(Str::from("checkmark")),
            );
            map.insert(
                "toggle-state".to_string(),
                OwnedValue::from(if checked { 1i32 } else { 0i32 }),
            );
        }
    }
    map
}

fn item_node_as_variant(spec: &MenuItemSpec) -> OwnedValue {
    let props = item_props_map(spec);
    let empty_children: Vec<OwnedValue> = Vec::new();
    let structure = StructureBuilder::new()
        .add_field(spec.id)
        .add_field(props)
        .add_field(empty_children)
        .build()
        .expect("valid dbusmenu item struct");
    OwnedValue::try_from(Value::Structure(structure)).expect("valid OwnedValue")
}

// --- org.kde.StatusNotifierItem interface ---

struct StatusNotifierItem {
    shared: Arc<StdMutex<TrayShared>>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "Hardware"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "uzigamepad"
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.shared.lock().unwrap().title.clone()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        self.shared.lock().unwrap().status.clone()
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        self.shared.lock().unwrap().icon_name.clone()
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        self.shared.lock().unwrap().icons_dir.clone()
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/MenuBar").expect("valid object path")
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    fn activate(&self, _x: i32, _y: i32) {}

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

// --- com.canonical.dbusmenu interface ---

struct DBusMenu {
    shared: Arc<StdMutex<TrayShared>>,
    action_tx: mpsc::UnboundedSender<TrayAction>,
}

type DBusMenuLayout = (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>));

#[interface(name = "com.canonical.dbusmenu")]
impl DBusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        vec![self.shared.lock().unwrap().icons_dir.clone()]
    }

    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> DBusMenuLayout {
        let guard = self.shared.lock().unwrap();
        let rev = guard.revision;

        if parent_id != 0 {
            let props = guard
                .menu_items
                .iter()
                .find(|m| m.id == parent_id)
                .map(item_props_map)
                .unwrap_or_default();
            return (rev, (parent_id, props, Vec::new()));
        }

        let children: Vec<OwnedValue> = guard.menu_items.iter().map(item_node_as_variant).collect();
        let mut root_props = HashMap::new();
        root_props.insert(
            "children-display".to_string(),
            OwnedValue::from(Str::from("submenu")),
        );
        (rev, (0, root_props, children))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let guard = self.shared.lock().unwrap();
        let filter = !property_names.is_empty();
        let mut result = Vec::new();
        for id in ids {
            if let Some(spec) = guard.menu_items.iter().find(|m| m.id == id) {
                let mut props = item_props_map(spec);
                if filter {
                    props.retain(|k, _| property_names.iter().any(|p| p == k));
                }
                result.push((id, props));
            }
        }
        result
    }

    fn get_property(&self, id: i32, name: String) -> OwnedValue {
        let guard = self.shared.lock().unwrap();
        if let Some(spec) = guard.menu_items.iter().find(|m| m.id == id) {
            let mut props = item_props_map(spec);
            if let Some(val) = props.remove(&name) {
                return val;
            }
        }
        OwnedValue::from(Str::from(""))
    }

    fn about_to_show(&self, id: i32) -> bool {
        if id == 0 {
            let live = is_linux_autostart_enabled();
            let mut guard = self.shared.lock().unwrap();
            if guard.autostart_enabled != live {
                guard.autostart_enabled = live;
                guard.revision = guard.revision.wrapping_add(1).max(1);
                guard.rebuild_menu(now_epoch_secs());
                return true;
            }
        }
        false
    }

    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        if event_id == "clicked" {
            let action = self.shared.lock().unwrap().callbacks.get(&id).cloned();
            if let Some(act) = action {
                let _ = self.action_tx.send(act);
            }
        }
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

// --- Tray Helpers ---

fn is_linux_autostart_enabled() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-enabled", "uzigamepad.service"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn set_linux_autostart(enable: bool) -> bool {
    let action = if enable { "enable" } else { "disable" };
    let _ = Command::new("systemctl")
        .args(["--user", action, "uzigamepad.service"])
        .status();
    is_linux_autostart_enabled()
}

fn copy_to_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                if stdin.write_all(text.as_bytes()).is_ok() {
                    drop(stdin);
                    if child.wait().map(|s| s.success()).unwrap_or(false) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn pick_icon_title_status(
    cfg: &AppConfig,
    ctrls: &[ControllerInfo],
) -> (&'static str, String, &'static str) {
    if ctrls.is_empty() {
        return ("uzigamepad-ok", "UziGamepad".to_string(), "Passive");
    }

    let lowest = ctrls
        .iter()
        .filter(|c| !c.is_charging())
        .filter_map(|c| c.battery_percent)
        .min();

    let icon = if lowest.is_some_and(|p| p <= cfg.critical_battery_warning) {
        "uzigamepad-critical"
    } else if lowest.is_some_and(|p| p <= cfg.low_battery_warning) {
        "uzigamepad-low"
    } else if ctrls.iter().any(|c| c.is_charging()) {
        "uzigamepad-charging"
    } else {
        "uzigamepad-ok"
    };

    let title = ctrls
        .iter()
        .map(|c| {
            let pct = c
                .battery_percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "N/A".to_string());
            let chg = if c.is_charging() { "⚡" } else { "" };
            format!("P{} {}: {pct}{chg}", c.slot, c.name)
        })
        .collect::<Vec<_>>()
        .join(" | ");

    (icon, title, "Active")
}

fn read_cfg_mtime() -> Option<SystemTime> {
    fs::metadata(config_path()).ok().and_then(|m| m.modified().ok())
}

async fn register_tray(conn: &Connection) {
    for watcher_name in [
        "org.kde.StatusNotifierWatcher",
        "org.ayatana.StatusNotifierWatcher",
    ] {
        let res = conn
            .call_method(
                Some(watcher_name),
                "/StatusNotifierWatcher",
                Some(watcher_name),
                "RegisterStatusNotifierItem",
                &("/StatusNotifierItem",),
            )
            .await;
        if res.is_ok() {
            info!("Registered UziGamepad tray with {}", watcher_name);
            return;
        }
    }
    debug!("StatusNotifierWatcher not found; relying on AppIndicator bus discovery.");
}

fn open_terminal_logs() {
    let cmd = ["journalctl", "--user", "-u", "uzigamepad.service", "-f"];
    for term in ["ptyxis", "gnome-terminal", "xterm"] {
        if which_in_path(term) {
            let mut proc = Command::new(term);
            if term == "xterm" {
                proc.args(["-e", &cmd.join(" ")]);
            } else {
                proc.arg("--").args(cmd);
            }
            let _ = proc.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            return;
        }
    }
    let _ = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn which_in_path(bin: &str) -> bool {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

fn open_config_file() {
    let _ = load_config();
    let path = config_path();
    if path.exists() {
        let _ = Command::new("xdg-open")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

#[derive(PartialEq, Eq)]
struct StateSignature {
    controllers: Vec<(
        usize,
        String,
        String,
        String,
        Option<u8>,
        String,
        String,
        u64,
    )>,
    idle_auto_off_enabled: bool,
    idle_timeout_minutes: u64,
    web_enabled: bool,
    pairing_pin: String,
}

struct DaemonState {
    known_map: HashMap<String, ControllerInfo>,
    session_starts: HashMap<String, f64>,
    battery_warned: HashMap<String, &'static str>, // "low" | "critical"
    disconnect_reasons: Arc<StdMutex<HashMap<String, &'static str>>>, // "manual" | "idle"
    reordering_until: Arc<StdMutex<f64>>,
    initialized: bool,
    last_signature: Option<StateSignature>,
    last_bt_check: f64,
    cfg_mtime: Option<SystemTime>,
    idle_monitor: IdleMonitor,
}

impl DaemonState {
    fn new() -> Self {
        Self {
            known_map: HashMap::new(),
            session_starts: HashMap::new(),
            battery_warned: HashMap::new(),
            disconnect_reasons: Arc::new(StdMutex::new(HashMap::new())),
            reordering_until: Arc::new(StdMutex::new(0.0)),
            initialized: false,
            last_signature: None,
            last_bt_check: 0.0,
            cfg_mtime: read_cfg_mtime(),
            idle_monitor: IdleMonitor::new(),
        }
    }

    fn reload_config_if_changed(&mut self, shared: &Arc<StdMutex<TrayShared>>) -> AppConfig {
        let mtime = read_cfg_mtime();
        if mtime != self.cfg_mtime {
            self.cfg_mtime = mtime;
            let cfg = load_config();
            shared.lock().unwrap().cfg = cfg.clone();
            cfg
        } else {
            shared.lock().unwrap().cfg.clone()
        }
    }

    fn desired_poll_interval(&self, cfg: &AppConfig, ctrls: &[ControllerInfo], now: f64) -> Duration {
        let active_sec = cfg.poll_interval_sec.max(1);
        let idle_sec = cfg.idle_poll_interval_sec.max(active_sec);
        let reordering_until = *self.reordering_until.lock().unwrap();
        if !ctrls.is_empty() || now < reordering_until {
            Duration::from_secs(active_sec)
        } else {
            Duration::from_secs(idle_sec)
        }
    }

    fn process_lifecycle_and_alerts(
        &mut self,
        cfg: &AppConfig,
        ctrls: &[ControllerInfo],
        now: f64,
        bridge: &AppBridge,
    ) {
        let in_reorder_window = now < *self.reordering_until.lock().unwrap();
        let mut current_map: HashMap<String, ControllerInfo> = HashMap::with_capacity(ctrls.len());
        for c in ctrls {
            let key = c.identifier().to_string();
            self.session_starts.entry(key.clone()).or_insert(c.connected_since);
            current_map.insert(key, c.clone());
        }

        if self.initialized && !in_reorder_window {
            // Newly connected controllers
            for (key, ctrl) in &current_map {
                if !self.known_map.contains_key(key) {
                    let pct = ctrl
                        .battery_percent
                        .map(|p| format!("{p}%"))
                        .unwrap_or_else(|| "N/A".to_string());
                    let detail = format!("P{} · {} · {}", ctrl.slot, pct, connection_and_charge_text(ctrl));
                    bridge.push_event("connect", format!("{} {} Connected", ctrl.icon, ctrl.name), &detail);
                    send_info_notification(
                        cfg,
                        &format!("{} {} Connected", ctrl.icon, ctrl.name),
                        &detail,
                    );
                }
            }

            // Disconnected controllers
            let prev_keys: Vec<String> = self.known_map.keys().cloned().collect();
            for key in prev_keys {
                if !current_map.contains_key(&key)
                    && let Some(prev) = self.known_map.get(&key)
                {
                    let reason = self.disconnect_reasons.lock().unwrap().remove(&key);
                    if reason.is_none() {
                        let dur = format_duration(prev.session_seconds_at(now));
                        bridge.push_event(
                            "disconnect",
                            format!("{} {} Disconnected", prev.icon, prev.name),
                            format!("Session lasted {dur}."),
                        );
                        send_info_notification(
                            cfg,
                            &format!("{} {} Disconnected", prev.icon, prev.name),
                            &format!("Session lasted {dur}."),
                        );
                    }
                    self.session_starts.remove(&key);
                    self.battery_warned.remove(&key);
                }
            }
        }

        if !in_reorder_window {
            self.known_map = current_map.clone();
        }

        // Low-battery alerts
        for (key, ctrl) in &current_map {
            let Some(pct) = ctrl.battery_percent else {
                continue;
            };

            if ctrl.is_charging() || ctrl.is_full() {
                if pct > cfg.low_battery_warning.saturating_add(5) {
                    self.battery_warned.remove(key);
                }
                continue;
            }

            let prev_warn = self.battery_warned.get(key).copied();
            if pct <= cfg.critical_battery_warning && prev_warn != Some("critical") {
                self.battery_warned.insert(key.clone(), "critical");
                bridge.push_event(
                    "battery",
                    format!("Critical battery: {} ({pct}%)", ctrl.name),
                    format!("P{} is nearly empty", ctrl.slot),
                );
                send_notification(
                    cfg,
                    &format!("🪫 {} Critical Battery ({pct}%)", ctrl.name),
                    &format!("P{} is nearly empty — plug in to charge soon.", ctrl.slot),
                    "critical",
                    "battery-caution",
                );
            } else if pct <= cfg.low_battery_warning && prev_warn.is_none() {
                self.battery_warned.insert(key.clone(), "low");
                bridge.push_event(
                    "battery",
                    format!("Low battery: {} ({pct}%)", ctrl.name),
                    format!("P{} battery is at {pct}%", ctrl.slot),
                );
                send_notification(
                    cfg,
                    &format!("🪫 {} Low Battery ({pct}%)", ctrl.name),
                    &format!("P{} battery is at {pct}%.", ctrl.slot),
                    "normal",
                    "battery-low",
                );
            }
        }
    }
}

async fn do_disconnect_with_notification(
    cfg: &AppConfig,
    ctrl: &ControllerInfo,
    reason: &'static str,
    sys_conn: Option<&Connection>,
    disconnect_reasons: &Arc<StdMutex<HashMap<String, &'static str>>>,
) {
    let res = disconnect_bluetooth(&ctrl.mac, sys_conn).await;
    if res.ok {
        if reason == "idle" {
            let pct = ctrl
                .battery_percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "N/A".to_string());
            send_info_notification(
                cfg,
                &format!("😴 Auto-Off: {}", ctrl.name),
                &format!(
                    "Turned off after {} min with no input (Battery: {pct}).",
                    cfg.idle_timeout_minutes
                ),
            );
        } else {
            send_info_notification(
                cfg,
                &format!("⏻ Turned Off: {}", ctrl.name),
                &format!(
                    "Session lasted {}.",
                    format_duration(ctrl.session_seconds_at(now_epoch_secs()))
                ),
            );
        }
    } else {
        disconnect_reasons.lock().unwrap().remove(ctrl.identifier());
        send_notification(
            cfg,
            &format!("Failed to Turn Off {}", ctrl.name),
            &res.message,
            "critical",
            "input-gaming",
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn refresh_state(
    session_conn: Option<&Connection>,
    sys_conn: Option<&Connection>,
    shared: &Arc<StdMutex<TrayShared>>,
    bridge: &Arc<AppBridge>,
    auth: &Arc<AuthManager>,
    state: &mut DaemonState,
    worker_lock: &Arc<AsyncMutex<()>>,
    wake_notify: &Arc<Notify>,
    force_menu: bool,
) -> Duration {
    let cfg = state.reload_config_if_changed(shared);
    let now = now_epoch_secs();

    if bridge
        .idle_reset_flag
        .swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        state.idle_monitor.reset_all(now);
    }

    if cfg.ensure_bt_connectable && (now - state.last_bt_check >= 120.0) {
        state.last_bt_check = now;
        ensure_bluetooth_connectable(sys_conn, "/org/bluez/hci0").await;
    }

    let ctrls = discover_controllers(&cfg, Some(&state.session_starts), sys_conn).await;

    // Keep existing controllers snapshot during the brief unbind/rebind gap
    let reordering_until = *state.reordering_until.lock().unwrap();
    if now < reordering_until && ctrls.is_empty() && !shared.lock().unwrap().controllers.is_empty() {
        return state.desired_poll_interval(&cfg, &[], now);
    }

    state.idle_monitor.sync_controllers(&ctrls, now);
    state.process_lifecycle_and_alerts(&cfg, &ctrls, now, bridge);

    // Collect per-controller idle seconds for the live WebApp snapshot
    let mut idle_map = HashMap::with_capacity(ctrls.len());
    for ctrl in &ctrls {
        let key = ctrl.identifier().to_string();
        let secs = state.idle_monitor.idle_seconds(&key, now) as u64;
        idle_map.insert(key, secs);
    }
    bridge.update_live(&cfg, &ctrls, idle_map, now);

    // Check idle auto-off timeouts
    if cfg.idle_auto_off_enabled && now >= reordering_until {
        let timeout_sec = (cfg.idle_timeout_minutes.saturating_mul(60)).max(60) as f64;
        for ctrl in &ctrls {
            if !ctrl.is_bluetooth() || ctrl.mac.is_empty() {
                continue;
            }
            let idle_sec = state.idle_monitor.idle_seconds(ctrl.identifier(), now);
            if idle_sec >= timeout_sec {
                if let Ok(guard) = worker_lock.clone().try_lock_owned() {
                    info!(
                        "Auto-turning off {} ({}) after {:.0}s idle",
                        ctrl.name, ctrl.mac, idle_sec
                    );
                    state
                        .disconnect_reasons
                        .lock()
                        .unwrap()
                        .insert(ctrl.identifier().to_string(), "idle");
                    let cfg_c = cfg.clone();
                    let ctrl_c = ctrl.clone();
                    let sys_c = sys_conn.cloned();
                    let reasons_c = state.disconnect_reasons.clone();
                    let wake_c = wake_notify.clone();
                    let bridge_c = bridge.clone();
                    tokio::spawn(async move {
                        let _guard = guard;
                        bridge_c.push_event(
                            "idle",
                            format!("Auto-off: {}", ctrl_c.name),
                            format!("Idle for {} min", cfg_c.idle_timeout_minutes),
                        );
                        do_disconnect_with_notification(
                            &cfg_c,
                            &ctrl_c,
                            "idle",
                            sys_c.as_ref(),
                            &reasons_c,
                        )
                        .await;
                        wake_c.notify_one();
                    });
                }
                break;
            }
        }
    }

    let (new_icon, new_title, new_status) = pick_icon_title_status(&cfg, &ctrls);
    let current_pin = auth.pin();

    let sig = StateSignature {
        controllers: ctrls
            .iter()
            .map(|c| {
                (
                    c.slot,
                    c.identifier().to_string(),
                    c.name.clone(),
                    c.icon.clone(),
                    c.battery_percent,
                    c.battery_status.clone(),
                    c.connection.clone(),
                    c.session_seconds_at(now) / 60, // Update menu once per minute for session duration
                )
            })
            .collect(),
        idle_auto_off_enabled: cfg.idle_auto_off_enabled,
        idle_timeout_minutes: cfg.idle_timeout_minutes,
        web_enabled: shared.lock().unwrap().web_enabled,
        pairing_pin: current_pin.clone(),
    };

    let menu_changed = force_menu || state.last_signature.as_ref() != Some(&sig);

    let (icon_changed, title_changed, status_changed, new_rev) = {
        let mut g = shared.lock().unwrap();
        g.controllers = ctrls.clone();
        g.pairing_pin = current_pin;
        let ic = g.icon_name != new_icon;
        let tc = g.title != new_title;
        let sc = g.status != new_status;
        if ic {
            g.icon_name = new_icon.to_string();
        }
        if tc {
            g.title = new_title;
        }
        if sc {
            g.status = new_status.to_string();
        }
        let rev = if menu_changed {
            g.rebuild_menu(now);
            g.revision = g.revision.wrapping_add(1).max(1);
            Some(g.revision)
        } else {
            None
        };
        (ic, tc, sc, rev)
    };

    if menu_changed {
        state.last_signature = Some(sig);
    }

    // Emit D-Bus signals if tray is active
    if let Some(conn) = session_conn {
        if (icon_changed || title_changed || status_changed)
            && let Ok(iface_ref) = conn
                .object_server()
                .interface::<_, StatusNotifierItem>("/StatusNotifierItem")
                .await
        {
            let emitter = iface_ref.signal_emitter();
            if icon_changed {
                let _ = StatusNotifierItem::new_icon(emitter).await;
            }
            if title_changed {
                let _ = StatusNotifierItem::new_title(emitter).await;
            }
            if status_changed {
                let _ = StatusNotifierItem::new_status(emitter, new_status).await;
            }
        }

        if let Some(rev) = new_rev
            && let Ok(iface_ref) = conn
                .object_server()
                .interface::<_, DBusMenu>("/MenuBar")
                .await
        {
            let _ = DBusMenu::layout_updated(iface_ref.signal_emitter(), rev, 0).await;
        }
    }

    state.desired_poll_interval(&cfg, &ctrls, now)
}

pub async fn run_daemon(enable_tray: bool, enable_web: bool) -> Result<(), String> {
    let icons_path = icons_dir();
    if enable_tray && !icons_path.join("uzigamepad-ok.png").exists() {
        let gen_script = project_root().join("icons").join("generate_icons.py");
        if gen_script.exists() {
            let _ = Command::new("/usr/bin/python3").arg(gen_script).status();
        }
    }

    let cfg = load_config();
    let auth = Arc::new(
        AuthManager::load_or_create()
            .map_err(|e| format!("Failed to initialize auth manager: {e}"))?,
    );

    let web_active = enable_web && cfg.web_enabled;
    let lan_ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let web_url = format!("{}://{}:{}", cfg.web_scheme(), lan_ip, cfg.web_port);

    let shared = Arc::new(StdMutex::new(TrayShared::new(
        cfg.clone(),
        icons_path.to_string_lossy().to_string(),
        web_active,
        web_url.clone(),
        auth.pin(),
    )));

    let (action_tx, mut action_rx) = mpsc::unbounded_channel::<TrayAction>();
    let wake_notify = Arc::new(Notify::new());
    let worker_lock = Arc::new(AsyncMutex::new(()));

    let sys_conn = Connection::system().await.ok();
    let mut state = DaemonState::new();

    let bridge = Arc::new(AppBridge::new(
        cfg.clone(),
        sys_conn.clone(),
        worker_lock.clone(),
        wake_notify.clone(),
        state.disconnect_reasons.clone(),
        state.reordering_until.clone(),
    ));

    // Optionally register GNOME system tray
    let session_conn = if enable_tray {
        let conn = Connection::session()
            .await
            .map_err(|e| format!("Failed connecting to session D-Bus: {e}"))?;

        let sni = StatusNotifierItem {
            shared: shared.clone(),
        };
        let menu = DBusMenu {
            shared: shared.clone(),
            action_tx,
        };

        conn.object_server()
            .at("/MenuBar", menu)
            .await
            .map_err(|e| format!("Failed exporting /MenuBar: {e}"))?;
        conn.object_server()
            .at("/StatusNotifierItem", sni)
            .await
            .map_err(|e| format!("Failed exporting /StatusNotifierItem: {e}"))?;

        let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        conn.request_name(bus_name.as_str())
            .await
            .map_err(|e| format!("Failed requesting D-Bus name {bus_name}: {e}"))?;

        register_tray(&conn).await;
        Some(conn)
    } else {
        None
    };

    // Start embedded HTTPS LAN WebApp server (live toggleable from tray)
    let mut web_handle: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> = if web_active {
        let (tx, rx) = watch::channel(false);
        let bridge_c = bridge.clone();
        let auth_c = auth.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = run_web_server(bridge_c, auth_c, rx).await {
                warn!("UziGamepad WebApp server exited with error: {e}");
            }
        });
        Some((tx, task))
    } else {
        None
    };

    let mut poll_interval = refresh_state(
        session_conn.as_ref(),
        sys_conn.as_ref(),
        &shared,
        &bridge,
        &auth,
        &mut state,
        &worker_lock,
        &wake_notify,
        true,
    )
    .await;
    state.initialized = true;

    // Watch StatusNotifierWatcher restarts (e.g. GNOME Shell restart / unlock)
    if let Some(ref sc) = session_conn {
        let watcher_conn = sc.clone();
        let watcher_wake = wake_notify.clone();
        tokio::spawn(async move {
            if let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&watcher_conn).await
                && let Ok(mut stream) = dbus_proxy.receive_name_owner_changed().await
            {
                while let Some(sig) = stream.next().await {
                    if let Ok(args) = sig.args() {
                        let name = args.name().as_str();
                        let new_owner = args.new_owner().as_ref().map(|o| o.as_str()).unwrap_or("");
                        if !new_owner.is_empty()
                            && (name == "org.kde.StatusNotifierWatcher"
                                || name == "org.ayatana.StatusNotifierWatcher")
                        {
                            info!("Detected {} startup; re-registering tray icon.", name);
                            register_tray(&watcher_conn).await;
                            watcher_wake.notify_one();
                        }
                    }
                }
            }
        });
    }

    // Watch BlueZ PropertiesChanged signals on SystemBus:
    // 1. Adapter1 (Connectable/Powered drops) -> ensure_bluetooth_connectable after 300ms
    // 2. Device1 (Connected transitions) -> wake discovery after 600ms
    if let Some(ref sc) = sys_conn {
        let bt_conn = sc.clone();
        let bt_shared = shared.clone();
        let bt_wake = wake_notify.clone();
        tokio::spawn(async move {
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.bluez")
                .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
                .and_then(|b| b.member("PropertiesChanged"))
                .map(|b| b.build());

            let Ok(rule) = rule else {
                return;
            };
            let Ok(mut stream) = MessageStream::for_match_rule(rule, &bt_conn, Some(64)).await
            else {
                return;
            };

            let wake_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));

            while let Some(Ok(msg)) = stream.next().await {
                let path = msg
                    .header()
                    .path()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_default();

                let Ok((iface, changed, _invalidated)): Result<
                    (String, HashMap<String, OwnedValue>, Vec<String>),
                    _,
                > = msg.body().deserialize() else {
                    continue;
                };

                if iface == "org.bluez.Adapter1"
                    && path == "/org/bluez/hci0"
                    && (changed.contains_key("Connectable") || changed.contains_key("Powered"))
                {
                    let enabled = bt_shared.lock().unwrap().cfg.ensure_bt_connectable;
                    if enabled {
                        let c = bt_conn.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            ensure_bluetooth_connectable(Some(&c), "/org/bluez/hci0").await;
                        });
                    }
                } else if iface == "org.bluez.Device1" && changed.contains_key("Connected") {
                    if !wake_pending.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let wp = wake_pending.clone();
                        let wake = bt_wake.clone();
                        tokio::spawn(async move {
                            // Brief delay so kernel hid-playstation creates /dev/input/js* before discovery
                            tokio::time::sleep(Duration::from_millis(600)).await;
                            wp.store(false, std::sync::atomic::Ordering::SeqCst);
                            wake.notify_one();
                        });
                    }
                }
            }
        });
    }

    info!(
        "UziGamepad daemon started (tray={}, web={}).",
        enable_tray, web_active
    );

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    loop {
        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {
                poll_interval = refresh_state(
                    session_conn.as_ref(),
                    sys_conn.as_ref(),
                    &shared,
                    &bridge,
                    &auth,
                    &mut state,
                    &worker_lock,
                    &wake_notify,
                    false,
                ).await;
            }
            _ = wake_notify.notified() => {
                poll_interval = refresh_state(
                    session_conn.as_ref(),
                    sys_conn.as_ref(),
                    &shared,
                    &bridge,
                    &auth,
                    &mut state,
                    &worker_lock,
                    &wake_notify,
                    true,
                ).await;
            }
            Some(action) = action_rx.recv() => {
                if matches!(action, TrayAction::ToggleWeb) {
                    let now_enabled = if let Some((tx, task)) = web_handle.take() {
                        let _ = tx.send(true);
                        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
                        info!("UziGamepad WebApp server stopped via tray.");
                        false
                    } else {
                        let (tx, rx) = watch::channel(false);
                        let bridge_c = bridge.clone();
                        let auth_c = auth.clone();
                        let task = tokio::spawn(async move {
                            if let Err(e) = run_web_server(bridge_c, auth_c, rx).await {
                                warn!("UziGamepad WebApp server exited with error: {e}");
                            }
                        });
                        web_handle = Some((tx, task));
                        info!("UziGamepad WebApp server started via tray.");
                        true
                    };
                    let mut new_cfg = load_config();
                    new_cfg.web_enabled = now_enabled;
                    if let Err(e) = save_config(&new_cfg) {
                        warn!("Failed saving web_enabled to config: {e}");
                    }
                    {
                        let mut g = shared.lock().unwrap();
                        g.web_enabled = now_enabled;
                        g.cfg = new_cfg;
                    }
                    state.cfg_mtime = read_cfg_mtime();
                    wake_notify.notify_one();
                } else {
                    handle_tray_action(
                        action,
                        &shared,
                        &auth,
                        &mut state,
                        sys_conn.as_ref(),
                        &worker_lock,
                        &wake_notify,
                    );
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Received SIGINT, shutting down UziGamepad daemon.");
                break;
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("Received SIGTERM, shutting down UziGamepad daemon.");
                break;
            }
        }
    }

    if let Some((tx, t)) = web_handle.take() {
        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
    }
    state.idle_monitor.stop();
    Ok(())
}

fn handle_tray_action(
    action: TrayAction,
    shared: &Arc<StdMutex<TrayShared>>,
    auth: &Arc<AuthManager>,
    state: &mut DaemonState,
    sys_conn: Option<&Connection>,
    worker_lock: &Arc<AsyncMutex<()>>,
    wake_notify: &Arc<Notify>,
) {
    match action {
        TrayAction::TurnOffOne { mac } => {
            let (cfg, target) = {
                let g = shared.lock().unwrap();
                let t = g
                    .controllers
                    .iter()
                    .find(|c| c.mac.eq_ignore_ascii_case(&mac))
                    .cloned();
                (g.cfg.clone(), t)
            };
            let Some(target) = target else { return };
            let Ok(guard) = worker_lock.clone().try_lock_owned() else {
                return;
            };
            state
                .disconnect_reasons
                .lock()
                .unwrap()
                .insert(target.identifier().to_string(), "manual");
            let sys_c = sys_conn.cloned();
            let reasons_c = state.disconnect_reasons.clone();
            let wake_c = wake_notify.clone();
            tokio::spawn(async move {
                let _guard = guard;
                do_disconnect_with_notification(&cfg, &target, "manual", sys_c.as_ref(), &reasons_c)
                    .await;
                wake_c.notify_one();
            });
        }
        TrayAction::TurnOffAll => {
            let (cfg, targets) = {
                let g = shared.lock().unwrap();
                let ts: Vec<ControllerInfo> = g
                    .controllers
                    .iter()
                    .filter(|c| c.is_bluetooth() && !c.mac.is_empty())
                    .cloned()
                    .collect();
                (g.cfg.clone(), ts)
            };
            if targets.is_empty() {
                return;
            }
            let Ok(guard) = worker_lock.clone().try_lock_owned() else {
                return;
            };
            {
                let mut reasons = state.disconnect_reasons.lock().unwrap();
                for c in &targets {
                    reasons.insert(c.identifier().to_string(), "manual");
                }
            }
            let sys_c = sys_conn.cloned();
            let reasons_c = state.disconnect_reasons.clone();
            let wake_c = wake_notify.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let mut turned_off = Vec::new();
                let mut errors = Vec::new();
                for ctrl in &targets {
                    let res = disconnect_bluetooth(&ctrl.mac, sys_c.as_ref()).await;
                    if res.ok {
                        turned_off.push(ctrl.name.clone());
                    } else {
                        reasons_c.lock().unwrap().remove(ctrl.identifier());
                        errors.push(format!("{}: {}", ctrl.name, res.message));
                    }
                }
                if !turned_off.is_empty() {
                    send_info_notification(
                        &cfg,
                        "⏻ Turned Off All Controllers",
                        &turned_off.join(", "),
                    );
                }
                if !errors.is_empty() {
                    send_notification(
                        &cfg,
                        "UziGamepad Disconnect Error",
                        &errors.join("\n"),
                        "critical",
                        "input-gaming",
                    );
                }
                wake_c.notify_one();
            });
        }
        TrayAction::SwapSlots => {
            let (cfg, ctrls) = {
                let g = shared.lock().unwrap();
                (g.cfg.clone(), g.controllers.clone())
            };
            if ctrls.len() < 2 {
                return;
            }
            let Ok(guard) = worker_lock.clone().try_lock_owned() else {
                return;
            };
            *state.reordering_until.lock().unwrap() = now_epoch_secs() + 4.0;
            let wake_c = wake_notify.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let res = swap_p1_p2(&cfg, &ctrls).await;
                if res.ok {
                    send_info_notification(&cfg, "🔀 Swapped P1 ↔ P2", &res.message);
                } else {
                    send_notification(&cfg, "Reorder Failed", &res.message, "critical", "input-gaming");
                }
                wake_c.notify_one();
            });
        }
        TrayAction::MakeP1 { key } => {
            let (cfg, ctrls) = {
                let g = shared.lock().unwrap();
                (g.cfg.clone(), g.controllers.clone())
            };
            let Some(target) = ctrls.iter().find(|c| c.identifier() == key).cloned() else {
                return;
            };
            if ctrls.len() < 2 {
                return;
            }
            let Ok(guard) = worker_lock.clone().try_lock_owned() else {
                return;
            };
            *state.reordering_until.lock().unwrap() = now_epoch_secs() + 4.0;
            let wake_c = wake_notify.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let res = make_player_one(&cfg, &ctrls, &target).await;
                if res.ok {
                    send_info_notification(
                        &cfg,
                        &format!("⬆️ {} is now P1", target.name),
                        &res.message,
                    );
                } else {
                    send_notification(&cfg, "Reorder Failed", &res.message, "critical", "input-gaming");
                }
                wake_c.notify_one();
            });
        }
        TrayAction::ToggleIdleAutoOff => {
            let mut cfg = load_config();
            cfg.idle_auto_off_enabled = !cfg.idle_auto_off_enabled;
            if let Err(e) = save_config(&cfg) {
                warn!("Failed saving config: {}", e);
            }
            if cfg.idle_auto_off_enabled {
                state.idle_monitor.reset_all(now_epoch_secs());
            }
            shared.lock().unwrap().cfg = cfg;
            state.cfg_mtime = read_cfg_mtime();
            wake_notify.notify_one();
        }
        TrayAction::ToggleWeb => {}
        TrayAction::OpenWeb => {
            let url = shared.lock().unwrap().web_url.clone();
            let _ = Command::new("xdg-open")
                .arg(url)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        TrayAction::CopyPin => {
            let (cfg, pin) = {
                let g = shared.lock().unwrap();
                (g.cfg.clone(), g.pairing_pin.clone())
            };
            if !pin.is_empty() && copy_to_clipboard(&pin) {
                info!("Copied UziGamepad Pairing PIN to clipboard");
                send_info_notification(
                    &cfg,
                    "UziGamepad Pairing PIN",
                    &format!("PIN {pin} copied to clipboard"),
                );
            }
        }
        TrayAction::ResetPin => match auth.rotate() {
            Ok(new_pin) => {
                let cfg = shared.lock().unwrap().cfg.clone();
                send_info_notification(
                    &cfg,
                    "♻️ UziGamepad Pairing PIN Reset",
                    &format!("New PIN: {new_pin} (previous web sessions revoked)"),
                );
                wake_notify.notify_one();
            }
            Err(e) => warn!("Failed rotating PIN: {e}"),
        },
        TrayAction::OpenLogs => open_terminal_logs(),
        TrayAction::OpenConfig => open_config_file(),
        TrayAction::ToggleAutostart => {
            let target = !shared.lock().unwrap().autostart_enabled;
            let new_val = set_linux_autostart(target);
            shared.lock().unwrap().autostart_enabled = new_val;
            wake_notify.notify_one();
        }
        TrayAction::RestartService => {
            let _ = Command::new("systemctl")
                .args(["--user", "restart", "uzigamepad.service"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        TrayAction::StopService => {
            let _ = Command::new("systemctl")
                .args(["--user", "stop", "uzigamepad.service"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn sample_ctrl(slot: usize, mac: &str, name: &str, pct: u8) -> ControllerInfo {
        ControllerInfo {
            slot,
            js_index: (slot - 1) as u32,
            js_dev: format!("/dev/input/js{}", slot - 1),
            event_dev: Some(format!("/dev/input/event{}", 16 + slot)),
            name: name.to_string(),
            raw_name: name.to_string(),
            icon: "🎮".to_string(),
            mac: mac.to_string(),
            connection: "BT".to_string(),
            bus: "0005".to_string(),
            vendor: "054c".to_string(),
            product: "0ce6".to_string(),
            hid_id: Some(format!("0005:054C:0CE6.000{slot}")),
            hid_driver: Some("playstation".to_string()),
            battery_percent: Some(pct),
            battery_status: "Discharging".to_string(),
            connected_since: 1000.0,
            session_seconds: 120,
        }
    }

    #[test]
    fn dbusmenu_ids_are_unique_and_serialize_cleanly() {
        let mut shared = TrayShared::new(
            AppConfig::default(),
            "/tmp".to_string(),
            true,
            "https://127.0.0.1:8006".to_string(),
            "123456".to_string(),
        );
        shared.controllers = vec![
            sample_ctrl(1, "AA:BB:CC:DD:EE:01", "DualSense (Black)", 80),
            sample_ctrl(2, "AA:BB:CC:DD:EE:02", "DualShock 4 (Green Camo)", 20),
            sample_ctrl(3, "AA:BB:CC:DD:EE:03", "DualSense (White)", 100),
        ];
        shared.rebuild_menu(1120.0);

        let ids: Vec<i32> = shared.menu_items.iter().map(|m| m.id).collect();
        let uniq: HashSet<i32> = ids.iter().copied().collect();
        assert_eq!(ids.len(), uniq.len(), "Menu item IDs must be unique");

        for item in &shared.menu_items {
            let _v = item_node_as_variant(item);
        }
    }

    #[test]
    fn icon_priority_and_passive_status() {
        let cfg = AppConfig::default();
        let (icon, _, status) = pick_icon_title_status(&cfg, &[]);
        assert_eq!(icon, "uzigamepad-ok");
        assert_eq!(status, "Passive");

        let ctrls = vec![
            sample_ctrl(1, "AA:BB:CC:DD:EE:01", "DualSense", 80),
            sample_ctrl(2, "AA:BB:CC:DD:EE:02", "DS4", 10),
        ];
        let (icon, title, status) = pick_icon_title_status(&cfg, &ctrls);
        assert_eq!(icon, "uzigamepad-critical");
        assert_eq!(status, "Active");
        assert!(title.contains("P1 DualSense: 80%"));
        assert!(title.contains("P2 DS4: 10%"));
    }
}
