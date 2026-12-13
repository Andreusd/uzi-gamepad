"""Unit tests for UziGamepad discovery, idle deadzone filtering, config, and helpers."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from uzigamepad.config import AppConfig, load_config, save_config
from uzigamepad.devices import (
    ControllerInfo,
    discover_controllers,
    ensure_bluetooth_connectable,
    find_controller,
    format_duration,
)
from uzigamepad.idle import EV_ABS, EV_KEY, AxisCalibration, is_meaningful_input

SAMPLE_PROC_INPUT = """\
I: Bus=0005 Vendor=054c Product=09cc Version=8100
N: Name="Wireless Controller"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:09CC.0012/input/input65
U: Uniq=aa:bb:cc:dd:ee:02
H: Handlers=event17 js0 

I: Bus=0005 Vendor=054c Product=09cc Version=8100
N: Name="Wireless Controller Motion Sensors"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:09CC.0012/input/input66
U: Uniq=aa:bb:cc:dd:ee:02
H: Handlers=event18 

I: Bus=0005 Vendor=054c Product=09cc Version=8100
N: Name="Wireless Controller Touchpad"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:09CC.0012/input/input67
U: Uniq=aa:bb:cc:dd:ee:02
H: Handlers=mouse5 event19 

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name="DualSense Wireless Controller"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:0CE6.0013/input/input68
U: Uniq=aa:bb:cc:dd:ee:01
H: Handlers=event20 js1 

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name="DualSense Wireless Controller Motion Sensors"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:0CE6.0013/input/input69
U: Uniq=aa:bb:cc:dd:ee:01
H: Handlers=event21 js2 

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name="DualSense Wireless Controller"
P: Phys=usb-0000:00:14.0-1/input3
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-1/0003:054C:0CE6.0014/input/input72
U: Uniq=11:22:33:44:55:66
H: Handlers=event25 js3 
"""

TEST_PROFILES = {
    "AA:BB:CC:DD:EE:01": {"name": "DualSense (Black)", "icon": "⚫"},
    "AA:BB:CC:DD:EE:02": {"name": "DualShock 4 (Green Camo)", "icon": "🟢"},
}


class TestUziGamepad(unittest.TestCase):
    def test_config_roundtrip_and_profiles(self):
        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "config.json"
            cfg = load_config(cfg_path)
            self.assertTrue(cfg_path.exists())
            self.assertEqual(cfg.idle_timeout_minutes, 15)
            self.assertTrue(cfg.idle_auto_off_enabled)
            self.assertEqual(cfg.controllers, {})

            cfg.controllers = dict(TEST_PROFILES)
            p_ds = cfg.get_profile("aa:bb:cc:dd:ee:01", "Fallback")
            self.assertEqual(p_ds.name, "DualSense (Black)")
            self.assertEqual(p_ds.icon, "⚫")

            p_ds4 = cfg.get_profile("AA:BB:CC:DD:EE:02", "Fallback")
            self.assertEqual(p_ds4.name, "DualShock 4 (Green Camo)")
            self.assertEqual(p_ds4.icon, "🟢")

            p_unknown = cfg.get_profile("11:22:33:44:55:66", "Xbox Controller")
            self.assertEqual(p_unknown.name, "Xbox Controller")
            self.assertEqual(p_unknown.icon, "🎮")

            cfg.idle_timeout_minutes = 20
            save_config(cfg, cfg_path)
            reloaded = load_config(cfg_path)
            self.assertEqual(reloaded.idle_timeout_minutes, 20)
            raw = json.loads(cfg_path.read_text(encoding="utf-8"))
            self.assertEqual(raw["idle_timeout_minutes"], 20)

    def test_discover_filters_motion_and_touchpad_and_assigns_slots(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc_file = Path(tmp) / "devices"
            proc_file.write_text(SAMPLE_PROC_INPUT, encoding="utf-8")

            cfg = AppConfig(controllers=dict(TEST_PROFILES))
            ctrls = discover_controllers(cfg, proc_input_path=proc_file)

            # Should find 3 primary gamepads (DS4 BT js0, DualSense BT js1, DualSense USB js3)
            # and exclude Motion Sensors (even though DualSense Motion Sensors has js2) and Touchpad
            self.assertEqual(len(ctrls), 3)
            self.assertEqual([c.slot for c in ctrls], [1, 2, 3])
            self.assertEqual([c.js_index for c in ctrls], [0, 1, 3])

            self.assertEqual(ctrls[0].name, "DualShock 4 (Green Camo)")
            self.assertEqual(ctrls[0].connection, "BT")
            self.assertEqual(ctrls[0].event_dev, "/dev/input/event17")

            self.assertEqual(ctrls[1].name, "DualSense (Black)")
            self.assertEqual(ctrls[1].connection, "BT")
            self.assertEqual(ctrls[1].event_dev, "/dev/input/event20")

            self.assertEqual(ctrls[2].connection, "USB")
            self.assertEqual(ctrls[2].mac, "11:22:33:44:55:66")

    def test_find_controller_matching(self):
        ctrls = [
            ControllerInfo(
                slot=1, js_index=0, js_dev="/dev/input/js0", event_dev="/dev/input/event17",
                name="DualShock 4 (Green Camo)", raw_name="Wireless Controller", icon="🟢",
                mac="AA:BB:CC:DD:EE:02", connection="BT", bus="0005", vendor="054c", product="09cc",
                hid_id="0005:054C:09CC.0012", hid_driver="playstation", battery_percent=75,
                battery_status="Discharging", connected_since=1000.0,
            ),
            ControllerInfo(
                slot=2, js_index=1, js_dev="/dev/input/js1", event_dev="/dev/input/event20",
                name="DualSense (Black)", raw_name="DualSense Wireless Controller", icon="⚫",
                mac="AA:BB:CC:DD:EE:01", connection="BT", bus="0005", vendor="054c", product="0ce6",
                hid_id="0005:054C:0CE6.0013", hid_driver="playstation", battery_percent=25,
                battery_status="Discharging", connected_since=1000.0,
            ),
        ]
        self.assertEqual(find_controller(ctrls, "1").mac, "AA:BB:CC:DD:EE:02")
        self.assertEqual(find_controller(ctrls, "p2").mac, "AA:BB:CC:DD:EE:01")
        self.assertEqual(find_controller(ctrls, "dualsense").slot, 2)
        self.assertEqual(find_controller(ctrls, "green camo").slot, 1)
        self.assertEqual(find_controller(ctrls, "aa:bb:cc:dd:ee:01").slot, 2)
        self.assertIsNone(find_controller(ctrls, "nonexistent"))

    def test_idle_deadzone_filtering(self):
        cal = {
            0: AxisCalibration(minimum=0, maximum=255, center=127.5, deadzone=55.0),
            2: AxisCalibration(minimum=0, maximum=255, center=127.5, deadzone=55.0),
        }
        # Button press -> active
        self.assertTrue(is_meaningful_input(EV_KEY, 304, 1, cal))
        # Stick drift near center -> ignored
        self.assertFalse(is_meaningful_input(EV_ABS, 0, 128, cal))
        self.assertFalse(is_meaningful_input(EV_ABS, 0, 150, cal))
        # Deliberate stick push -> active
        self.assertTrue(is_meaningful_input(EV_ABS, 0, 230, cal))
        self.assertTrue(is_meaningful_input(EV_ABS, 0, 10, cal))
        # Trigger noise vs deliberate pull
        self.assertFalse(is_meaningful_input(EV_ABS, 2, 10, cal))
        self.assertTrue(is_meaningful_input(EV_ABS, 2, 120, cal))
        # D-pad hat
        self.assertFalse(is_meaningful_input(EV_ABS, 16, 0, cal))
        self.assertTrue(is_meaningful_input(EV_ABS, 16, -1, cal))

    def test_format_duration(self):
        self.assertEqual(format_duration(0), "<1m")
        self.assertEqual(format_duration(45), "<1m")
        self.assertEqual(format_duration(60), "1m")
        self.assertEqual(format_duration(840), "14m")
        self.assertEqual(format_duration(3900), "1h 05m")

    def test_discover_ignores_24g_keyboard_dongle_and_non_gamepad_js_devices(self):
        proc_sample = """\
I: Bus=0003 Vendor=0c45 Product=fdfd Version=0100
N: Name="2.4G Dongle System Multi Axis"
P: Phys=usb-0000:00:14.0-2.2/input2
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2.2/1-2.2:1.2/0003:0C45:FDFD.004C/input/input184
U: Uniq=
H: Handlers=event22 js0 
B: PROP=0
B: EV=1f
B: KEY=1 0 0 0 0
B: REL=80
B: ABS=3
B: MSC=10

I: Bus=0003 Vendor=1234 Product=5678 Version=0100
N: Name="Generic Wireless Dial"
P: Phys=usb-0000:00:14.0-2.1/input0
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2.1/0003:1234:5678.0001/input/input185
U: Uniq=
H: Handlers=event23 js1 
B: PROP=0
B: EV=1f
B: KEY=1 0 0 0 0
B: ABS=3

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name="DualSense Wireless Controller"
P: Phys=00:11:22:33:44:55
S: Sysfs=/devices/virtual/misc/uhid/0005:054C:0CE6.0013/input/input186
U: Uniq=aa:bb:cc:dd:ee:01
H: Handlers=event24 js2 
B: PROP=0
B: EV=20000b
B: KEY=7fdb000000000000 0 0 0 0
B: ABS=3003f
"""
        with tempfile.TemporaryDirectory() as tmp:
            proc_file = Path(tmp) / "devices"
            proc_file.write_text(proc_sample, encoding="utf-8")

            cfg = AppConfig(controllers=dict(TEST_PROFILES))
            ctrls = discover_controllers(cfg, proc_input_path=proc_file)

            self.assertEqual(len(ctrls), 1)
            self.assertEqual(ctrls[0].slot, 1)
            self.assertEqual(ctrls[0].js_index, 2)
            self.assertEqual(ctrls[0].name, "DualSense (Black)")

    def test_ensure_bluetooth_connectable(self):
        class FakeProps:
            def __init__(self, powered: bool, connectable: bool):
                self.state = {"Powered": powered, "Connectable": connectable}
                self.set_calls = []

            def Get(self, iface, prop):
                return self.state[prop]

            def Set(self, iface, prop, val):
                self.set_calls.append((iface, prop, bool(val)))
                self.state[prop] = bool(val)

        # Powered=True, Connectable=False -> flips to True
        p1 = FakeProps(powered=True, connectable=False)
        self.assertTrue(ensure_bluetooth_connectable(props_iface=p1))
        self.assertTrue(p1.state["Connectable"])
        self.assertEqual(len(p1.set_calls), 1)

        # Powered=True, Connectable=True -> no-op
        p2 = FakeProps(powered=True, connectable=True)
        self.assertFalse(ensure_bluetooth_connectable(props_iface=p2))
        self.assertEqual(len(p2.set_calls), 0)

        # Powered=False, Connectable=False -> does NOT modify off adapter
        p3 = FakeProps(powered=False, connectable=False)
        self.assertFalse(ensure_bluetooth_connectable(props_iface=p3))
        self.assertFalse(p3.state["Connectable"])
        self.assertEqual(len(p3.set_calls), 0)


if __name__ == "__main__":
    unittest.main()
