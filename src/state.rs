//! Shared live state bridge between UziGamepad daemon/tray and the embedded HTTPS WebApp.

use crate::config::{AppConfig, ControllerConfigEntry, load_config, save_config};
use crate::devices::{
    ActionResult, ControllerInfo, disconnect_bluetooth, make_player_one, now_epoch_secs,
    swap_p1_p2,
};
use crate::notifications::{send_info_notification, send_notification};
use crate::rumble::{RumblePattern, rumble_controller};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast};
use zbus::Connection;

const MAX_HISTORY_POINTS: usize = 180;
const MAX_EVENTS: usize = 30;
const HISTORY_SAMPLE_INTERVAL_SECS: u64 = 30;

#[derive(Debug, Clone, Serialize)]
pub struct BatterySample {
    pub ts: u64,
    pub pct: u8,
    pub charging: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControllerSnapshot {
    pub id: String,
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
    pub is_bluetooth: bool,
    pub is_charging: bool,
    pub is_full: bool,
    pub connected_since: f64,
    pub session_seconds: u64,
    pub idle_seconds: u64,
    pub idle_timeout_seconds: u64,
    pub can_reorder: bool,
    pub battery_history: Vec<BatterySample>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SavedControllerSnapshot {
    pub mac: String,
    pub name: String,
    pub icon: String,
    pub connected: bool,
    pub last_seen_ts: Option<u64>,
    pub last_battery: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityEvent {
    pub ts: u64,
    pub kind: String,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsSnapshot {
    pub notifications: bool,
    pub low_battery_warning: u8,
    pub critical_battery_warning: u8,
    pub idle_auto_off_enabled: bool,
    pub idle_timeout_minutes: u64,
    pub ensure_bt_connectable: bool,
    pub web_port: u16,
    pub web_tls: bool,
    pub web_require_pin: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebStateSnapshot {
    pub now_ts: u64,
    pub controllers: Vec<ControllerSnapshot>,
    pub saved_controllers: Vec<SavedControllerSnapshot>,
    pub recent_events: Vec<ActivityEvent>,
    pub settings: SettingsSnapshot,
}

struct InnerState {
    cfg: AppConfig,
    controllers: Vec<ControllerInfo>,
    idle_seconds: HashMap<String, u64>,
    battery_history: HashMap<String, VecDeque<BatterySample>>,
    last_seen: HashMap<String, (u64, Option<u8>)>,
    events: VecDeque<ActivityEvent>,
}

pub struct AppBridge {
    inner: StdMutex<InnerState>,
    sys_conn: Option<Connection>,
    pub worker_lock: Arc<AsyncMutex<()>>,
    pub wake_notify: Arc<Notify>,
    pub disconnect_reasons: Arc<StdMutex<HashMap<String, &'static str>>>,
    pub reordering_until: Arc<StdMutex<f64>>,
    pub idle_reset_flag: Arc<std::sync::atomic::AtomicBool>,
    updates_tx: broadcast::Sender<()>,
}

impl AppBridge {
    pub fn new(
        cfg: AppConfig,
        sys_conn: Option<Connection>,
        worker_lock: Arc<AsyncMutex<()>>,
        wake_notify: Arc<Notify>,
        disconnect_reasons: Arc<StdMutex<HashMap<String, &'static str>>>,
        reordering_until: Arc<StdMutex<f64>>,
    ) -> Self {
        let (updates_tx, _) = broadcast::channel(32);
        Self {
            inner: StdMutex::new(InnerState {
                cfg,
                controllers: Vec::new(),
                idle_seconds: HashMap::new(),
                battery_history: HashMap::new(),
                last_seen: HashMap::new(),
                events: VecDeque::with_capacity(MAX_EVENTS),
            }),
            sys_conn,
            worker_lock,
            wake_notify,
            disconnect_reasons,
            reordering_until,
            idle_reset_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            updates_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.updates_tx.subscribe()
    }

    pub fn notify_clients(&self) {
        let _ = self.updates_tx.send(());
    }

    pub fn config(&self) -> AppConfig {
        self.inner.lock().unwrap().cfg.clone()
    }

    pub fn push_event(&self, kind: &str, title: impl Into<String>, detail: impl Into<String>) {
        let ts = now_epoch_secs() as u64;
        let mut g = self.inner.lock().unwrap();
        if g.events.len() >= MAX_EVENTS {
            g.events.pop_back();
        }
        g.events.push_front(ActivityEvent {
            ts,
            kind: kind.to_string(),
            title: title.into(),
            detail: detail.into(),
        });
        drop(g);
        self.notify_clients();
    }

    /// Update live snapshot from daemon poll loop.
    pub fn update_live(
        &self,
        cfg: &AppConfig,
        ctrls: &[ControllerInfo],
        idle_map: HashMap<String, u64>,
        now: f64,
    ) {
        let now_u64 = now as u64;
        let mut g = self.inner.lock().unwrap();
        g.cfg = cfg.clone();
        g.controllers = ctrls.to_vec();
        g.idle_seconds = idle_map;

        for ctrl in ctrls {
            let id = ctrl.identifier().to_string();
            if !ctrl.mac.is_empty() {
                g.last_seen
                    .insert(ctrl.mac.to_uppercase(), (now_u64, ctrl.battery_percent));
            }
            if let Some(pct) = ctrl.battery_percent {
                let hist = g.battery_history.entry(id).or_default();
                let should_push = match hist.back() {
                    None => true,
                    Some(last) => {
                        last.pct != pct
                            || last.charging != ctrl.is_charging()
                            || now_u64.saturating_sub(last.ts) >= HISTORY_SAMPLE_INTERVAL_SECS
                    }
                };
                if should_push {
                    if hist.len() >= MAX_HISTORY_POINTS {
                        hist.pop_front();
                    }
                    hist.push_back(BatterySample {
                        ts: now_u64,
                        pct,
                        charging: ctrl.is_charging(),
                    });
                }
            }
        }

        // Retain battery history only for currently connected controllers
        let active_ids: std::collections::HashSet<String> =
            ctrls.iter().map(|c| c.identifier().to_string()).collect();
        g.battery_history.retain(|k, _| active_ids.contains(k));
        drop(g);
        self.notify_clients();
    }

    pub fn snapshot(&self) -> WebStateSnapshot {
        let now = now_epoch_secs();
        let now_u64 = now as u64;
        let g = self.inner.lock().unwrap();
        let idle_timeout_seconds = g.cfg.idle_timeout_minutes.saturating_mul(60).max(60);

        let connected_macs: std::collections::HashSet<String> = g
            .controllers
            .iter()
            .filter(|c| !c.mac.is_empty())
            .map(|c| c.mac.to_uppercase())
            .collect();

        let controllers = g
            .controllers
            .iter()
            .map(|c| {
                let id = c.identifier().to_string();
                let idle_sec = g.idle_seconds.get(&id).copied().unwrap_or(0);
                let history = g
                    .battery_history
                    .get(&id)
                    .map(|q| q.iter().cloned().collect())
                    .unwrap_or_default();
                let can_reorder = c.hid_driver.as_deref().is_some_and(|s| !s.is_empty())
                    && c.hid_id.as_deref().is_some_and(|s| !s.is_empty());

                ControllerSnapshot {
                    id,
                    slot: c.slot,
                    js_index: c.js_index,
                    js_dev: c.js_dev.clone(),
                    event_dev: c.event_dev.clone(),
                    name: c.name.clone(),
                    raw_name: c.raw_name.clone(),
                    icon: c.icon.clone(),
                    mac: c.mac.clone(),
                    connection: c.connection.clone(),
                    bus: c.bus.clone(),
                    vendor: c.vendor.clone(),
                    product: c.product.clone(),
                    hid_id: c.hid_id.clone(),
                    hid_driver: c.hid_driver.clone(),
                    battery_percent: c.battery_percent,
                    battery_status: c.battery_status.clone(),
                    is_bluetooth: c.is_bluetooth(),
                    is_charging: c.is_charging(),
                    is_full: c.is_full(),
                    connected_since: c.connected_since,
                    session_seconds: c.session_seconds_at(now),
                    idle_seconds: idle_sec,
                    idle_timeout_seconds,
                    can_reorder,
                    battery_history: history,
                }
            })
            .collect();

        let saved_controllers = g
            .cfg
            .controllers
            .iter()
            .map(|(mac, entry)| {
                let norm = mac.to_uppercase();
                let (last_seen_ts, last_battery) = g
                    .last_seen
                    .get(&norm)
                    .map(|(ts, bat)| (Some(*ts), *bat))
                    .unwrap_or((None, None));
                SavedControllerSnapshot {
                    mac: norm.clone(),
                    name: if entry.name.trim().is_empty() {
                        norm.clone()
                    } else {
                        entry.name.clone()
                    },
                    icon: if entry.icon.trim().is_empty() {
                        "🎮".to_string()
                    } else {
                        entry.icon.clone()
                    },
                    connected: connected_macs.contains(&norm),
                    last_seen_ts,
                    last_battery,
                }
            })
            .collect();

        let settings = SettingsSnapshot {
            notifications: g.cfg.notifications,
            low_battery_warning: g.cfg.low_battery_warning,
            critical_battery_warning: g.cfg.critical_battery_warning,
            idle_auto_off_enabled: g.cfg.idle_auto_off_enabled,
            idle_timeout_minutes: g.cfg.idle_timeout_minutes,
            ensure_bt_connectable: g.cfg.ensure_bt_connectable,
            web_port: g.cfg.web_port,
            web_tls: g.cfg.web_tls,
            web_require_pin: g.cfg.web_require_pin,
        };

        WebStateSnapshot {
            now_ts: now_u64,
            controllers,
            saved_controllers,
            recent_events: g.events.iter().cloned().collect(),
            settings,
        }
    }

    pub fn find_event_dev(&self, id: &str) -> Option<(String, String)> {
        let g = self.inner.lock().unwrap();
        let needle = id.trim();
        g.controllers
            .iter()
            .find(|c| {
                c.identifier().eq_ignore_ascii_case(needle)
                    || c.mac.eq_ignore_ascii_case(needle)
                    || c.js_dev == needle
            })
            .and_then(|c| c.event_dev.clone().map(|ev| (ev, c.name.clone())))
    }

    pub async fn swap_slots(&self) -> ActionResult {
        let _guard = self.worker_lock.lock().await;
        let (cfg, ctrls) = {
            let g = self.inner.lock().unwrap();
            (g.cfg.clone(), g.controllers.clone())
        };
        if ctrls.len() < 2 {
            return ActionResult::err(
                "Need at least 2 connected controllers to swap P1 and P2.",
                "too_few",
            );
        }
        *self.reordering_until.lock().unwrap() = now_epoch_secs() + 4.0;
        let res = swap_p1_p2(&cfg, &ctrls).await;
        if res.ok {
            self.push_event("reorder", "Swapped P1 ↔ P2", &res.message);
            send_info_notification(&cfg, "🔀 Swapped P1 ↔ P2", &res.message);
        } else {
            send_notification(&cfg, "Reorder Failed", &res.message, "critical", "input-gaming");
        }
        self.wake_notify.notify_one();
        res
    }

    pub async fn make_p1(&self, id: &str) -> ActionResult {
        let _guard = self.worker_lock.lock().await;
        let (cfg, ctrls) = {
            let g = self.inner.lock().unwrap();
            (g.cfg.clone(), g.controllers.clone())
        };
        let Some(target) = ctrls
            .iter()
            .find(|c| c.identifier().eq_ignore_ascii_case(id) || c.mac.eq_ignore_ascii_case(id))
            .cloned()
        else {
            return ActionResult::err("Controller not found.", "not_found");
        };
        *self.reordering_until.lock().unwrap() = now_epoch_secs() + 4.0;
        let res = make_player_one(&cfg, &ctrls, &target).await;
        if res.ok {
            self.push_event("reorder", format!("{} moved to P1", target.name), &res.message);
            send_info_notification(&cfg, &format!("⬆️ {} is now P1", target.name), &res.message);
        } else {
            send_notification(&cfg, "Reorder Failed", &res.message, "critical", "input-gaming");
        }
        self.wake_notify.notify_one();
        res
    }

    pub async fn power_off(&self, id: &str) -> ActionResult {
        let _guard = self.worker_lock.lock().await;
        let (cfg, ctrls) = {
            let g = self.inner.lock().unwrap();
            (g.cfg.clone(), g.controllers.clone())
        };

        if id.trim().eq_ignore_ascii_case("all") {
            let bt: Vec<ControllerInfo> = ctrls
                .into_iter()
                .filter(|c| c.is_bluetooth() && !c.mac.is_empty())
                .collect();
            if bt.is_empty() {
                return ActionResult::err("No Bluetooth controllers connected.", "none");
            }
            {
                let mut reasons = self.disconnect_reasons.lock().unwrap();
                for c in &bt {
                    reasons.insert(c.identifier().to_string(), "manual");
                }
            }
            let mut turned_off = Vec::new();
            let mut errors = Vec::new();
            for ctrl in &bt {
                let r = disconnect_bluetooth(&ctrl.mac, self.sys_conn.as_ref()).await;
                if r.ok {
                    turned_off.push(ctrl.name.clone());
                } else {
                    self.disconnect_reasons
                        .lock()
                        .unwrap()
                        .remove(ctrl.identifier());
                    errors.push(format!("{}: {}", ctrl.name, r.message));
                }
            }
            self.wake_notify.notify_one();
            if !turned_off.is_empty() {
                let msg = turned_off.join(", ");
                self.push_event("off", "Turned off all controllers", &msg);
                send_info_notification(&cfg, "⏻ Turned Off All Controllers", &msg);
            }
            return if errors.is_empty() {
                ActionResult::ok(format!("Turned off {}", turned_off.join(", ")))
            } else {
                ActionResult::err(errors.join("; "), "bt_error")
            };
        }

        let Some(target) = ctrls
            .iter()
            .find(|c| c.identifier().eq_ignore_ascii_case(id) || c.mac.eq_ignore_ascii_case(id))
            .cloned()
        else {
            return ActionResult::err("Controller not found.", "not_found");
        };

        if !target.is_bluetooth() || target.mac.is_empty() {
            return ActionResult::err(
                format!("{} is USB-connected and cannot be powered off via Bluetooth.", target.name),
                "usb_connected",
            );
        }

        self.disconnect_reasons
            .lock()
            .unwrap()
            .insert(target.identifier().to_string(), "manual");

        let res = disconnect_bluetooth(&target.mac, self.sys_conn.as_ref()).await;
        if res.ok {
            self.push_event("off", format!("Turned off {}", target.name), &target.mac);
            send_info_notification(
                &cfg,
                &format!("⏻ Turned Off: {}", target.name),
                "Disconnected via UziGamepad WebApp.",
            );
        } else {
            self.disconnect_reasons
                .lock()
                .unwrap()
                .remove(target.identifier());
        }
        self.wake_notify.notify_one();
        res
    }

    pub async fn rumble(&self, id: &str, pattern: RumblePattern) -> ActionResult {
        let Some((ev_path, name)) = self.find_event_dev(id) else {
            return ActionResult::err("Controller not connected or has no event node.", "not_found");
        };
        let res = rumble_controller(ev_path, name.clone(), pattern).await;
        if res.ok {
            self.push_event("rumble", format!("Pinged {name}"), &res.message);
        }
        res
    }

    pub fn update_settings(&self, patch: SettingsPatch) -> ActionResult {
        let mut cfg = load_config();
        let prev_idle = cfg.idle_auto_off_enabled;

        if let Some(v) = patch.notifications {
            cfg.notifications = v;
        }
        if let Some(v) = patch.low_battery_warning {
            cfg.low_battery_warning = v.clamp(5, 80);
        }
        if let Some(v) = patch.critical_battery_warning {
            cfg.critical_battery_warning = v.clamp(1, cfg.low_battery_warning.saturating_sub(1).max(1));
        }
        if let Some(v) = patch.idle_auto_off_enabled {
            cfg.idle_auto_off_enabled = v;
        }
        if let Some(v) = patch.idle_timeout_minutes {
            cfg.idle_timeout_minutes = v.clamp(1, 240);
        }
        if let Some(v) = patch.ensure_bt_connectable {
            cfg.ensure_bt_connectable = v;
        }

        if let Err(e) = save_config(&cfg) {
            return ActionResult::err(format!("Failed saving config: {e}"), "io_error");
        }

        if !prev_idle && cfg.idle_auto_off_enabled {
            self.idle_reset_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        self.inner.lock().unwrap().cfg = cfg;
        self.push_event("settings", "Settings updated", "Saved to config.json");
        self.wake_notify.notify_one();
        ActionResult::ok("Settings saved.")
    }

    pub fn upsert_profile(&self, mac: &str, name: &str, icon: &str) -> ActionResult {
        let norm_mac = mac.trim().to_uppercase();
        if norm_mac.len() != 17 || norm_mac.split(':').count() != 6 {
            return ActionResult::err(
                "Invalid Bluetooth MAC address (expected AA:BB:CC:DD:EE:FF).",
                "invalid_mac",
            );
        }
        let clean_name = name.trim();
        if clean_name.is_empty() {
            return ActionResult::err("Controller name cannot be empty.", "invalid_name");
        }
        let clean_icon = if icon.trim().is_empty() {
            "🎮".to_string()
        } else {
            icon.trim().to_string()
        };

        let mut cfg = load_config();
        // Remove any case-variant duplicate key
        let existing_keys: Vec<String> = cfg
            .controllers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(&norm_mac))
            .cloned()
            .collect();
        for k in existing_keys {
            cfg.controllers.remove(&k);
        }

        cfg.controllers.insert(
            norm_mac.clone(),
            ControllerConfigEntry {
                name: clean_name.to_string(),
                icon: clean_icon.clone(),
            },
        );

        if let Err(e) = save_config(&cfg) {
            return ActionResult::err(format!("Failed saving config: {e}"), "io_error");
        }
        self.inner.lock().unwrap().cfg = cfg;
        self.push_event(
            "profile",
            format!("Saved profile: {clean_icon} {clean_name}"),
            norm_mac,
        );
        self.wake_notify.notify_one();
        ActionResult::ok(format!("Saved profile for {clean_name}."))
    }

    pub fn delete_profile(&self, mac: &str) -> ActionResult {
        let norm_mac = mac.trim().to_uppercase();
        let mut cfg = load_config();
        let existing_keys: Vec<String> = cfg
            .controllers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(&norm_mac))
            .cloned()
            .collect();
        if existing_keys.is_empty() {
            return ActionResult::err("Profile not found.", "not_found");
        }
        for k in existing_keys {
            cfg.controllers.remove(&k);
        }
        if let Err(e) = save_config(&cfg) {
            return ActionResult::err(format!("Failed saving config: {e}"), "io_error");
        }
        self.inner.lock().unwrap().cfg = cfg;
        self.push_event("profile", "Removed saved profile", norm_mac);
        self.wake_notify.notify_one();
        ActionResult::ok("Profile removed.")
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct SettingsPatch {
    pub notifications: Option<bool>,
    pub low_battery_warning: Option<u8>,
    pub critical_battery_warning: Option<u8>,
    pub idle_auto_off_enabled: Option<bool>,
    pub idle_timeout_minutes: Option<u64>,
    pub ensure_bt_connectable: Option<bool>,
}
