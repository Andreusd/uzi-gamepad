# UziGamepad

Native Rust GNOME system tray monitor, embedded **HTTPS LAN WebApp (PWA)**, live gamepad tester & drift analyzer, battery & session tracker, event-driven idle auto-shutoff daemon, and Player 1 / Player 2 slot reorder tool for PlayStation (DualSense, DualShock 4) and Linux gamepads.

Modeled after **UziDrive**, **UziMonitor**, and **UziWatch** using the same lightweight pure-Rust `axum` + `rustls` + `zbus` + `tokio` architecture.

## Features
- **Embedded Mobile-First WebApp (`https://<LAN_IP>:8006`)**:
  - HTTPS (TLS 1.3 self-signed ECDSA P-256) with automatic `http://` → `https://` redirect on the same port and **6-digit PIN authentication** (`HttpOnly; Secure` cookie + brute-force lockout).
  - **Live Controller Dashboard (WebSocket)**: real-time cards for all connected pads with Player slot (`P1`, `P2`, …), battery % + charging indicator + session drain sparkline, `BT`/`USB` badge, session duration, live idle auto-off countdown, one-tap **P1 ↔ P2 Swap** / **Make P1**, and **Power Off** (individual or all).
  - **Ping / Find Controller (Rumble)**: zero-sudo Linux `evdev` Force-Feedback vibration (`ping` double-pulse or `find` strong triple-pulse) to identify P1/P2 or locate a misplaced controller.
  - **Phone as Virtual Gamepad (`/dev/uinput`)**: zero-sudo fullscreen multi-touch landscape touch controller (dual analog sticks, 8-way sliding D-pad, PlayStation/Xbox face buttons, L1/L2/R1/R2/L3/R3, Share/PS/Options, haptic feedback, and live RTT ms) supporting up to 4 phones simultaneously as standard Xbox 360 Linux virtual controllers.
  - **Live Gamepad Tester & Drift Analyzer**: 60Hz WebSocket stream from `/dev/input/event*` showing dual analog stick SVG plots, live center-drift %, circularity error polygon, L2/R2 analog trigger bars, interactive button/D-pad grid, and live polling rate (Hz).
  - **Live Settings & Profile Editor**: toggle idle auto-off, adjust timeout & battery warning thresholds, and manage friendly controller names/icons by MAC directly from your phone.
- **Auto-Hiding Unified Tray Icon (`uzigamepad.service`)**:
  - Automatically hides from the GNOME top bar (`Status = Passive`) when no controllers are connected and appears immediately when 1+ connect.
  - Automatically re-registers with `StatusNotifierWatcher` if GNOME Shell restarts or unlocks.
  - Shows **🌐 Open UziGamepad Web**, live **🔑 Pairing PIN**, and **♻️ Reset Pairing PIN** directly in the menu.
  - Crisp minimalist 24×24 gamepad icon matching UziDrive, UziLibrary, UziClaw, and UziWatch (bright silhouette + bottom-right status dot: green = healthy, amber ≤25%, red ≤10%, blue = charging).
- **Per-Controller Live Info**:
  - Optional custom friendly names & icons mapped by Bluetooth MAC in `~/.config/uzigamepad/config.json`, with automatic fallback discovery for any connected gamepad.
  - Player slot (`P1`, `P2`, ...), battery percentage, connection type (`BT` / `USB`), charging state (`Charging ⚡` / `Full` / `Discharging`), and session duration.
- **One-Click Power Off**:
  - Disconnects/powers off individual Bluetooth controllers or all at once via BlueZ D-Bus (no `sudo` required).
- **In-Place P1 ↔ P2 Reordering (No Reconnect Needed)**:
  - Rebinds `hid-playstation` in the chosen order via `/usr/local/sbin/uzigamepad-hid-reorder` so `js0`/`js1` and Moonlight player slots swap without turning off Bluetooth.
- **Event-Driven Idle Auto-Off (15 min default)**:
  - Monitors each Bluetooth controller's main `evdev` node via Linux `epoll` (`tokio::io::unix::AsyncFd`, zero wakeups while idle) with analog stick deadzone filtering (ignores stick drift and motion sensors) and powers it off after 15 minutes of inactivity. Toggleable directly in the tray menu or WebApp.
- **Desktop Notifications**:
  - Connect, disconnect, idle auto-off, low battery (≤25%), and critical battery (≤10%) alerts.

## Quick Setup

Run the installer (builds the Rust release binary, installs `~/.local/bin/uzigamepad`, locked-down root reorder helper + sudoers rule, and systemd user service):
```bash
~/Documents/Projects/UziGamepad/uzi-gamepad/scripts/install.sh
```

For upgrades when the root reorder helper is already installed:
```bash
UZIGAMEPAD_SKIP_SUDO=1 ~/Documents/Projects/UziGamepad/uzi-gamepad/scripts/install.sh
```

## CLI Usage
```bash
uzigamepad run               # Run daemon + WebApp + system tray (--no-tray, --no-web)
uzigamepad pin               # Show WebApp HTTPS URL and 6-digit pairing PIN
uzigamepad reset-pin         # Rotate pairing PIN and revoke all paired sessions
uzigamepad status            # Show connected controllers, slots, battery, and session duration
uzigamepad status --json     # Structured JSON output
uzigamepad rumble p1         # Ping/vibrate Player 1 (patterns: ping, find, pulse)
uzigamepad off p1            # Turn off Player 1 (also accepts name substring or MAC)
uzigamepad off dualsense     # Turn off by name
uzigamepad off all           # Turn off all connected Bluetooth controllers
uzigamepad swap              # Swap P1 and P2 slots without disconnecting Bluetooth
uzigamepad set-p1 dualsense  # Move a controller to P1
```

## Configuration
Auto-created at `~/.config/uzigamepad/config.json`. You can map custom names and emoji icons to your controllers by Bluetooth MAC address:

```json
{
  "notifications": true,
  "low_battery_warning": 25,
  "critical_battery_warning": 10,
  "idle_auto_off_enabled": true,
  "idle_timeout_minutes": 15,
  "ensure_bt_connectable": true,
  "poll_interval_sec": 2,
  "idle_poll_interval_sec": 10,
  "reorder_helper": "/usr/local/sbin/uzigamepad-hid-reorder",
  "web_enabled": true,
  "web_bind": "0.0.0.0",
  "web_port": 8006,
  "web_tls": true,
  "web_require_pin": true,
  "controllers": {
    "AA:BB:CC:DD:EE:01": { "name": "DualSense (Black)", "icon": "⚫" },
    "AA:BB:CC:DD:EE:02": { "name": "DualShock 4 (Green Camo)", "icon": "🟢" }
  }
}
```
