//! Configuration management for UziGamepad.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_REORDER_HELPER: &str = "/usr/local/sbin/uzigamepad-hid-reorder";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerProfile {
    pub name: String,
    #[serde(default = "default_icon")]
    pub icon: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerConfigEntry {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_icon")]
    pub icon: String,
}

fn default_icon() -> String {
    "🎮".to_string()
}

fn default_true() -> bool {
    true
}

fn default_low_battery() -> u8 {
    25
}

fn default_critical_battery() -> u8 {
    10
}

fn default_idle_timeout_minutes() -> u64 {
    15
}

fn default_poll_interval_sec() -> u64 {
    2
}

fn default_idle_poll_interval_sec() -> u64 {
    10
}

fn default_reorder_helper() -> String {
    DEFAULT_REORDER_HELPER.to_string()
}

fn default_web_bind() -> String {
    "0.0.0.0".to_string()
}

fn default_web_port() -> u16 {
    8006
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_true")]
    pub notifications: bool,
    #[serde(default = "default_low_battery")]
    pub low_battery_warning: u8,
    #[serde(default = "default_critical_battery")]
    pub critical_battery_warning: u8,
    #[serde(default = "default_true")]
    pub idle_auto_off_enabled: bool,
    #[serde(default = "default_idle_timeout_minutes")]
    pub idle_timeout_minutes: u64,
    #[serde(default = "default_true")]
    pub ensure_bt_connectable: bool,
    #[serde(default = "default_poll_interval_sec")]
    pub poll_interval_sec: u64,
    #[serde(default = "default_idle_poll_interval_sec")]
    pub idle_poll_interval_sec: u64,
    #[serde(default = "default_reorder_helper")]
    pub reorder_helper: String,
    #[serde(default = "default_true")]
    pub web_enabled: bool,
    #[serde(default = "default_web_bind")]
    pub web_bind: String,
    #[serde(default = "default_web_port")]
    pub web_port: u16,
    #[serde(default = "default_true")]
    pub web_tls: bool,
    #[serde(default = "default_true")]
    pub web_require_pin: bool,
    #[serde(default)]
    pub controllers: BTreeMap<String, ControllerConfigEntry>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            notifications: default_true(),
            low_battery_warning: default_low_battery(),
            critical_battery_warning: default_critical_battery(),
            idle_auto_off_enabled: default_true(),
            idle_timeout_minutes: default_idle_timeout_minutes(),
            ensure_bt_connectable: default_true(),
            poll_interval_sec: default_poll_interval_sec(),
            idle_poll_interval_sec: default_idle_poll_interval_sec(),
            reorder_helper: default_reorder_helper(),
            web_enabled: default_true(),
            web_bind: default_web_bind(),
            web_port: default_web_port(),
            web_tls: default_true(),
            web_require_pin: default_true(),
            controllers: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub fn web_scheme(&self) -> &'static str {
        if self.web_tls { "https" } else { "http" }
    }

    pub fn get_profile(&self, mac: &str, fallback_name: &str) -> ControllerProfile {
        let norm = mac.to_uppercase();
        let entry = self.controllers.get(&norm).or_else(|| {
            self.controllers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&norm))
                .map(|(_, v)| v)
        });

        if let Some(e) = entry {
            let name = if e.name.trim().is_empty() {
                fallback_name.to_string()
            } else {
                e.name.clone()
            };
            let icon = if e.icon.trim().is_empty() {
                default_icon()
            } else {
                e.icon.clone()
            };
            ControllerProfile { name, icon }
        } else {
            ControllerProfile {
                name: fallback_name.to_string(),
                icon: default_icon(),
            }
        }
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("uzigamepad");
    }
    home_dir().join(".config").join("uzigamepad")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("UZIGAMEPAD_DATA_DIR")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("uzigamepad");
    }
    home_dir().join(".local").join("share").join("uzigamepad")
}

pub fn icons_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("UZIGAMEPAD_ICONS_DIR")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    let installed = data_dir().join("icons");
    if installed.is_dir() {
        return installed;
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join("icons");
        if local.is_dir() {
            return local;
        }
    }
    installed
}

pub fn load_config() -> AppConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> AppConfig {
    if !path.exists() {
        let cfg = AppConfig::default();
        let _ = save_config_to(&cfg, path);
        return cfg;
    }

    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<AppConfig>(&raw).unwrap_or_default(),
        Err(_) => AppConfig::default(),
    }
}

pub fn save_config(cfg: &AppConfig) -> std::io::Result<()> {
    save_config_to(cfg, &config_path())
}

pub fn save_config_to(cfg: &AppConfig, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    json.push('\n');
    fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn config_roundtrip_and_profiles() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.json");

        let mut cfg = load_config_from(&cfg_path);
        assert!(cfg_path.exists());
        assert_eq!(cfg.idle_timeout_minutes, 15);
        assert!(cfg.idle_auto_off_enabled);
        assert!(cfg.controllers.is_empty());

        cfg.controllers.insert(
            "AA:BB:CC:DD:EE:01".into(),
            ControllerConfigEntry {
                name: "DualSense (Black)".into(),
                icon: "⚫".into(),
            },
        );
        cfg.controllers.insert(
            "AA:BB:CC:DD:EE:02".into(),
            ControllerConfigEntry {
                name: "DualShock 4 (Green Camo)".into(),
                icon: "🟢".into(),
            },
        );

        let p_ds = cfg.get_profile("aa:bb:cc:dd:ee:01", "Fallback");
        assert_eq!(p_ds.name, "DualSense (Black)");
        assert_eq!(p_ds.icon, "⚫");

        let p_ds4 = cfg.get_profile("AA:BB:CC:DD:EE:02", "Fallback");
        assert_eq!(p_ds4.name, "DualShock 4 (Green Camo)");
        assert_eq!(p_ds4.icon, "🟢");

        let p_unknown = cfg.get_profile("11:22:33:44:55:66", "Xbox Controller");
        assert_eq!(p_unknown.name, "Xbox Controller");
        assert_eq!(p_unknown.icon, "🎮");

        cfg.idle_timeout_minutes = 20;
        save_config_to(&cfg, &cfg_path).unwrap();

        let reloaded = load_config_from(&cfg_path);
        assert_eq!(reloaded.idle_timeout_minutes, 20);
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(raw["idle_timeout_minutes"], 20);
    }
}
