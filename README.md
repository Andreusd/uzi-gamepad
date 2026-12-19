# UziGamepad

Native Rust GNOME system tray monitor, battery & session tracker, event-driven idle auto-shutoff daemon, and Player 1 / Player 2 slot reorder tool for PlayStation (DualSense, DualShock 4) and Linux gamepads.

Modeled after **UziDrive** using the same lightweight pure-Rust `zbus` (`StatusNotifierItem` + `DBusMenu`) + `tokio` architecture.

## Features
- **Auto-Hiding Unified Tray Icon (`uzigamepad.service`)**:
  - Automatically hides from the GNOME top bar (`Status = Passive`) when no controllers are connected and appears immediately when 1+ connect.
  - Automatically re-registers with `StatusNotifierWatcher` if GNOME Shell restarts or unlocks.
  - Crisp minimalist 24×24 gamepad icon matching UziDrive, UziLibrary, UziClaw, and UziWatch (bright silhouette + bottom-right status dot: green = healthy, amber ≤25%, red ≤10%, blue = charging).
- **Per-Controller Live Info**:
  - Optional custom friendly names & icons mapped by Bluetooth MAC in `~/.config/uzigamepad/config.json`, with automatic fallback discovery for any connected gamepad.
  - Player slot (`P1`, `P2`, ...), battery percentage, connection type (`BT` / `USB`), charging state (`Charging ⚡` / `Full` / `Discharging`), and session duration.
- **One-Click Power Off**:
  - Disconnects/powers off individual Bluetooth controllers or all at once via BlueZ D-Bus (no `sudo` required).
- **In-Place P1 ↔ P2 Reordering (No Reconnect Needed)**:
  - Rebinds `hid-playstation` in the chosen order via `/usr/local/sbin/uzigamepad-hid-reorder` so `js0`/`js1` and Moonlight player slots swap without turning off Bluetooth.
- **Event-Driven Idle Auto-Off (15 min default)**:
  - Monitors each Bluetooth controller's main `evdev` node via Linux `epoll` (`tokio::io::unix::AsyncFd`, zero wakeups while idle) with analog stick deadzone filtering (ignores stick drift and motion sensors) and powers it off after 15 minutes of inactivity. Toggleable directly in the tray menu.
- **Desktop Notifications**:
  - Connect, disconnect, idle auto-off, low battery (≤25%), and critical battery (≤10%) alerts.

## Quick Setup

Run the installer (builds the Rust release binary, installs `~/.local/bin/uzigamepad`, locked-down root reorder helper + sudoers rule, and systemd user service):
```bash
~/Documents/Projects/UziGamepad/scripts/install.sh
```

For upgrades when the root reorder helper is already installed:
```bash
UZIGAMEPAD_SKIP_SUDO=1 ~/Documents/Projects/UziGamepad/scripts/install.sh
```

## CLI Usage
```bash
uzigamepad status            # Show connected controllers, slots, battery, and session duration
uzigamepad status --json     # Structured JSON output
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
  "controllers": {
    "AA:BB:CC:DD:EE:01": { "name": "DualSense (Black)", "icon": "⚫" },
    "AA:BB:CC:DD:EE:02": { "name": "DualShock 4 (Green Camo)", "icon": "🟢" }
  }
}
```
