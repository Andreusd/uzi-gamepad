"""Desktop notifications for UziController."""

from __future__ import annotations

import logging
import shutil
import subprocess

from .config import AppConfig

logger = logging.getLogger("uzicontroller.notifications")


def send_notification(
    cfg: AppConfig,
    title: str,
    body: str,
    urgency: str = "normal",
    icon: str = "input-gaming",
) -> None:
    """Send a GNOME desktop notification via notify-send if enabled."""
    if not cfg.notifications:
        return
    if not shutil.which("notify-send"):
        return
    try:
        subprocess.Popen(
            [
                "notify-send",
                "-a",
                "UziController",
                "-u",
                urgency,
                "-i",
                icon,
                title,
                body,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except Exception as exc:
        logger.debug("Failed to send notification: %s", exc)
