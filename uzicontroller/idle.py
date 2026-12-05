"""Non-blocking Linux evdev activity watcher for idle auto-off (with stick deadzone filtering)."""

from __future__ import annotations

import array
import fcntl
import logging
import os
import select
import struct
import threading
import time
from dataclasses import dataclass
from typing import Callable, Optional

from .devices import ControllerInfo

logger = logging.getLogger("uzicontroller.idle")

# Linux input_event on 64-bit: timeval (ll) + type (H) + code (H) + value (i) = 24 bytes
_EVENT_STRUCT = struct.Struct("llHHi")
_EVENT_SIZE = _EVENT_STRUCT.size

EV_KEY = 0x01
EV_ABS = 0x03

# Standard gamepad analog stick & trigger codes
_STICK_AXES = {0, 1, 3, 4}  # ABS_X, ABS_Y, ABS_RX, ABS_RY
_TRIGGER_AXES = {2, 5}  # ABS_Z, ABS_RZ
_HAT_AXES = {16, 17}  # ABS_HAT0X, ABS_HAT0Y

# ioctl EVIOCGABS(axis): _IOR('E', 0x40 + axis, struct input_absinfo[6 ints = 24 bytes])
_EVIOCGABS_BASE = 0x80184540


@dataclass
class AxisCalibration:
    minimum: int
    maximum: int
    center: float
    deadzone: float


def _read_axis_calibration(fd: int, code: int) -> AxisCalibration:
    """Read Linux input_absinfo for an axis; fallback to DualShock/DualSense 0..255 defaults."""
    buf = array.array("i", [0] * 6)
    try:
        fcntl.ioctl(fd, _EVIOCGABS_BASE + code, buf, True)
        minimum, maximum = int(buf[1]), int(buf[2])
        if maximum > minimum:
            center = (minimum + maximum) / 2.0
            span = maximum - minimum
            return AxisCalibration(
                minimum=minimum,
                maximum=maximum,
                center=center,
                deadzone=span * 0.22,
            )
    except OSError:
        pass
    # PlayStation default (0..255)
    return AxisCalibration(minimum=0, maximum=255, center=127.5, deadzone=55.0)


def is_meaningful_input(
    ev_type: int,
    ev_code: int,
    ev_value: int,
    axis_cal: Optional[dict[int, AxisCalibration]] = None,
) -> bool:
    """Return True if an evdev event represents intentional user input (ignoring drift/noise)."""
    if ev_type == EV_KEY:
        return True

    if ev_type == EV_ABS:
        if ev_code in _HAT_AXES:
            return ev_value != 0

        cal = (axis_cal or {}).get(ev_code)
        if ev_code in _TRIGGER_AXES:
            if cal is not None:
                threshold = cal.minimum + (cal.maximum - cal.minimum) * 0.15
                return ev_value > threshold
            return ev_value > 30

        if ev_code in _STICK_AXES:
            if cal is not None:
                return abs(ev_value - cal.center) > cal.deadzone
            return abs(ev_value - 127.5) > 55.0

    return False


class _WatchedDevice:
    def __init__(self, key: str, event_path: str, fd: int):
        self.key = key
        self.event_path = event_path
        self.fd = fd
        self.axis_cal: dict[int, AxisCalibration] = {
            code: _read_axis_calibration(fd, code)
            for code in (*_STICK_AXES, *_TRIGGER_AXES)
        }


class IdleMonitor:
    """Watches connected Bluetooth controllers' evdev nodes and tracks last meaningful input time."""

    def __init__(self, on_activity: Optional[Callable[[str, float], None]] = None):
        self._lock = threading.Lock()
        self._stop_event = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self._watched: dict[str, _WatchedDevice] = {}  # key -> _WatchedDevice
        self._last_activity: dict[str, float] = {}  # key -> epoch timestamp
        self._on_activity = on_activity

    def start(self) -> None:
        if self._thread and self._thread.is_alive():
            return
        self._stop_event.clear()
        self._thread = threading.Thread(target=self._run, name="UziController-Idle", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop_event.set()
        if self._thread:
            self._thread.join(timeout=2.0)
        with self._lock:
            for dev in self._watched.values():
                self._safe_close(dev.fd)
            self._watched.clear()

    @staticmethod
    def _safe_close(fd: int) -> None:
        try:
            os.close(fd)
        except OSError:
            pass

    def sync_controllers(self, controllers: list[ControllerInfo], now: Optional[float] = None) -> None:
        """Open newly connected BT controller event nodes and close disconnected ones."""
        ts = time.time() if now is None else now
        desired: dict[str, str] = {}
        for ctrl in controllers:
            if ctrl.is_bluetooth and ctrl.event_dev:
                desired[ctrl.identifier] = ctrl.event_dev

        with self._lock:
            # Remove disconnected or changed event paths
            for key in list(self._watched.keys()):
                if key not in desired or self._watched[key].event_path != desired[key]:
                    self._safe_close(self._watched[key].fd)
                    del self._watched[key]

            # Remove stale activity timestamps for disconnected controllers
            active_keys = {c.identifier for c in controllers}
            for key in list(self._last_activity.keys()):
                if key not in active_keys:
                    del self._last_activity[key]

            # Open new event devices
            for key, ev_path in desired.items():
                if key not in self._last_activity:
                    self._last_activity[key] = ts
                if key in self._watched:
                    continue
                try:
                    fd = os.open(ev_path, os.O_RDONLY | os.O_NONBLOCK)
                    self._watched[key] = _WatchedDevice(key=key, event_path=ev_path, fd=fd)
                    logger.debug("Watching %s for idle activity (%s)", ev_path, key)
                except OSError as exc:
                    logger.warning("Cannot open %s for idle monitoring: %s", ev_path, exc)

    def reset_all(self, now: Optional[float] = None) -> None:
        """Reset all idle timers to now (e.g. when toggling idle auto-off ON)."""
        ts = time.time() if now is None else now
        with self._lock:
            for key in list(self._last_activity.keys()):
                self._last_activity[key] = ts

    def idle_seconds(self, key: str, now: Optional[float] = None) -> float:
        ts = time.time() if now is None else now
        with self._lock:
            last = self._last_activity.get(key)
        if last is None:
            return 0.0
        return max(0.0, ts - last)

    def _run(self) -> None:
        while not self._stop_event.is_set():
            with self._lock:
                fd_map = {dev.fd: dev for dev in self._watched.values()}

            if not fd_map:
                self._stop_event.wait(0.5)
                continue

            try:
                readable, _, _ = select.select(list(fd_map.keys()), [], [], 0.5)
            except (OSError, ValueError):
                time.sleep(0.2)
                continue

            now = time.time()
            for fd in readable:
                dev = fd_map.get(fd)
                if dev is None:
                    continue
                try:
                    data = os.read(fd, _EVENT_SIZE * 32)
                except BlockingIOError:
                    continue
                except OSError:
                    # Device disappeared (disconnected or rebinding)
                    with self._lock:
                        if self._watched.get(dev.key) is dev:
                            self._safe_close(dev.fd)
                            del self._watched[dev.key]
                    continue

                if not data:
                    continue

                active = False
                for offset in range(0, len(data) - (len(data) % _EVENT_SIZE), _EVENT_SIZE):
                    _, _, ev_type, ev_code, ev_value = _EVENT_STRUCT.unpack_from(data, offset)
                    if is_meaningful_input(ev_type, ev_code, ev_value, dev.axis_cal):
                        active = True

                if active:
                    with self._lock:
                        self._last_activity[dev.key] = now
                    if self._on_activity:
                        try:
                            self._on_activity(dev.key, now)
                        except Exception:
                            pass
