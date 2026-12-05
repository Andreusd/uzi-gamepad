#!/usr/bin/env python3
"""Command-line interface for UziController."""

from __future__ import annotations

import argparse
import json
import sys

from .config import CONFIG_PATH, load_config
from .devices import (
    ActionResult,
    ControllerInfo,
    disconnect_bluetooth,
    discover_controllers,
    find_controller,
    format_duration,
    make_player_one,
    swap_p1_p2,
)


def _format_battery(ctrl: ControllerInfo) -> str:
    pct = f"{ctrl.battery_percent}%" if ctrl.battery_percent is not None else "N/A"
    if ctrl.is_charging:
        return f"⚡ {pct} (Charging)"
    if ctrl.is_full:
        return f"🔋 {pct} (Full)"
    if ctrl.battery_percent is not None and ctrl.battery_percent <= 25:
        return f"🪫 {pct} ({ctrl.battery_status})"
    return f"🔋 {pct} ({ctrl.battery_status})"


def _print_status_human(controllers: list[ControllerInfo]) -> None:
    if not controllers:
        print("No controllers connected.")
        return

    print(f"Connected controllers ({len(controllers)}):")
    for ctrl in controllers:
        dur = format_duration(ctrl.session_seconds())
        print(f"  {ctrl.icon} P{ctrl.slot} · {ctrl.name}")
        print(f"      Battery:    {_format_battery(ctrl)}")
        print(f"      Connection: {ctrl.connection} ({ctrl.js_dev}, {ctrl.event_dev or 'no event'})")
        if ctrl.mac:
            print(f"      MAC:        {ctrl.mac}")
        print(f"      Session:    Connected {dur}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="uzicontroller",
        description="UziController — Battery monitoring, power-off, idle sleep, and P1/P2 reordering for Linux controllers.",
    )
    parser.add_argument("--json", action="store_true", help="Output structured JSON")
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("status", help="Show connected controllers, slots, battery, and session info")

    p_off = sub.add_parser("off", help="Disconnect / turn off a Bluetooth controller (or 'all')")
    p_off.add_argument("target", help="Controller slot (1/p1), name substring, MAC address, or 'all'")

    sub.add_parser("swap", help="Swap Player 1 and Player 2 joystick slots without disconnecting Bluetooth")

    p_p1 = sub.add_parser("set-p1", help="Move a controller to Player 1 slot without disconnecting Bluetooth")
    p_p1.add_argument("target", help="Controller slot (2/p2), name substring, or MAC address")

    sub.add_parser("config-path", help="Print path to config.json")
    sub.add_parser("tray", help="Launch the system tray indicator in foreground")

    args = parser.parse_args(argv)
    cfg = load_config()

    if args.command == "config-path":
        print(CONFIG_PATH)
        return 0

    if args.command == "tray":
        from .tray import run_tray

        run_tray()
        return 0

    controllers = discover_controllers(cfg)

    if args.command == "status":
        if args.json:
            print(json.dumps({"controllers": [c.to_dict() for c in controllers]}, indent=2))
        else:
            _print_status_human(controllers)
        return 0

    if args.command == "off":
        if args.target.strip().lower() == "all":
            bt_ctrls = [c for c in controllers if c.is_bluetooth and c.mac]
            if not bt_ctrls:
                res = ActionResult(False, "No Bluetooth controllers connected.", code="none")
                print(json.dumps(res.to_dict(), indent=2) if args.json else res.message)
                return 1
            results = []
            ok_all = True
            for ctrl in bt_ctrls:
                r = disconnect_bluetooth(ctrl.mac)
                ok_all = ok_all and r.ok
                results.append({"controller": ctrl.name, **r.to_dict()})
            if args.json:
                print(json.dumps({"ok": ok_all, "results": results}, indent=2))
            else:
                for item in results:
                    mark = "✓" if item["ok"] else "✗"
                    print(f"{mark} {item['controller']}: {item['message']}")
            return 0 if ok_all else 1

        target = find_controller(controllers, args.target)
        if target is None:
            res = ActionResult(False, f"Controller not found: {args.target}", code="not_found")
            print(json.dumps(res.to_dict(), indent=2) if args.json else res.message, file=sys.stderr)
            return 1
        if not target.is_bluetooth:
            res = ActionResult(False, f"{target.name} is connected via USB and cannot be disconnected over Bluetooth.", code="usb_connected")
            print(json.dumps(res.to_dict(), indent=2) if args.json else res.message, file=sys.stderr)
            return 1
        res = disconnect_bluetooth(target.mac)
        if args.json:
            print(json.dumps(res.to_dict(), indent=2))
        else:
            print(f"{target.name}: {res.message}")
        return 0 if res.ok else 1

    if args.command == "swap":
        res = swap_p1_p2(cfg, controllers)
        print(json.dumps(res.to_dict(), indent=2) if args.json else res.message)
        return 0 if res.ok else 1

    if args.command == "set-p1":
        target = find_controller(controllers, args.target)
        if target is None:
            res = ActionResult(False, f"Controller not found: {args.target}", code="not_found")
            print(json.dumps(res.to_dict(), indent=2) if args.json else res.message, file=sys.stderr)
            return 1
        res = make_player_one(cfg, controllers, target)
        print(json.dumps(res.to_dict(), indent=2) if args.json else res.message)
        return 0 if res.ok else 1

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
