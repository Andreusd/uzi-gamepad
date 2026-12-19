//! Desktop notifications for UziGamepad.

use crate::config::AppConfig;
use std::process::{Command, Stdio};
use tracing::debug;

/// Send a GNOME desktop notification via `notify-send` if notifications are enabled.
pub fn send_notification(cfg: &AppConfig, title: &str, body: &str, urgency: &str, icon: &str) {
    if !cfg.notifications {
        return;
    }

    let result = Command::new("notify-send")
        .args([
            "-a",
            "UziGamepad",
            "-u",
            urgency,
            "-i",
            icon,
            title,
            body,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    if let Err(err) = result {
        debug!("Failed to send notification: {}", err);
    }
}

pub fn send_info_notification(cfg: &AppConfig, title: &str, body: &str) {
    send_notification(cfg, title, body, "normal", "input-gaming");
}
