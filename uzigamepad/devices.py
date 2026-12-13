"""Controller discovery, battery telemetry, Bluetooth power-off, and HID slot reordering."""

from __future__ import annotations

import logging
import os
import re
import struct
import subprocess
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Optional

from .config import AppConfig

logger = logging.getLogger("uzigamepad.devices")

PROC_INPUT_DEVICES = Path("/proc/bus/input/devices")
SYS_POWER_SUPPLY = Path("/sys/class/power_supply")
SYS_HID_DEVICES = Path("/sys/bus/hid/devices")

_EXCLUDED_NAME_TOKENS = (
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
)

_HID_ID_RE = re.compile(r"([0-9A-Fa-f]{4}:[0-9A-Fa-f]{4}:[0-9A-Fa-f]{4}\.[0-9A-Fa-f]{4})")
_JS_RE = re.compile(r"\bjs(\d+)\b")
_EVENT_RE = re.compile(r"\bevent(\d+)\b")


@dataclass
class ControllerInfo:
    """Live state of a connected gamepad."""

    slot: int  # 1-based player slot (P1, P2, ...)
    js_index: int
    js_dev: str
    event_dev: Optional[str]
    name: str
    raw_name: str
    icon: str
    mac: str  # Uppercase AA:BB:CC:DD:EE:FF or "" if unavailable
    connection: str  # "BT" or "USB"
    bus: str  # e.g. "0005" or "0003"
    vendor: str
    product: str
    hid_id: Optional[str]
    hid_driver: Optional[str]
    battery_percent: Optional[int]
    battery_status: str  # "Discharging", "Charging", "Full", "Not charging", "Unknown"
    connected_since: float  # Epoch timestamp (from sysfs mtime or tracker)

    @property
    def identifier(self) -> str:
        """Stable unique key across reorders/polls."""
        return self.mac or self.hid_id or self.js_dev

    @property
    def is_bluetooth(self) -> bool:
        return self.connection == "BT"

    @property
    def is_charging(self) -> bool:
        return self.battery_status.lower() == "charging"

    @property
    def is_full(self) -> bool:
        return self.battery_status.lower() == "full"

    def session_seconds(self, now: Optional[float] = None) -> int:
        ref = time.time() if now is None else now
        return max(0, int(ref - self.connected_since))

    def to_dict(self) -> dict:
        data = asdict(self)
        data["session_seconds"] = self.session_seconds()
        return data


@dataclass
class ActionResult:
    ok: bool
    message: str
    code: str = "ok"

    def to_dict(self) -> dict:
        return asdict(self)


def format_duration(seconds: int) -> str:
    """Format duration cleanly (e.g. '<1m', '14m', '1h 05m')."""
    if seconds < 60:
        return "<1m"
    minutes = seconds // 60
    if minutes < 60:
        return f"{minutes}m"
    hours, rem_min = divmod(minutes, 60)
    return f"{hours}h {rem_min:02d}m"


def _read_text(path: Path) -> Optional[str]:
    try:
        return path.read_text(encoding="utf-8").strip()
    except OSError:
        return None


def _parse_proc_input_blocks(text: str) -> list[dict[str, str]]:
    """Parse /proc/bus/input/devices into a list of key-value dicts."""
    blocks: list[dict[str, str]] = []
    current: dict[str, str] = {}
    for line in text.splitlines():
        if not line.strip():
            if current:
                blocks.append(current)
                current = {}
            continue
        if len(line) >= 3 and line[1] == ":":
            key = line[0]
            val = line[3:].strip()
            if key == "B" and "=" in val:
                subkey, subval = val.split("=", 1)
                current[f"B_{subkey.strip().upper()}"] = subval.strip()
            else:
                current[key] = val
    if current:
        blocks.append(current)
    return blocks


def _has_gamepad_key_bits(key_bitmap: str) -> bool:
    """Return True if a /proc/bus/input/devices KEY bitmap includes joystick/gamepad buttons."""
    bits_per_long = struct.calcsize("L") * 8
    mask = 0
    try:
        for word in key_bitmap.split():
            mask = (mask << bits_per_long) | int(word, 16)
    except ValueError:
        return False

    # BTN_JOYSTICK..BTN_THUMBR (0x120..0x13f), BTN_DPAD_* (0x220..0x223), BTN_TRIGGER_HAPPY* (0x2c0..0x2e7)
    if (mask >> 0x120) & 0xFFFFFFFF:
        return True
    if (mask >> 0x220) & 0xF:
        return True
    if (mask >> 0x2C0) & ((1 << 40) - 1):
        return True
    return False


def _is_primary_gamepad(block: dict[str, str]) -> bool:
    """Return True if a /proc/bus/input/devices block represents a primary gamepad."""
    handlers = block.get("H", "")
    if not _JS_RE.search(handlers):
        return False

    name_match = re.search(r'Name="([^"]*)"', block.get("N", ""))
    name_lower = (name_match.group(1) if name_match else "").lower()
    if any(token in name_lower for token in _EXCLUDED_NAME_TOKENS):
        return False

    # When capability bitmaps are present (all real /proc/bus/input/devices entries),
    # require genuine joystick/gamepad button capabilities so non-gamepad HID interfaces
    # (e.g. 2.4G keyboard dongles exposing "System Multi Axis" with only BTN_0) are ignored.
    if "B_KEY" in block or "B_EV" in block:
        key_bitmap = block.get("B_KEY", "")
        if not key_bitmap or not _has_gamepad_key_bits(key_bitmap):
            return False

    return True


def _extract_hid_info(sysfs_rel: str) -> tuple[Optional[str], Optional[str], Optional[Path]]:
    """Return (hid_id, hid_driver, hid_dir) for an input sysfs path."""
    m = _HID_ID_RE.search(sysfs_rel)
    if not m:
        return None, None, None
    hid_id = m.group(1)
    hid_link = SYS_HID_DEVICES / hid_id
    if not hid_link.exists():
        # Fallback: construct directly from sysfs path up to hid_id
        idx = sysfs_rel.find(hid_id)
        direct = Path("/sys") / sysfs_rel[: idx + len(hid_id)].lstrip("/")
        hid_dir = direct if direct.exists() else None
    else:
        hid_dir = hid_link.resolve()

    driver: Optional[str] = None
    if hid_dir is not None:
        driver_link = hid_dir / "driver"
        if driver_link.is_symlink():
            driver = driver_link.resolve().name
        else:
            uevent = _read_text(hid_dir / "uevent") or ""
            for uline in uevent.splitlines():
                if uline.startswith("DRIVER="):
                    driver = uline.split("=", 1)[1].strip()
                    break
    return hid_id, driver, hid_dir


def _read_battery_from_dir(ps_dir: Path) -> tuple[Optional[int], str]:
    cap_str = _read_text(ps_dir / "capacity")
    status = _read_text(ps_dir / "status") or "Unknown"
    capacity: Optional[int] = None
    if cap_str is not None:
        try:
            capacity = max(0, min(100, int(cap_str)))
        except ValueError:
            capacity = None
    return capacity, status


def _read_battery(hid_dir: Optional[Path], mac: str) -> tuple[Optional[int], str]:
    """Read battery percentage and charging status from sysfs (or BlueZ Battery1 fallback)."""
    # 1. Direct child power_supply inside the HID device sysfs directory
    if hid_dir is not None:
        ps_root = hid_dir / "power_supply"
        if ps_root.is_dir():
            for child in sorted(ps_root.iterdir()):
                cap, st = _read_battery_from_dir(child)
                if cap is not None or st != "Unknown":
                    return cap, st

    # 2. Match /sys/class/power_supply/* by MAC address
    if mac and SYS_POWER_SUPPLY.is_dir():
        mac_lower = mac.lower()
        for child in sorted(SYS_POWER_SUPPLY.iterdir()):
            if mac_lower in child.name.lower():
                cap, st = _read_battery_from_dir(child)
                if cap is not None or st != "Unknown":
                    return cap, st

    # 3. Optional BlueZ org.bluez.Battery1 fallback for generic BLE gamepads
    if mac:
        cap = _read_bluez_battery_percent(mac)
        if cap is not None:
            return cap, "Discharging"

    return None, "Unknown"


def _read_bluez_battery_percent(mac: str) -> Optional[int]:
    try:
        import dbus  # type: ignore

        bus = dbus.SystemBus()
        dev_path = f"/org/bluez/hci0/dev_{mac.upper().replace(':', '_')}"
        obj = bus.get_object("org.bluez", dev_path)
        props = dbus.Interface(obj, "org.freedesktop.DBus.Properties")
        val = props.Get("org.bluez.Battery1", "Percentage")
        return int(val)
    except Exception:
        return None


def _estimate_connected_since(hid_dir: Optional[Path], js_dev: str) -> float:
    """Estimate connection start time from sysfs/dev mtime."""
    candidates = []
    if hid_dir is not None:
        candidates.append(hid_dir)
    candidates.append(Path(js_dev))
    for path in candidates:
        try:
            return path.stat().st_mtime
        except OSError:
            continue
    return time.time()


def discover_controllers(
    cfg: AppConfig,
    proc_input_path: Path = PROC_INPUT_DEVICES,
    session_starts: Optional[dict[str, float]] = None,
) -> list[ControllerInfo]:
    """Discover all currently connected gamepads sorted by joystick slot (P1, P2, ...)."""
    raw_text = _read_text(proc_input_path)
    if not raw_text:
        return []

    found: list[ControllerInfo] = []
    for block in _parse_proc_input_blocks(raw_text):
        if not _is_primary_gamepad(block):
            continue

        handlers = block.get("H", "")
        js_m = _JS_RE.search(handlers)
        if not js_m:
            continue
        js_index = int(js_m.group(1))
        js_dev = f"/dev/input/js{js_index}"

        ev_m = _EVENT_RE.search(handlers)
        event_dev = f"/dev/input/event{ev_m.group(1)}" if ev_m else None

        ident = block.get("I", "")
        bus_m = re.search(r"Bus=([0-9A-Fa-f]+)", ident)
        ven_m = re.search(r"Vendor=([0-9A-Fa-f]+)", ident)
        prod_m = re.search(r"Product=([0-9A-Fa-f]+)", ident)
        bus = bus_m.group(1).lower() if bus_m else ""
        vendor = ven_m.group(1).lower() if ven_m else ""
        product = prod_m.group(1).lower() if prod_m else ""
        connection = "BT" if bus == "0005" else "USB"

        name_m = re.search(r'Name="([^"]*)"', block.get("N", ""))
        raw_name = name_m.group(1) if name_m else f"Controller {js_index}"

        uniq_m = re.search(r"Uniq=(.*)", block.get("U", ""))
        uniq_raw = uniq_m.group(1).strip() if uniq_m else ""
        mac = uniq_raw.upper() if re.fullmatch(r"([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}", uniq_raw) else ""

        sysfs_m = re.search(r"Sysfs=(.*)", block.get("S", ""))
        sysfs_rel = sysfs_m.group(1).strip() if sysfs_m else ""
        hid_id, hid_driver, hid_dir = _extract_hid_info(sysfs_rel)

        bat_pct, bat_status = _read_battery(hid_dir, mac)
        profile = cfg.get_profile(mac, raw_name)

        key = mac or hid_id or js_dev
        if session_starts is not None and key in session_starts:
            connected_since = session_starts[key]
        else:
            connected_since = _estimate_connected_since(hid_dir, js_dev)

        found.append(
            ControllerInfo(
                slot=0,  # Assigned after sorting
                js_index=js_index,
                js_dev=js_dev,
                event_dev=event_dev,
                name=profile.name,
                raw_name=raw_name,
                icon=profile.icon,
                mac=mac,
                connection=connection,
                bus=bus,
                vendor=vendor,
                product=product,
                hid_id=hid_id,
                hid_driver=hid_driver,
                battery_percent=bat_pct,
                battery_status=bat_status,
                connected_since=connected_since,
            )
        )

    found.sort(key=lambda c: c.js_index)
    for idx, ctrl in enumerate(found, start=1):
        ctrl.slot = idx
    return found


def find_controller(controllers: list[ControllerInfo], query: str) -> Optional[ControllerInfo]:
    """Match a controller by slot ('1', 'p1'), MAC, js device, or case-insensitive name substring."""
    q = query.strip().lower()
    if not q:
        return None

    # Exact slot match: "1" or "p1"
    slot_q = q[1:] if q.startswith("p") and q[1:].isdigit() else q
    if slot_q.isdigit():
        slot_num = int(slot_q)
        for c in controllers:
            if c.slot == slot_num:
                return c

    for c in controllers:
        if c.mac.lower() == q or c.js_dev.lower() == q or os.path.basename(c.js_dev).lower() == q:
            return c

    for c in controllers:
        if q in c.name.lower() or q in c.raw_name.lower():
            return c
    return None


def ensure_bluetooth_connectable(
    adapter_path: str = "/org/bluez/hci0",
    props_iface=None,
) -> bool:
    """Ensure BlueZ Adapter1.Connectable (Page Scan) is enabled while Powered is True.

    BlueZ 5.8x may start up or drop Connectable=false after discoverable timeouts,
    preventing paired PlayStation controllers from reconnecting via the PS button.
    Leaves Discoverable untouched and never powers on a turned-off adapter.
    Returns True if Connectable was flipped from False -> True.
    """
    try:
        import dbus  # type: ignore

        if props_iface is None:
            bus = dbus.SystemBus()
            obj = bus.get_object("org.bluez", adapter_path)
            props_iface = dbus.Interface(obj, "org.freedesktop.DBus.Properties")

        powered = bool(props_iface.Get("org.bluez.Adapter1", "Powered"))
        if not powered:
            return False

        connectable = bool(props_iface.Get("org.bluez.Adapter1", "Connectable"))
        if connectable:
            return False

        props_iface.Set("org.bluez.Adapter1", "Connectable", dbus.Boolean(True))
        logger.info("Re-enabled BlueZ Adapter1.Connectable (Page Scan) on %s", adapter_path)
        return True
    except Exception as exc:
        logger.debug("ensure_bluetooth_connectable skipped on %s: %s", adapter_path, exc)
        return False


def disconnect_bluetooth(mac: str) -> ActionResult:
    """Disconnect (and power off) a Bluetooth controller via BlueZ D-Bus, with bluetoothctl fallback."""
    if not mac:
        return ActionResult(False, "Controller has no Bluetooth MAC address.", code="no_mac")

    norm_mac = mac.upper()
    dev_path = f"/org/bluez/hci0/dev_{norm_mac.replace(':', '_')}"

    # 1. Preferred: direct BlueZ SystemBus D-Bus call (fast, no subprocess overhead)
    try:
        import dbus  # type: ignore

        bus = dbus.SystemBus()
        obj = bus.get_object("org.bluez", dev_path)
        iface = dbus.Interface(obj, "org.bluez.Device1")
        iface.Disconnect()
        return ActionResult(True, f"Disconnected {norm_mac}.")
    except Exception as dbus_exc:
        logger.debug("BlueZ D-Bus Disconnect failed for %s (%s); trying bluetoothctl", norm_mac, dbus_exc)

    # 2. Fallback: bluetoothctl
    try:
        proc = subprocess.run(
            ["bluetoothctl", "--timeout", "8", "disconnect", norm_mac],
            capture_output=True,
            text=True,
            timeout=12,
        )
        if proc.returncode == 0:
            return ActionResult(True, f"Disconnected {norm_mac}.")
        err = (proc.stderr or proc.stdout).strip() or f"exit code {proc.returncode}"
        return ActionResult(False, f"Failed to disconnect {norm_mac}: {err}", code="bt_error")
    except Exception as exc:
        return ActionResult(False, f"Failed to disconnect {norm_mac}: {exc}", code="bt_error")


def reorder_controllers(cfg: AppConfig, ordered: list[ControllerInfo]) -> ActionResult:
    """Rebind HID drivers in the requested P1, P2, ... order without disconnecting Bluetooth."""
    if len(ordered) < 2:
        return ActionResult(False, "At least two controllers are required to reorder.", code="too_few")

    helper = cfg.reorder_helper
    if not os.path.exists(helper):
        return ActionResult(
            False,
            f"Reorder helper not installed ({helper}). Run scripts/install.sh first.",
            code="missing_helper",
        )

    # Group pairs of driver:hid_id in exact desired order
    args: list[str] = []
    for ctrl in ordered:
        if not ctrl.hid_id or not ctrl.hid_driver:
            return ActionResult(
                False,
                f"Controller '{ctrl.name}' does not expose a rebindable HID driver.",
                code="unsupported_hid",
            )
        args.append(f"{ctrl.hid_driver}:{ctrl.hid_id}")

    try:
        proc = subprocess.run(
            ["sudo", "-n", helper, *args],
            capture_output=True,
            text=True,
            timeout=15,
        )
    except Exception as exc:
        return ActionResult(False, f"Failed to invoke reorder helper: {exc}", code="helper_error")

    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()
        if "password is required" in err.lower() or "a password is required" in err.lower():
            return ActionResult(
                False,
                "Passwordless sudo rule for uzigamepad-hid-reorder is not installed. Run scripts/install.sh.",
                code="sudo_required",
            )
        return ActionResult(False, f"Reorder failed: {err or proc.returncode}", code="helper_error")

    names = " → ".join(f"P{i} {c.name}" for i, c in enumerate(ordered, start=1))
    return ActionResult(True, f"Reordered controllers: {names}")


def swap_p1_p2(cfg: AppConfig, controllers: list[ControllerInfo]) -> ActionResult:
    """Swap Player 1 and Player 2 slots."""
    if len(controllers) < 2:
        return ActionResult(False, "Need at least 2 connected controllers to swap P1 and P2.", code="too_few")
    new_order = [controllers[1], controllers[0], *controllers[2:]]
    return reorder_controllers(cfg, new_order)


def make_player_one(cfg: AppConfig, controllers: list[ControllerInfo], target: ControllerInfo) -> ActionResult:
    """Move a specific controller to Player 1, preserving the relative order of others."""
    if len(controllers) < 2:
        return ActionResult(False, "Only one controller is connected.", code="too_few")
    if controllers[0].identifier == target.identifier:
        return ActionResult(True, f"{target.name} is already P1.")
    rest = [c for c in controllers if c.identifier != target.identifier]
    return reorder_controllers(cfg, [target, *rest])
