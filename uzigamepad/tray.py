#!/usr/bin/env python3
"""Native Linux system tray indicator (StatusNotifierItem + DBusMenu) for UziGamepad."""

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

# Allow running directly (`python3 uzigamepad/tray.py`) or as module (`python3 -m uzigamepad.tray`)
PROJECT_ROOT = Path(__file__).resolve().parent.parent
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

from uzigamepad.config import CONFIG_PATH, AppConfig, load_config, save_config
from uzigamepad.devices import (
    ControllerInfo,
    disconnect_bluetooth,
    discover_controllers,
    ensure_bluetooth_connectable,
    format_duration,
    make_player_one,
    swap_p1_p2,
)
from uzigamepad.idle import IdleMonitor
from uzigamepad.notifications import send_notification

logger = logging.getLogger("uzigamepad.tray")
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

    def __init__(self, bus: dbus.Bus, object_path: str, menu_path: str, app: "UziGamepadTrayApp"):
        super().__init__(bus, object_path)
        self.menu_path = menu_path
        self.app = app
        self.icon_name = "uzigamepad-ok"
        self.title = "UziGamepad"
        self.status = "Passive"  # Hidden until 1+ controllers connect

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface: str, prop: str):
        return self.GetAll(interface).get(prop, "")

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface: str):
        return {
            "Category": "Hardware",
            "Id": "uzigamepad",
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
    ID_EMPTY = 15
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

    def __init__(self, bus: dbus.Bus, object_path: str, app: "UziGamepadTrayApp"):
        super().__init__(bus, object_path)
        self.app = app
        self.revision = 1
        self._static_callbacks: dict[int, Callable[[], None]] = {
            self.ID_ACT_SWAP: self.app.swap_slots_async,
            self.ID_ACT_OFF_ALL: self.app.turn_off_all_async,
            self.ID_ACT_IDLE_TOGGLE: self.app.toggle_idle_auto_off,
            self.ID_UTIL_LOGS: open_terminal_logs,
            self.ID_UTIL_CFG: open_config_file,
            self.ID_UTIL_RESTART: self.app.restart_service,
        }
        self.callbacks: dict[int, Callable[[], None]] = dict(self._static_callbacks)

    def _make_item_props(self, label: str, enabled: bool = True) -> dbus.Dictionary:
        return dbus.Dictionary(
            {
                "type": dbus.String("standard", variant_level=1),
                "label": dbus.String(label, variant_level=1),
                "enabled": dbus.Boolean(enabled, variant_level=1),
                "visible": dbus.Boolean(True, variant_level=1),
            },
            signature="sv",
        )

    def _make_separator_props(self) -> dbus.Dictionary:
        return dbus.Dictionary(
            {
                "type": dbus.String("separator", variant_level=1),
                "label": dbus.String("", variant_level=1),
                "visible": dbus.Boolean(True, variant_level=1),
            },
            signature="sv",
        )

    def _build_menu_items(
        self,
    ) -> tuple[list[tuple[int, dbus.Dictionary]], dict[int, Callable[[], None]]]:
        items: list[tuple[int, dbus.Dictionary]] = []
        callbacks: dict[int, Callable[[], None]] = dict(self._static_callbacks)

        ctrls = self.app.controllers
        count = len(ctrls)
        now = time.time()

        # 1. Header
        items.append((self.ID_HEADER, self._make_item_props("🎮 UziGamepad - Gamepad Manager", enabled=False)))
        items.append((self.ID_SEP_TOP, self._make_separator_props()))

        # 2. Per-controller entries
        if count == 0:
            items.append((self.ID_EMPTY, self._make_item_props("    ⚪ No Controllers Connected", enabled=False)))
        for idx, ctrl in enumerate(ctrls[:8]):
            base = self.ID_CTRL_BASE + idx * 10
            bat = _battery_badge(ctrl)
            title_line = f"{ctrl.icon} P{ctrl.slot} · {ctrl.name} — {bat}"
            items.append((base, self._make_item_props(title_line, enabled=False)))

            dur = format_duration(ctrl.session_seconds(now))
            sub_line = f"    {_connection_and_charge_text(ctrl)} · Connected {dur}"
            items.append((base + 1, self._make_item_props(sub_line, enabled=False)))

            if ctrl.is_bluetooth and ctrl.mac:
                mac = ctrl.mac
                name = ctrl.name
                callbacks[base + 2] = lambda m=mac, n=name: self.app.turn_off_one_async(m, n)
                items.append((base + 2, self._make_item_props(f"    ⏻ Turn Off {name}", enabled=True)))

            if count >= 3 and ctrl.slot > 1:
                ident = ctrl.identifier
                callbacks[base + 3] = lambda key=ident: self.app.make_p1_async(key)
                items.append((base + 3, self._make_item_props(f"    ⬆️ Move {ctrl.name} to P1", enabled=True)))

        if count > 0:
            items.append((self.ID_SEP_ACTIONS, self._make_separator_props()))

        # 3. Group / global controller actions
        if count == 2:
            items.append((self.ID_ACT_SWAP, self._make_item_props("🔀 Swap P1 ↔ P2", enabled=True)))

        bt_count = sum(1 for c in ctrls if c.is_bluetooth and c.mac)
        if bt_count >= 2:
            items.append((self.ID_ACT_OFF_ALL, self._make_item_props("⏻ Turn Off All Controllers", enabled=True)))

        idle_mark = "☑" if self.app.cfg.idle_auto_off_enabled else "☐"
        items.append((
            self.ID_ACT_IDLE_TOGGLE,
            self._make_item_props(f"{idle_mark} Auto-Off Idle ({self.app.cfg.idle_timeout_minutes} min)", enabled=True),
        ))

        items.append((self.ID_SEP_UTIL, self._make_separator_props()))

        # 4. Utility actions
        items.append((self.ID_UTIL_LOGS, self._make_item_props("📋 View Live Logs (Terminal)", enabled=True)))
        items.append((self.ID_UTIL_CFG, self._make_item_props("⚙️ Edit Configuration", enabled=True)))
        items.append((self.ID_UTIL_RESTART, self._make_item_props("🔄 Restart Service", enabled=True)))

        return items, callbacks

    @dbus.service.method("com.canonical.dbusmenu", in_signature="iias", out_signature="u(ia{sv}av)")
    def GetLayout(self, parent_id: int, recursion_depth: int, property_names: list):
        empty_children = dbus.Array([], signature="v")
        menu_items, new_callbacks = self._build_menu_items()
        self.callbacks = new_callbacks

        if int(parent_id) != 0:
            items_by_id = dict(menu_items)
            props = items_by_id.get(int(parent_id), dbus.Dictionary({}, signature="sv"))
            return (dbus.UInt32(self.revision), (dbus.Int32(parent_id), props, empty_children))

        children = [
            (dbus.Int32(item_id), props, empty_children)
            for item_id, props in menu_items
        ]
        root_props = dbus.Dictionary(
            {"children-display": dbus.String("submenu", variant_level=1)},
            signature="sv",
        )
        root = (dbus.Int32(0), root_props, dbus.Array(children, signature="(ia{sv}av)"))
        return (dbus.UInt32(self.revision), root)

    @dbus.service.method("com.canonical.dbusmenu", in_signature="aias", out_signature="a(ia{sv})")
    def GetGroupProperties(self, ids: list, property_names: list):
        menu_items, _ = self._build_menu_items()
        items_by_id = dict(menu_items)
        wanted_props = set(str(p) for p in property_names) if property_names else None
        result = []
        for raw_id in ids:
            item_id = int(raw_id)
            props = items_by_id.get(item_id)
            if props is None:
                continue
            if wanted_props is not None:
                filtered = dbus.Dictionary(
                    {k: v for k, v in props.items() if str(k) in wanted_props},
                    signature="sv",
                )
            else:
                filtered = props
            result.append((dbus.Int32(item_id), filtered))
        return dbus.Array(result, signature="(ia{sv})")

    @dbus.service.method("com.canonical.dbusmenu", in_signature="is", out_signature="v")
    def GetProperty(self, id: int, name: str):
        menu_items, _ = self._build_menu_items()
        items_by_id = dict(menu_items)
        props = items_by_id.get(int(id))
        if props and str(name) in props:
            return props[str(name)]
        return dbus.String("")

    @dbus.service.method("com.canonical.dbusmenu", in_signature="i", out_signature="b")
    def AboutToShow(self, id: int):
        return dbus.Boolean(False)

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


class UziGamepadTrayApp:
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
        self._last_bt_check: float = 0.0
        self._cfg_mtime: Optional[float] = self._read_cfg_mtime()
        self._poll_source_id: Optional[int] = None
        self._current_poll_interval: int = 0
        self._bt_wake_pending: bool = False

        self.idle_monitor = IdleMonitor()
        self.idle_monitor.start()

        dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
        self.bus = dbus.SessionBus()
        self._setup_bluez_watchers()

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
        self._update_poll_schedule()

    def _read_cfg_mtime(self) -> Optional[float]:
        try:
            return CONFIG_PATH.stat().st_mtime
        except OSError:
            return None

    def _reload_config_if_changed(self) -> None:
        mtime = self._read_cfg_mtime()
        if mtime != self._cfg_mtime:
            self._cfg_mtime = mtime
            self.cfg = load_config()

    def _desired_poll_interval(self) -> int:
        active_sec = max(1, int(self.cfg.poll_interval_sec))
        idle_sec = max(active_sec, int(self.cfg.idle_poll_interval_sec))
        if self.controllers or time.time() < self._reordering_until:
            return active_sec
        return idle_sec

    def _update_poll_schedule(self) -> None:
        desired = self._desired_poll_interval()
        if desired == self._current_poll_interval and self._poll_source_id is not None:
            return
        if self._poll_source_id is not None:
            GLib.source_remove(self._poll_source_id)
        self._current_poll_interval = desired
        self._poll_source_id = GLib.timeout_add_seconds(desired, self.periodic_check)
        logger.debug("UziGamepad poll interval set to %ds", desired)

    def _setup_bluez_watchers(self) -> None:
        """Watch BlueZ Adapter1.Connectable drops and Device1.Connected transitions."""
        try:
            sys_bus = dbus.SystemBus()
            sys_bus.add_signal_receiver(
                self._on_bluez_adapter_changed,
                signal_name="PropertiesChanged",
                dbus_interface="org.freedesktop.DBus.Properties",
                bus_name="org.bluez",
                path="/org/bluez/hci0",
            )
            sys_bus.add_signal_receiver(
                self._on_bluez_device_changed,
                signal_name="PropertiesChanged",
                dbus_interface="org.freedesktop.DBus.Properties",
                bus_name="org.bluez",
            )
        except Exception as exc:
            logger.debug("Could not attach BlueZ signal watchers: %s", exc)

    def _on_bluez_device_changed(self, interface: str, changed: dict, invalidated: list) -> None:
        if interface != "org.bluez.Device1" or "Connected" not in changed:
            return
        if not self._bt_wake_pending:
            self._bt_wake_pending = True
            # Brief delay so kernel hid-playstation creates /dev/input/js* before discovery
            GLib.timeout_add(600, self._handle_bt_wake)

    def _handle_bt_wake(self) -> bool:
        self._bt_wake_pending = False
        try:
            self.refresh_state()
        except Exception as exc:
            logger.warning("BlueZ wake refresh error: %s", exc)
        return False

    def _on_bluez_adapter_changed(self, interface: str, changed: dict, invalidated: list) -> None:
        if interface != "org.bluez.Adapter1" or not self.cfg.ensure_bt_connectable:
            return
        if "Connectable" in changed or "Powered" in changed:
            # Delay briefly so BlueZ finishes any discoverable-off transition before re-enabling
            GLib.timeout_add(300, self._ensure_bt_connectable_once)

    def _ensure_bt_connectable_once(self) -> bool:
        if self.cfg.ensure_bt_connectable:
            ensure_bluetooth_connectable()
        return False

    def register_tray(self) -> None:
        for watcher_name in ("org.kde.StatusNotifierWatcher", "org.ayatana.StatusNotifierWatcher"):
            try:
                watcher = self.bus.get_object(watcher_name, "/StatusNotifierWatcher")
                watcher.RegisterStatusNotifierItem("/StatusNotifierItem", dbus_interface=watcher_name)
                logger.info("Registered UziGamepad tray with %s", watcher_name)
                return
            except Exception:
                pass
        logger.debug("StatusNotifierWatcher not found; relying on AppIndicator bus discovery.")

    def _pick_icon_title_status(self, ctrls: list[ControllerInfo]) -> tuple[str, str, str]:
        if not ctrls:
            return "uzigamepad-ok", "UziGamepad", "Passive"

        # Highest priority visual: critical battery -> low battery -> charging -> ok
        non_charging_pcts = [
            c.battery_percent
            for c in ctrls
            if c.battery_percent is not None and not c.is_charging
        ]
        lowest = min(non_charging_pcts) if non_charging_pcts else None

        if lowest is not None and lowest <= self.cfg.critical_battery_warning:
            icon = "uzigamepad-critical"
        elif lowest is not None and lowest <= self.cfg.low_battery_warning:
            icon = "uzigamepad-low"
        elif any(c.is_charging for c in ctrls):
            icon = "uzigamepad-charging"
        else:
            icon = "uzigamepad-ok"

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
        self._reload_config_if_changed()
        now = time.time()
        if self.cfg.ensure_bt_connectable and (now - self._last_bt_check >= 120.0):
            self._last_bt_check = now
            ensure_bluetooth_connectable()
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

        if self._initialized:
            self._update_poll_schedule()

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
                send_notification(self.cfg, "UziGamepad Error", str(exc), urgency="critical")
            finally:
                self._worker_lock.release()
                GLib.idle_add(self.refresh_state, True)

        threading.Thread(target=_wrapped, name=f"UziGamepad-{name}", daemon=True).start()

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
                    "UziGamepad Disconnect Error",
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
        subprocess.Popen(["systemctl", "--user", "restart", "uzigamepad.service"])

    def run(self) -> None:
        loop = GLib.MainLoop()
        try:
            loop.run()
        finally:
            self.idle_monitor.stop()


def open_terminal_logs() -> None:
    cmd = ["journalctl", "--user", "-u", "uzigamepad.service", "-f"]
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
    if not (Path(ICONS_DIR) / "uzigamepad-ok.png").exists():
        try:
            subprocess.run(["/usr/bin/python3", str(PROJECT_ROOT / "icons" / "generate_icons.py")], check=True)
        except Exception as exc:
            logger.warning("Could not auto-generate icons: %s", exc)

    app = UziGamepadTrayApp()
    app.run()


if __name__ == "__main__":
    run_tray()
