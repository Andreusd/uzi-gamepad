#!/usr/bin/env python3
"""Native Linux system tray indicator (StatusNotifierItem + DBusMenu) for UziController."""

from __future__ import annotations

import logging
import os
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Callable, Optional

# Allow running directly (`python3 uzicontroller/tray.py`) or as module (`python3 -m uzicontroller.tray`)
PROJECT_ROOT = Path(__file__).resolve().parent.parent
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

from uzicontroller.config import CONFIG_PATH, AppConfig, load_config, save_config
from uzicontroller.devices import (
    ControllerInfo,
    disconnect_bluetooth,
    discover_controllers,
    format_duration,
    make_player_one,
    swap_p1_p2,
)
from uzicontroller.idle import IdleMonitor
from uzicontroller.notifications import send_notification

logger = logging.getLogger("uzicontroller.tray")
ICONS_DIR = str(PROJECT_ROOT / "icons")


def _battery_badge(ctrl: ControllerInfo) -> str:
    pct = f"{ctrl.battery_percent}%" if ctrl.battery_percent is not None else "N/A"
    if ctrl.is_charging:
        return f"⚡ {pct}"
    if ctrl.is_full:
        return f"🔋 {pct}"
    if ctrl.battery_percent is not None and ctrl.battery_percent <= 25:
        return f"🪫 {pct}"
    return f"🔋 {pct}"


def _connection_and_charge_text(ctrl: ControllerInfo) -> str:
    parts = [ctrl.connection]
    if ctrl.is_charging:
        parts.append("Charging ⚡")
    elif ctrl.is_full:
        parts.append("Full")
    elif ctrl.battery_status and ctrl.battery_status != "Unknown":
        parts.append(ctrl.battery_status)
    return " · ".join(parts)


class StatusNotifierItem(dbus.service.Object):
    """Implements org.kde.StatusNotifierItem with Passive auto-hide when 0 controllers connected."""

    def __init__(self, bus: dbus.Bus, object_path: str, menu_path: str, app: "UziControllerTrayApp"):
        super().__init__(bus, object_path)
        self.menu_path = menu_path
        self.app = app
        self.icon_name = "uzicontroller-ok"
        self.title = "UziController"
        self.status = "Passive"  # Hidden until 1+ controllers connect

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface: str, prop: str):
        return self.GetAll(interface).get(prop, "")

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface: str):
        return {
            "Category": "Hardware",
            "Id": "uzicontroller",
            "Title": self.title,
            "Status": self.status,
            "IconName": self.icon_name,
            "IconThemePath": ICONS_DIR,
            "Menu": dbus.ObjectPath(self.menu_path),
            "ItemIsMenu": True,
        }

    @dbus.service.signal("org.kde.StatusNotifierItem")
    def NewIcon(self):
        pass

    @dbus.service.signal("org.kde.StatusNotifierItem")
    def NewStatus(self, status: str):
        pass

    @dbus.service.signal("org.kde.StatusNotifierItem")
    def NewTitle(self):
        pass

    @dbus.service.method("org.kde.StatusNotifierItem", in_signature="ii", out_signature="")
    def Activate(self, x: int = 0, y: int = 0):
        pass

    @dbus.service.method("org.kde.StatusNotifierItem", in_signature="ii", out_signature="")
    def SecondaryActivate(self, x: int = 0, y: int = 0):
        pass

    @dbus.service.method("org.kde.StatusNotifierItem", in_signature="is", out_signature="")
    def Scroll(self, delta: int, orientation: str):
        pass

    def update_state(self, icon_name: str, title: str, status: str) -> None:
        if self.icon_name != icon_name:
            self.icon_name = icon_name
            self.NewIcon()
        if self.title != title:
            self.title = title
            self.NewTitle()
        if self.status != status:
            self.status = status
            self.NewStatus(status)


class DBusMenu(dbus.service.Object):
    """Implements com.canonical.dbusmenu for GNOME AppIndicator dropdown."""

    # Fixed, non-overlapping item IDs so GNOME AppIndicator never recycles a
    # separator widget for a clickable item when dynamic rows appear/disappear.
    ID_HEADER = 10
    ID_SEP_TOP = 20
    # Per-controller block: 100 + slot_idx * 10 (+0 title, +1 subline, +2 off, +3 make P1)
    ID_CTRL_BASE = 100
    ID_SEP_ACTIONS = 200
    ID_ACT_SWAP = 210
    ID_ACT_OFF_ALL = 211
    ID_ACT_IDLE_TOGGLE = 212
    ID_SEP_UTIL = 250
    ID_UTIL_LOGS = 260
    ID_UTIL_CFG = 261
    ID_UTIL_RESTART = 262

    def __init__(self, bus: dbus.Bus, object_path: str, app: "UziControllerTrayApp"):
        super().__init__(bus, object_path)
        self.app = app
        self.revision = 1
        self.callbacks: dict[int, Callable[[], None]] = {}

    def _item(
        self,
        item_id: int,
        label: str,
        enabled: bool = True,
        cb: Optional[Callable[[], None]] = None,
    ):
        if cb is not None:
            self.callbacks[item_id] = cb
        return (
            dbus.Int32(item_id),
            dbus.Dictionary(
                {
                    "type": dbus.String("standard", variant_level=1),
                    "label": dbus.String(label, variant_level=1),
                    "enabled": dbus.Boolean(enabled, variant_level=1),
                    "visible": dbus.Boolean(True, variant_level=1),
                },
                signature="sv",
            ),
            dbus.Array([], signature="v"),
        )

    def _separator(self, item_id: int):
        return (
            dbus.Int32(item_id),
            dbus.Dictionary(
                {
                    "type": dbus.String("separator", variant_level=1),
                    "visible": dbus.Boolean(True, variant_level=1),
                },
                signature="sv",
            ),
            dbus.Array([], signature="v"),
        )

    @dbus.service.method("com.canonical.dbusmenu", in_signature="iias", out_signature="u(ia{sv}av)")
    def GetLayout(self, parent_id: int, recursion_depth: int, property_names: list):
        items = []
        self.callbacks.clear()

        ctrls = self.app.controllers
        count = len(ctrls)
        now = time.time()

        # 1. Header
        header = f"🎮 UziController — {count} Connected" if count else "🎮 UziController — None Connected"
        items.append(self._item(self.ID_HEADER, header, enabled=False))
        items.append(self._separator(self.ID_SEP_TOP))

        # 2. Per-controller entries
        for idx, ctrl in enumerate(ctrls[:8]):
            base = self.ID_CTRL_BASE + idx * 10
            bat = _battery_badge(ctrl)
            title_line = f"{ctrl.icon} P{ctrl.slot} · {ctrl.name} — {bat}"
            items.append(self._item(base, title_line, enabled=False))

            dur = format_duration(ctrl.session_seconds(now))
            sub_line = f"    {_connection_and_charge_text(ctrl)} · Connected {dur}"
            items.append(self._item(base + 1, sub_line, enabled=False))

            if ctrl.is_bluetooth and ctrl.mac:
                mac = ctrl.mac
                name = ctrl.name
                items.append(
                    self._item(
                        base + 2,
                        f"    ⏻ Turn Off {name}",
                        enabled=True,
                        cb=lambda m=mac, n=name: self.app.turn_off_one_async(m, n),
                    )
                )

            if count >= 3 and ctrl.slot > 1:
                ident = ctrl.identifier
                items.append(
                    self._item(
                        base + 3,
                        f"    ⬆️ Move {ctrl.name} to P1",
                        enabled=True,
                        cb=lambda key=ident: self.app.make_p1_async(key),
                    )
                )

        if count > 0:
            items.append(self._separator(self.ID_SEP_ACTIONS))

        # 3. Group / global controller actions
        if count == 2:
            items.append(
                self._item(
                    self.ID_ACT_SWAP,
                    "🔀 Swap P1 ↔ P2",
                    enabled=True,
                    cb=self.app.swap_slots_async,
                )
            )

        bt_count = sum(1 for c in ctrls if c.is_bluetooth and c.mac)
        if bt_count >= 2:
            items.append(
                self._item(
                    self.ID_ACT_OFF_ALL,
                    "⏻ Turn Off All Controllers",
                    enabled=True,
                    cb=self.app.turn_off_all_async,
                )
            )

        idle_mark = "☑" if self.app.cfg.idle_auto_off_enabled else "☐"
        items.append(
            self._item(
                self.ID_ACT_IDLE_TOGGLE,
                f"{idle_mark} Auto-Off Idle ({self.app.cfg.idle_timeout_minutes} min)",
                enabled=True,
                cb=self.app.toggle_idle_auto_off,
            )
        )

        items.append(self._separator(self.ID_SEP_UTIL))

        # 4. Utility actions
        items.append(self._item(self.ID_UTIL_LOGS, "📋 View Live Logs (Terminal)", enabled=True, cb=open_terminal_logs))
        items.append(self._item(self.ID_UTIL_CFG, "⚙️ Edit Configuration", enabled=True, cb=open_config_file))
        items.append(self._item(self.ID_UTIL_RESTART, "🔄 Restart Tray Service", enabled=True, cb=self.app.restart_service))

        root = (
            dbus.Int32(0),
            dbus.Dictionary({}, signature="sv"),
            dbus.Array(items, signature="(ia{sv}av)"),
        )
        return (dbus.UInt32(self.revision), root)

    @dbus.service.method("com.canonical.dbusmenu", in_signature="aias", out_signature="a(ia{sv})")
    def GetGroupProperties(self, ids: list, property_names: list):
        return []

    @dbus.service.method("com.canonical.dbusmenu", in_signature="is", out_signature="v")
    def GetProperty(self, id: int, name: str):
        return ""

    @dbus.service.method("com.canonical.dbusmenu", in_signature="isvu", out_signature="")
    def Event(self, id: int, event_id: str, data: str, timestamp: int):
        if event_id == "clicked":
            cb = self.callbacks.get(int(id))
            if cb:
                cb()

    @dbus.service.signal("com.canonical.dbusmenu", signature="ui")
    def LayoutUpdated(self, revision: int, parent: int):
        pass

    def notify_update(self):
        self.revision += 1
        self.LayoutUpdated(self.revision, 0)


class UziControllerTrayApp:
    """Main daemon driving SNI tray, notifications, idle auto-off, and HID reordering."""

    def __init__(self):
        self.cfg: AppConfig = load_config()
        self.controllers: list[ControllerInfo] = []
        self._known_map: dict[str, ControllerInfo] = {}
        self._session_starts: dict[str, float] = {}
        self._battery_warned: dict[str, str] = {}  # key -> "low" | "critical"
        self._disconnect_reasons: dict[str, str] = {}  # key -> "manual" | "idle"
        self._reordering_until: float = 0.0
        self._initialized: bool = False
        self._worker_lock = threading.Lock()
        self._last_signature: Optional[tuple] = None

        self.idle_monitor = IdleMonitor()
        self.idle_monitor.start()

        dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
        self.bus = dbus.SessionBus()

        self.menu = DBusMenu(self.bus, "/MenuBar", self)
        self.sni = StatusNotifierItem(self.bus, "/StatusNotifierItem", "/MenuBar", self)

        pid = os.getpid()
        self.bus_name = dbus.service.BusName(
            f"org.kde.StatusNotifierItem-{pid}-1",
            self.bus,
        )

        self.register_tray()
        self.refresh_state(force_menu=True)
        self._initialized = True
        GLib.timeout_add_seconds(max(1, int(self.cfg.poll_interval_sec)), self.periodic_check)

    def register_tray(self) -> None:
        for watcher_name in ("org.kde.StatusNotifierWatcher", "org.ayatana.StatusNotifierWatcher"):
            try:
                watcher = self.bus.get_object(watcher_name, "/StatusNotifierWatcher")
                watcher.RegisterStatusNotifierItem("/StatusNotifierItem", dbus_interface=watcher_name)
                logger.info("Registered UziController tray with %s", watcher_name)
                return
            except Exception:
                pass
        logger.debug("StatusNotifierWatcher not found; relying on AppIndicator bus discovery.")

    def _pick_icon_title_status(self, ctrls: list[ControllerInfo]) -> tuple[str, str, str]:
        if not ctrls:
            return "uzicontroller-ok", "UziController", "Passive"

        # Highest priority visual: critical battery -> low battery -> charging -> ok
        non_charging_pcts = [
            c.battery_percent
            for c in ctrls
            if c.battery_percent is not None and not c.is_charging
        ]
        lowest = min(non_charging_pcts) if non_charging_pcts else None

        if lowest is not None and lowest <= self.cfg.critical_battery_warning:
            icon = "uzicontroller-critical"
        elif lowest is not None and lowest <= self.cfg.low_battery_warning:
            icon = "uzicontroller-low"
        elif any(c.is_charging for c in ctrls):
            icon = "uzicontroller-charging"
        else:
            icon = "uzicontroller-ok"

        summary_parts = []
        for c in ctrls:
            pct = f"{c.battery_percent}%" if c.battery_percent is not None else "N/A"
            chg = "⚡" if c.is_charging else ""
            summary_parts.append(f"P{c.slot} {c.name}: {pct}{chg}")
        title = " | ".join(summary_parts)
        return icon, title, "Active"

    def _process_lifecycle_and_alerts(self, ctrls: list[ControllerInfo], now: float) -> None:
        in_reorder_window = now < self._reordering_until
        current_map = {c.identifier: c for c in ctrls}

        # Record session start times for new controllers
        for key, ctrl in current_map.items():
            if key not in self._session_starts:
                self._session_starts[key] = ctrl.connected_since

        # Detect newly connected controllers (skip notifications on startup & during reorder)
        if self._initialized and not in_reorder_window:
            for key, ctrl in current_map.items():
                if key not in self._known_map:
                    pct = f"{ctrl.battery_percent}%" if ctrl.battery_percent is not None else "N/A"
                    send_notification(
                        self.cfg,
                        f"{ctrl.icon} {ctrl.name} Connected",
                        f"P{ctrl.slot} · {pct} · {_connection_and_charge_text(ctrl)}",
                    )

            # Detect disconnected controllers
            for key, prev in list(self._known_map.items()):
                if key not in current_map:
                    reason = self._disconnect_reasons.pop(key, None)
                    if reason is None:
                        send_notification(
                            self.cfg,
                            f"{prev.icon} {prev.name} Disconnected",
                            f"Session lasted {format_duration(prev.session_seconds(now))}.",
                        )
                    self._session_starts.pop(key, None)
                    self._battery_warned.pop(key, None)
        elif not in_reorder_window:
            # Startup: seed battery warning state silently if already low? Better to notify once if low!
            pass

        if not in_reorder_window:
            self._known_map = current_map

        # Low-battery alerts
        for key, ctrl in current_map.items():
            pct = ctrl.battery_percent
            if pct is None:
                continue

            if ctrl.is_charging or ctrl.is_full:
                if pct > self.cfg.low_battery_warning + 5:
                    self._battery_warned.pop(key, None)
                continue

            prev_warn = self._battery_warned.get(key)
            if pct <= self.cfg.critical_battery_warning and prev_warn != "critical":
                self._battery_warned[key] = "critical"
                send_notification(
                    self.cfg,
                    f"🪫 {ctrl.name} Critical Battery ({pct}%)",
                    f"P{ctrl.slot} is nearly empty — plug in to charge soon.",
                    urgency="critical",
                    icon="battery-caution",
                )
            elif pct <= self.cfg.low_battery_warning and prev_warn is None:
                self._battery_warned[key] = "low"
                send_notification(
                    self.cfg,
                    f"🪫 {ctrl.name} Low Battery ({pct}%)",
                    f"P{ctrl.slot} battery is at {pct}%.",
                    urgency="normal",
                    icon="battery-low",
                )

    def _check_idle_timeouts(self, ctrls: list[ControllerInfo], now: float) -> None:
        if not self.cfg.idle_auto_off_enabled or now < self._reordering_until:
            return
        timeout_sec = max(60, int(self.cfg.idle_timeout_minutes) * 60)
        for ctrl in ctrls:
            if not ctrl.is_bluetooth or not ctrl.mac:
                continue
            idle_sec = self.idle_monitor.idle_seconds(ctrl.identifier, now)
            if idle_sec >= timeout_sec:
                logger.info(
                    "Auto-turning off %s (%s) after %.0fs idle",
                    ctrl.name,
                    ctrl.mac,
                    idle_sec,
                )
                self._disconnect_reasons[ctrl.identifier] = "idle"
                self._run_in_worker(
                    lambda c=ctrl: self._do_disconnect(c, reason="idle"),
                    f"idle-off-{ctrl.mac}",
                )

    def refresh_state(self, force_menu: bool = False) -> None:
        self.cfg = load_config()
        now = time.time()
        ctrls = discover_controllers(self.cfg, session_starts=self._session_starts)

        # Keep existing controllers snapshot during the brief unbind/rebind gap
        if now < self._reordering_until and not ctrls and self.controllers:
            return

        self.controllers = ctrls
        self.idle_monitor.sync_controllers(ctrls, now=now)
        self._process_lifecycle_and_alerts(ctrls, now)
        self._check_idle_timeouts(ctrls, now)

        icon, title, status = self._pick_icon_title_status(ctrls)
        self.sni.update_state(icon, title, status)

        sig = (
            tuple(
                (
                    c.slot,
                    c.identifier,
                    c.name,
                    c.icon,
                    c.battery_percent,
                    c.battery_status,
                    c.connection,
                    c.session_seconds(now) // 60,  # Update menu once per minute for session duration
                )
                for c in ctrls
            ),
            self.cfg.idle_auto_off_enabled,
            self.cfg.idle_timeout_minutes,
        )
        if force_menu or sig != self._last_signature:
            self._last_signature = sig
            self.menu.notify_update()

    def periodic_check(self) -> bool:
        try:
            self.refresh_state()
        except Exception as exc:
            logger.warning("Periodic status refresh error: %s", exc)
        return True

    def _run_in_worker(self, fn: Callable[[], None], name: str) -> None:
        if not self._worker_lock.acquire(blocking=False):
            return

        def _wrapped():
            try:
                fn()
            except Exception as exc:
                logger.exception("Tray action '%s' failed", name)
                send_notification(self.cfg, "UziController Error", str(exc), urgency="critical")
            finally:
                self._worker_lock.release()
                GLib.idle_add(self.refresh_state, True)

        threading.Thread(target=_wrapped, name=f"UziController-{name}", daemon=True).start()

    def _do_disconnect(self, ctrl: ControllerInfo, reason: str) -> None:
        res = disconnect_bluetooth(ctrl.mac)
        if res.ok:
            if reason == "idle":
                pct = f"{ctrl.battery_percent}%" if ctrl.battery_percent is not None else "N/A"
                send_notification(
                    self.cfg,
                    f"😴 Auto-Off: {ctrl.name}",
                    f"Turned off after {self.cfg.idle_timeout_minutes} min with no input (Battery: {pct}).",
                )
            else:
                send_notification(
                    self.cfg,
                    f"⏻ Turned Off: {ctrl.name}",
                    f"Session lasted {format_duration(ctrl.session_seconds())}.",
                )
        else:
            self._disconnect_reasons.pop(ctrl.identifier, None)
            send_notification(self.cfg, f"Failed to Turn Off {ctrl.name}", res.message, urgency="critical")

    def turn_off_one_async(self, mac: str, name: str) -> None:
        target = next((c for c in self.controllers if c.mac.upper() == mac.upper()), None)
        if target is None:
            return
        self._disconnect_reasons[target.identifier] = "manual"
        self._run_in_worker(lambda: self._do_disconnect(target, reason="manual"), f"off-{mac}")

    def turn_off_all_async(self) -> None:
        targets = [c for c in self.controllers if c.is_bluetooth and c.mac]
        if not targets:
            return
        for c in targets:
            self._disconnect_reasons[c.identifier] = "manual"

        def _off_all():
            turned_off = []
            errors = []
            for ctrl in targets:
                res = disconnect_bluetooth(ctrl.mac)
                if res.ok:
                    turned_off.append(ctrl.name)
                else:
                    self._disconnect_reasons.pop(ctrl.identifier, None)
                    errors.append(f"{ctrl.name}: {res.message}")
            if turned_off:
                send_notification(
                    self.cfg,
                    "⏻ Turned Off All Controllers",
                    ", ".join(turned_off),
                )
            if errors:
                send_notification(
                    self.cfg,
                    "UziController Disconnect Error",
                    "\n".join(errors),
                    urgency="critical",
                )

        self._run_in_worker(_off_all, "off-all")

    def swap_slots_async(self) -> None:
        ctrls = list(self.controllers)
        if len(ctrls) < 2:
            return
        self._reordering_until = time.time() + 4.0

        def _swap():
            res = swap_p1_p2(self.cfg, ctrls)
            if res.ok:
                send_notification(self.cfg, "🔀 Swapped P1 ↔ P2", res.message)
            else:
                send_notification(self.cfg, "Reorder Failed", res.message, urgency="critical")

        self._run_in_worker(_swap, "swap-p1-p2")

    def make_p1_async(self, target_key: str) -> None:
        ctrls = list(self.controllers)
        target = next((c for c in ctrls if c.identifier == target_key), None)
        if target is None or len(ctrls) < 2:
            return
        self._reordering_until = time.time() + 4.0

        def _make_p1():
            res = make_player_one(self.cfg, ctrls, target)
            if res.ok:
                send_notification(self.cfg, f"⬆️ {target.name} is now P1", res.message)
            else:
                send_notification(self.cfg, "Reorder Failed", res.message, urgency="critical")

        self._run_in_worker(_make_p1, "make-p1")

    def toggle_idle_auto_off(self) -> None:
        self.cfg = load_config()
        self.cfg.idle_auto_off_enabled = not self.cfg.idle_auto_off_enabled
        save_config(self.cfg)
        if self.cfg.idle_auto_off_enabled:
            self.idle_monitor.reset_all()
        self.refresh_state(force_menu=True)

    def restart_service(self) -> None:
        subprocess.Popen(["systemctl", "--user", "restart", "uzicontroller.service"])

    def run(self) -> None:
        loop = GLib.MainLoop()
        try:
            loop.run()
        finally:
            self.idle_monitor.stop()


def open_terminal_logs() -> None:
    cmd = ["journalctl", "--user", "-u", "uzicontroller.service", "-f"]
    for term in ("ptyxis", "gnome-terminal", "xterm"):
        if shutil.which(term):
            if term in ("ptyxis", "gnome-terminal"):
                subprocess.Popen([term, "--", *cmd])
            else:
                subprocess.Popen([term, "-e", " ".join(cmd)])
            return
    subprocess.Popen(cmd)


def open_config_file() -> None:
    load_config()
    if CONFIG_PATH.exists():
        subprocess.Popen(["xdg-open", str(CONFIG_PATH)])


def run_tray() -> None:
    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
    )
    if not (Path(ICONS_DIR) / "uzicontroller-ok.png").exists():
        try:
            subprocess.run(["/usr/bin/python3", str(PROJECT_ROOT / "icons" / "generate_icons.py")], check=True)
        except Exception as exc:
            logger.warning("Could not auto-generate icons: %s", exc)

    app = UziControllerTrayApp()
    app.run()


if __name__ == "__main__":
    run_tray()
