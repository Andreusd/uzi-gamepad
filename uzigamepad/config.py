"""Configuration management for UziGamepad."""

from __future__ import annotations

import json
import os
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

CONFIG_DIR = Path(os.path.expanduser("~/.config/uzigamepad"))
CONFIG_PATH = CONFIG_DIR / "config.json"

DEFAULT_CONTROLLERS: dict[str, dict[str, str]] = {}


@dataclass
class ControllerProfile:
    name: str
    icon: str = "🎮"


@dataclass
class AppConfig:
    notifications: bool = True
    low_battery_warning: int = 25
    critical_battery_warning: int = 10
    idle_auto_off_enabled: bool = True
    idle_timeout_minutes: int = 15
    ensure_bt_connectable: bool = True
    poll_interval_sec: int = 2
    idle_poll_interval_sec: int = 10
    reorder_helper: str = "/usr/local/sbin/uzigamepad-hid-reorder"
    controllers: dict[str, dict[str, str]] = field(
        default_factory=lambda: {k: dict(v) for k, v in DEFAULT_CONTROLLERS.items()}
    )

    def get_profile(self, mac: str, fallback_name: str) -> ControllerProfile:
        norm = mac.upper() if mac else ""
        entry = self.controllers.get(norm)
        if not entry:
            # Case-insensitive lookup in case user edited config in lowercase
            for k, v in self.controllers.items():
                if k.upper() == norm:
                    entry = v
                    break
        if isinstance(entry, dict):
            return ControllerProfile(
                name=str(entry.get("name") or fallback_name),
                icon=str(entry.get("icon") or "🎮"),
            )
        return ControllerProfile(name=fallback_name, icon="🎮")

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def load_config(path: Path = CONFIG_PATH) -> AppConfig:
    """Load configuration from disk, creating defaults on first run."""
    if not path.exists():
        cfg = AppConfig()
        save_config(cfg, path)
        return cfg

    try:
        with path.open("r", encoding="utf-8") as fh:
            raw = json.load(fh)
    except (OSError, json.JSONDecodeError):
        return AppConfig()

    defaults = AppConfig().to_dict()
    merged: dict[str, Any] = dict(defaults)
    for key in defaults:
        if key in raw:
            merged[key] = raw[key]

    if not isinstance(merged.get("controllers"), dict):
        merged["controllers"] = {k: dict(v) for k, v in DEFAULT_CONTROLLERS.items()}

    return AppConfig(**merged)


def save_config(cfg: AppConfig, path: Path = CONFIG_PATH) -> None:
    """Persist configuration to disk."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8") as fh:
        json.dump(cfg.to_dict(), fh, indent=2, ensure_ascii=False)
        fh.write("\n")
