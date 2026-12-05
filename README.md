# UziController

Native GNOME system tray monitor, battery & session tracker, idle auto-shutoff daemon, and Player 1 / Player 2 slot reorder tool for PlayStation (DualSense, DualShock 4) and Linux gamepads.

Modeled after **UziDrive** using the same lightweight Python `StatusNotifierItem` + `DBusMenu` architecture.

## Features
- **Auto-Hiding Unified Tray Icon (`uzicontroller.service`)**:
  - Automatically hides from the GNOME top bar (`Status = Passive`) when no controllers are connected and appears immediately when 1+ connect.
  - Crisp minimalist 24×24 Cairo gamepad icon matching UziDrive, UziLibrary, and UziClaw (bright silhouette + bottom-right status dot: green = healthy, amber ≤25%, red ≤10%, blue = charging).
- **Per-Controller Live Info**:
  - Optional custom friendly names & icons mapped by Bluetooth MAC in `~/.config/uzicontroller/config.json`, with automatic fallback discovery for any connected gamepad.
  - Player slot (`P1`, `P2`, ...), battery percentage, connection type (`BT` / `USB`), charging state (`Charging ⚡` / `Full` / `Discharging`), and session duration.
- **One-Click Power Off**:
  - Disconnects/powers off individual Bluetooth controllers or all at once via BlueZ D-Bus (no `sudo` required).
- **In-Place P1 ↔ P2 Reordering (No Reconnect Needed)**:
  - Rebinds `hid-playstation` in the chosen order via `/usr/local/sbin/uzicontroller-hid-reorder` so `js0`/`js1` and Moonlight player slots swap without turning off Bluetooth.
- **Idle Auto-Off (15 min default)**:
  - Monitors each Bluetooth controller's main `evdev` node with analog stick deadzone filtering (ignores stick drift and motion sensors) and powers it off after 15 minutes of inactivity. Toggleable directly in the tray menu.
- **Desktop Notifications**:
  - Connect, disconnect, idle auto-off, low battery (≤25%), and critical battery (≤10%) alerts.

## Quick Setup

Run the one-time installer (installs icons, CLI, locked-down root reorder helper + sudoers rule, and systemd user service):
```bash
~/Documents/Projects/UziController/scripts/install.sh
```

## CLI Usage
```bash
uzicontroller status            # Show connected controllers, slots, battery, and session duration
uzicontroller status --json     # Structured JSON output
uzicontroller off p1            # Turn off Player 1 (also accepts name substring or MAC)
uzicontroller off dualsense     # Turn off by name
uzicontroller off all           # Turn off all connected Bluetooth controllers
uzicontroller swap              # Swap P1 and P2 slots without disconnecting Bluetooth
uzicontroller set-p1 dualsense  # Move a controller to P1
```

## Configuration
Auto-created at `~/.config/uzicontroller/config.json`. You can map custom names and emoji icons to your controllers by Bluetooth MAC address:

```json
{
  "notifications": true,
  "low_battery_warning": 25,
  "critical_battery_warning": 10,
  "idle_auto_off_enabled": true,
  "idle_timeout_minutes": 15,
  "controllers": {
    "AA:BB:CC:DD:EE:01": { "name": "DualSense (Black)", "icon": "⚫" },
    "AA:BB:CC:DD:EE:02": { "name": "DualShock 4 (Green Camo)", "icon": "🟢" }
  }
}
```
