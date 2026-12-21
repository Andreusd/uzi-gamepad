//! Zero-sudo Linux `/dev/uinput` Virtual Gamepad for Phone-as-Controller over WebSocket.

use crate::state::AppBridge;
use axum::extract::ws::{Message, WebSocket};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tracing::{debug, info, warn};

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0x00;

const BUS_USB: u16 = 0x03;
// Standard Xbox 360 Controller USB IDs so Steam, Proton, SDL2/SDL3, RetroArch,
// and Moonlight apply native zero-config button/axis mappings automatically.
const VENDOR_MICROSOFT: u16 = 0x045e;
const PRODUCT_XBOX360: u16 = 0x028e;
const VERSION_XBOX360: u16 = 0x0110;

// Verified against <linux/uinput.h> on x86_64 Linux
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;

const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_Z: u16 = 2; // L2
const ABS_RX: u16 = 3;
const ABS_RY: u16 = 4;
const ABS_RZ: u16 = 5; // R2
const ABS_HAT0X: u16 = 16;
const ABS_HAT0Y: u16 = 17;

const ALL_BUTTONS: &[u16] = &[
    304, // BTN_SOUTH (A / Cross)
    305, // BTN_EAST  (B / Circle)
    307, // BTN_NORTH (Y / Triangle)
    308, // BTN_WEST  (X / Square)
    310, // BTN_TL    (LB / L1)
    311, // BTN_TR    (RB / R1)
    314, // BTN_SELECT (Back / Share)
    315, // BTN_START  (Start / Options)
    316, // BTN_MODE   (Guide / PS)
    317, // BTN_THUMBL (L3)
    318, // BTN_THUMBR (R3)
];

const MAX_VIRTUAL_PADS: usize = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsInfo,
}

/// Manages active virtual pad slot numbers (1..=4).
pub struct VirtualPadManager {
    active_slots: StdMutex<BTreeSet<usize>>,
}

impl VirtualPadManager {
    pub fn new() -> Self {
        Self {
            active_slots: StdMutex::new(BTreeSet::new()),
        }
    }

    pub fn allocate_slot(&self) -> Option<usize> {
        let mut g = self.active_slots.lock().unwrap();
        for slot in 1..=MAX_VIRTUAL_PADS {
            if !g.contains(&slot) {
                g.insert(slot);
                return Some(slot);
            }
        }
        None
    }

    pub fn release_slot(&self, slot: usize) {
        self.active_slots.lock().unwrap().remove(&slot);
    }

    pub fn active_count(&self) -> usize {
        self.active_slots.lock().unwrap().len()
    }
}

pub fn map_button_name(name: &str) -> Option<u16> {
    match name {
        "south" | "a" | "cross" => Some(304),
        "east" | "b" | "circle" => Some(305),
        "north" | "y" | "triangle" => Some(307),
        "west" | "x" | "square" => Some(308),
        "l1" | "lb" => Some(310),
        "r1" | "rb" => Some(311),
        "select" | "back" | "share" => Some(314),
        "start" | "options" => Some(315),
        "mode" | "ps" | "home" => Some(316),
        "l3" => Some(317),
        "r3" => Some(318),
        _ => None,
    }
}

struct VirtualGamepad {
    file: File,
    name: String,
    destroyed: bool,
}

impl VirtualGamepad {
    fn create(name: &str) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")?;
        let fd = file.as_raw_fd();

        ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_SYN))?;
        ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_KEY))?;
        ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_ABS))?;

        for &btn in ALL_BUTTONS {
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(btn))?;
        }

        // Sticks: -32768..32767
        for code in [ABS_X, ABS_Y, ABS_RX, ABS_RY] {
            setup_abs(fd, code, -32768, 32767, 16, 128)?;
        }
        // Analog Triggers: 0..255
        for code in [ABS_Z, ABS_RZ] {
            setup_abs(fd, code, 0, 255, 0, 0)?;
        }
        // D-Pad Hat: -1..1
        for code in [ABS_HAT0X, ABS_HAT0Y] {
            setup_abs(fd, code, -1, 1, 0, 0)?;
        }

        let mut name_buf = [0u8; 80];
        let bytes = name.as_bytes();
        let copy_len = bytes.len().min(79);
        name_buf[..copy_len].copy_from_slice(&bytes[..copy_len]);

        let setup = UinputSetup {
            id: InputId {
                bustype: BUS_USB,
                vendor: VENDOR_MICROSOFT,
                product: PRODUCT_XBOX360,
                version: VERSION_XBOX360,
            },
            name: name_buf,
            ff_effects_max: 0,
        };

        // SAFETY: `setup` matches Linux `struct uinput_setup` (92 bytes).
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) } < 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(Self {
            file,
            name: name.to_string(),
            destroyed: false,
        })
    }

    fn emit_batch(&mut self, events: &[(u16, u16, i32)]) {
        if self.destroyed || events.is_empty() {
            return;
        }
        let mut raw_events: Vec<libc::input_event> = Vec::with_capacity(events.len() + 1);
        for &(type_, code, value) in events {
            raw_events.push(libc::input_event {
                time: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                type_,
                code,
                value,
            });
        }
        raw_events.push(libc::input_event {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });

        let byte_len = raw_events.len() * std::mem::size_of::<libc::input_event>();
        let bytes = unsafe { std::slice::from_raw_parts(raw_events.as_ptr().cast::<u8>(), byte_len) };
        let _ = self.file.write_all(bytes);
    }

    fn reset_all(&mut self) {
        let mut batch = Vec::with_capacity(ALL_BUTTONS.len() + 8);
        for &btn in ALL_BUTTONS {
            batch.push((EV_KEY, btn, 0));
        }
        for code in [
            ABS_X, ABS_Y, ABS_RX, ABS_RY, ABS_Z, ABS_RZ, ABS_HAT0X, ABS_HAT0Y,
        ] {
            batch.push((EV_ABS, code, 0));
        }
        self.emit_batch(&batch);
    }

    fn destroy(&mut self) {
        if !self.destroyed {
            self.reset_all();
            self.destroyed = true;
            unsafe {
                let _ = libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _);
            }
            debug!("Destroyed virtual gamepad: {}", self.name);
        }
    }
}

impl Drop for VirtualGamepad {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn ioctl_int(fd: libc::c_int, req: libc::c_ulong, val: libc::c_int) -> std::io::Result<()> {
    if unsafe { libc::ioctl(fd, req as _, val) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn setup_abs(
    fd: libc::c_int,
    code: u16,
    min: i32,
    max: i32,
    fuzz: i32,
    flat: i32,
) -> std::io::Result<()> {
    ioctl_int(fd, UI_SET_ABSBIT, i32::from(code))?;
    let abs = UinputAbsSetup {
        code,
        _pad: 0,
        absinfo: InputAbsInfo {
            value: 0,
            minimum: min,
            maximum: max,
            fuzz,
            flat,
            resolution: 0,
        },
    };
    // SAFETY: `abs` matches Linux `struct uinput_abs_setup` (28 bytes).
    if unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &abs) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn stick_to_i32(v: f64) -> i32 {
    let clamped = v.clamp(-1.0, 1.0);
    if clamped >= 0.0 {
        (clamped * 32767.0).round() as i32
    } else {
        (clamped * 32768.0).round() as i32
    }
}

fn trigger_to_i32(v: f64) -> i32 {
    (v.clamp(0.0, 1.0) * 255.0).round() as i32
}

#[derive(Deserialize)]
#[serde(tag = "t")]
enum VpadCommand {
    /// Single button press/release: {"t":"b","k":"south","v":1}
    #[serde(rename = "b")]
    Button { k: String, v: i32 },
    /// Analog stick update: {"t":"s","side":"l","x":0.4,"y":-0.2}
    #[serde(rename = "s")]
    Stick { side: String, x: f64, y: f64 },
    /// Analog trigger update: {"t":"tr","side":"l","v":0.8}
    #[serde(rename = "tr")]
    Trigger { side: String, v: f64 },
    /// D-pad hat update: {"t":"h","x":-1,"y":0}
    #[serde(rename = "h")]
    Hat { x: i32, y: i32 },
    /// Release all inputs immediately
    #[serde(rename = "reset")]
    Reset,
    /// Latency ping
    #[serde(rename = "ping")]
    Ping { ts: u64 },
}

/// Handle a WebSocket connection for a Phone Virtual Gamepad session.
pub async fn handle_vpad_ws(
    mut socket: WebSocket,
    bridge: Arc<AppBridge>,
    vpad_mgr: Arc<VirtualPadManager>,
) {
    let Some(slot) = vpad_mgr.allocate_slot() else {
        let msg = serde_json::json!({
            "type": "error",
            "message": format!("Maximum {MAX_VIRTUAL_PADS} virtual controllers already connected.")
        });
        let _ = socket.send(Message::Text(msg.to_string().into())).await;
        return;
    };

    let dev_name = format!("UziGamepad Virtual Pad #{slot}");
    let mut vpad = match VirtualGamepad::create(&dev_name) {
        Ok(pad) => pad,
        Err(e) => {
            vpad_mgr.release_slot(slot);
            warn!("Failed to create virtual gamepad via /dev/uinput: {e}");
            let msg = serde_json::json!({
                "type": "error",
                "message": format!("Cannot create virtual gamepad (/dev/uinput): {e}")
            });
            let _ = socket.send(Message::Text(msg.to_string().into())).await;
            return;
        }
    };

    info!("Created virtual gamepad: {dev_name}");
    bridge.push_event("vpad", format!("📱 {dev_name} Connected"), "Phone virtual controller");

    // Wake daemon discovery briefly after kernel creates /dev/input/js*
    {
        let wake = bridge.wake_notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            wake.notify_one();
        });
    }

    let ready = serde_json::json!({
        "type": "ready",
        "slot": slot,
        "name": dev_name,
    });
    if socket
        .send(Message::Text(ready.to_string().into()))
        .await
        .is_err()
    {
        drop(vpad);
        vpad_mgr.release_slot(slot);
        bridge.wake_notify.notify_one();
        return;
    }

    while let Some(msg) = socket.recv().await {
        match msg {
            Ok(Message::Text(txt)) => {
                let Ok(cmd) = serde_json::from_str::<VpadCommand>(&txt) else {
                    continue;
                };
                match cmd {
                    VpadCommand::Button { k, v } => {
                        if let Some(code) = map_button_name(&k) {
                            vpad.emit_batch(&[(EV_KEY, code, if v != 0 { 1 } else { 0 })]);
                        }
                    }
                    VpadCommand::Stick { side, x, y } => {
                        let (cx, cy) = if side == "r" {
                            (ABS_RX, ABS_RY)
                        } else {
                            (ABS_X, ABS_Y)
                        };
                        vpad.emit_batch(&[
                            (EV_ABS, cx, stick_to_i32(x)),
                            (EV_ABS, cy, stick_to_i32(y)),
                        ]);
                    }
                    VpadCommand::Trigger { side, v } => {
                        let code = if side == "r" { ABS_RZ } else { ABS_Z };
                        vpad.emit_batch(&[(EV_ABS, code, trigger_to_i32(v))]);
                    }
                    VpadCommand::Hat { x, y } => {
                        vpad.emit_batch(&[
                            (EV_ABS, ABS_HAT0X, x.clamp(-1, 1)),
                            (EV_ABS, ABS_HAT0Y, y.clamp(-1, 1)),
                        ]);
                    }
                    VpadCommand::Reset => {
                        vpad.reset_all();
                    }
                    VpadCommand::Ping { ts } => {
                        let pong = serde_json::json!({ "type": "pong", "ts": ts });
                        if socket
                            .send(Message::Text(pong.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Ok(Message::Ping(p)) => {
                if socket.send(Message::Pong(p)).await.is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            _ => {}
        }
    }

    info!("Disconnected virtual gamepad: {dev_name}");
    drop(vpad);
    vpad_mgr.release_slot(slot);
    bridge.push_event("vpad", format!("📱 {dev_name} Disconnected"), "Phone disconnected");

    let wake = bridge.wake_notify.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        wake.notify_one();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uinput_abi_layouts_match_linux_x86_64() {
        assert_eq!(std::mem::size_of::<InputId>(), 8);
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::offset_of!(UinputSetup, id), 0);
        assert_eq!(std::mem::offset_of!(UinputSetup, name), 8);
        assert_eq!(std::mem::offset_of!(UinputSetup, ff_effects_max), 88);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
        assert_eq!(std::mem::offset_of!(UinputAbsSetup, code), 0);
        assert_eq!(std::mem::offset_of!(UinputAbsSetup, absinfo), 4);
    }

    #[test]
    fn slot_allocation_and_axis_conversion() {
        let mgr = VirtualPadManager::new();
        assert_eq!(mgr.allocate_slot(), Some(1));
        assert_eq!(mgr.allocate_slot(), Some(2));
        mgr.release_slot(1);
        assert_eq!(mgr.allocate_slot(), Some(1));
        assert_eq!(mgr.active_count(), 2);

        assert_eq!(stick_to_i32(0.0), 0);
        assert_eq!(stick_to_i32(1.0), 32767);
        assert_eq!(stick_to_i32(-1.0), -32768);
        assert_eq!(trigger_to_i32(0.0), 0);
        assert_eq!(trigger_to_i32(1.0), 255);
        assert_eq!(map_button_name("cross"), Some(304));
        assert_eq!(map_button_name("r1"), Some(311));
    }
}
