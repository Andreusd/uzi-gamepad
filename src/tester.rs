//! Zero-sudo live evdev gamepad input stream for WebSocket Gamepad Tester & Stick Drift Analyzer.

use axum::extract::ws::{Message, WebSocket};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tracing::debug;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;

const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_Z: u16 = 2; // L2
const ABS_RX: u16 = 3;
const ABS_RY: u16 = 4;
const ABS_RZ: u16 = 5; // R2
const ABS_HAT0X: u16 = 16;
const ABS_HAT0Y: u16 = 17;

const EVIOCGABS_BASE: libc::c_ulong = 0x8018_4540;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[derive(Clone, Copy)]
struct AxisRange {
    min: i32,
    max: i32,
    value: i32,
}

impl AxisRange {
    fn norm_signed(&self) -> f64 {
        let span = f64::from(self.max - self.min);
        if span <= 0.0 {
            return 0.0;
        }
        let center = (f64::from(self.min) + f64::from(self.max)) / 2.0;
        let half = span / 2.0;
        ((f64::from(self.value) - center) / half).clamp(-1.0, 1.0)
    }

    fn norm_unsigned(&self) -> f64 {
        let span = f64::from(self.max - self.min);
        if span <= 0.0 {
            return 0.0;
        }
        ((f64::from(self.value) - f64::from(self.min)) / span).clamp(0.0, 1.0)
    }
}

#[derive(Serialize)]
struct TesterFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    lx: f64,
    ly: f64,
    rx: f64,
    ry: f64,
    l2: f64,
    r2: f64,
    hat_x: i32,
    hat_y: i32,
    raw: RawAxes,
    buttons: Vec<String>,
    hz: u32,
}

#[derive(Serialize)]
struct RawAxes {
    lx: i32,
    ly: i32,
    rx: i32,
    ry: i32,
    l2: i32,
    r2: i32,
}

fn read_abs_info(fd: libc::c_int, code: u16) -> Option<InputAbsInfo> {
    let mut info = InputAbsInfo::default();
    let req = EVIOCGABS_BASE + u64::from(code);
    let rc = unsafe { libc::ioctl(fd, req as _, &mut info) };
    if rc >= 0 && info.maximum > info.minimum {
        Some(info)
    } else {
        None
    }
}

pub fn button_code_name(code: u16) -> String {
    match code {
        304 => "south".to_string(),      // Cross / A
        305 => "east".to_string(),       // Circle / B
        307 => "north".to_string(),      // Triangle / Y
        308 => "west".to_string(),       // Square / X
        310 => "l1".to_string(),
        311 => "r1".to_string(),
        312 => "l2_btn".to_string(),
        313 => "r2_btn".to_string(),
        314 => "select".to_string(),     // Create / Share / Back
        315 => "start".to_string(),      // Options / Start
        316 => "mode".to_string(),       // PS / Guide
        317 => "l3".to_string(),
        318 => "r3".to_string(),
        544 => "dpad_up".to_string(),
        545 => "dpad_down".to_string(),
        546 => "dpad_left".to_string(),
        547 => "dpad_right".to_string(),
        272 => "touchpad".to_string(),
        other => format!("btn_{other}"),
    }
}

fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

fn build_frame(axes: &HashMap<u16, AxisRange>, buttons: &BTreeSet<String>, hz: u32) -> TesterFrame {
    let default_stick = AxisRange {
        min: 0,
        max: 255,
        value: 128,
    };
    let default_trig = AxisRange {
        min: 0,
        max: 255,
        value: 0,
    };
    let default_hat = AxisRange {
        min: -1,
        max: 1,
        value: 0,
    };

    let lx = axes.get(&ABS_X).copied().unwrap_or(default_stick);
    let ly = axes.get(&ABS_Y).copied().unwrap_or(default_stick);
    let rx = axes.get(&ABS_RX).copied().unwrap_or(default_stick);
    let ry = axes.get(&ABS_RY).copied().unwrap_or(default_stick);
    let l2 = axes.get(&ABS_Z).copied().unwrap_or(default_trig);
    let r2 = axes.get(&ABS_RZ).copied().unwrap_or(default_trig);
    let hx = axes.get(&ABS_HAT0X).copied().unwrap_or(default_hat);
    let hy = axes.get(&ABS_HAT0Y).copied().unwrap_or(default_hat);

    TesterFrame {
        kind: "input",
        lx: round4(lx.norm_signed()),
        ly: round4(ly.norm_signed()),
        rx: round4(rx.norm_signed()),
        ry: round4(ry.norm_signed()),
        l2: round4(l2.norm_unsigned()),
        r2: round4(r2.norm_unsigned()),
        hat_x: hx.value.clamp(-1, 1),
        hat_y: hy.value.clamp(-1, 1),
        raw: RawAxes {
            lx: lx.value,
            ly: ly.value,
            rx: rx.value,
            ry: ry.value,
            l2: l2.value,
            r2: r2.value,
        },
        buttons: buttons.iter().cloned().collect(),
        hz,
    }
}

/// Stream live evdev inputs from `event_path` over `socket` until client disconnects or device unplugs.
pub async fn stream_gamepad_tester(
    mut socket: WebSocket,
    event_path: String,
    controller_name: String,
) {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&event_path)
    {
        Ok(f) => f,
        Err(e) => {
            let err_json = serde_json::json!({
                "type": "error",
                "message": format!("Cannot open {event_path}: {e}")
            });
            let _ = socket.send(Message::Text(err_json.to_string().into())).await;
            return;
        }
    };

    let raw_fd = file.as_raw_fd();
    let mut axes: HashMap<u16, AxisRange> = HashMap::new();
    for code in [
        ABS_X, ABS_Y, ABS_Z, ABS_RX, ABS_RY, ABS_RZ, ABS_HAT0X, ABS_HAT0Y,
    ] {
        if let Some(info) = read_abs_info(raw_fd, code) {
            axes.insert(
                code,
                AxisRange {
                    min: info.minimum,
                    max: info.maximum,
                    value: info.value,
                },
            );
        }
    }

    let owned_fd: OwnedFd = file.into();
    let async_fd = match unsafe { AsyncFd::register_with_interest(owned_fd, Interest::READABLE) } {
        Ok(fd) => fd,
        Err(e) => {
            let err_json = serde_json::json!({
                "type": "error",
                "message": format!("Failed to register async evdev watcher: {e}")
            });
            let _ = socket.send(Message::Text(err_json.to_string().into())).await;
            return;
        }
    };

    debug!("Started live gamepad tester on {event_path} ({controller_name})");

    let mut buttons: BTreeSet<String> = BTreeSet::new();

    // Send initial state immediately so UI renders sticks & triggers at rest
    let init_frame = build_frame(&axes, &buttons, 0);
    if let Ok(text) = serde_json::to_string(&init_frame)
        && socket.send(Message::Text(text.into())).await.is_err()
    {
        return;
    }

    let mut events: [libc::input_event; 64] = unsafe { std::mem::zeroed() };
    let event_size = std::mem::size_of::<libc::input_event>();
    let buf_bytes = events.len() * event_size;

    let mut syn_count_window: u32 = 0;
    let mut current_hz: u32 = 0;
    let mut hz_window_start = Instant::now();
    let mut last_sent = Instant::now();
    let mut dirty = false;
    let mut frame_tick = tokio::time::interval(Duration::from_millis(16)); // ~60fps cap
    frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            readable = async_fd.readable() => {
                let mut guard = match readable {
                    Ok(g) => g,
                    Err(_) => break,
                };

                let mut device_gone = false;
                let mut key_changed = false;
                let mut reads = 0usize;

                loop {
                    let fd = async_fd.get_ref().as_raw_fd();
                    let n = unsafe { libc::read(fd, events.as_mut_ptr().cast(), buf_bytes) };
                    if n < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::WouldBlock {
                            guard.clear_ready();
                        } else if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        } else {
                            device_gone = true;
                        }
                        break;
                    }
                    if n == 0 {
                        device_gone = true;
                        break;
                    }

                    let count = (n as usize) / event_size;
                    for ev in &events[..count] {
                        match ev.type_ {
                            EV_SYN => {
                                if ev.code == 0 {
                                    syn_count_window = syn_count_window.saturating_add(1);
                                }
                            }
                            EV_KEY => {
                                let name = button_code_name(ev.code);
                                if ev.value != 0 {
                                    buttons.insert(name);
                                } else {
                                    buttons.remove(&name);
                                }
                                dirty = true;
                                key_changed = true;
                            }
                            EV_ABS => {
                                if let Some(range) = axes.get_mut(&ev.code) {
                                    if range.value != ev.value {
                                        range.value = ev.value;
                                        dirty = true;
                                    }
                                } else {
                                    let (min, max) = if ev.code == ABS_HAT0X || ev.code == ABS_HAT0Y {
                                        (-1, 1)
                                    } else {
                                        (0, 255)
                                    };
                                    axes.insert(ev.code, AxisRange { min, max, value: ev.value });
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }

                    reads += 1;
                    if reads >= 8 {
                        break;
                    }
                }

                if device_gone {
                    let gone = serde_json::json!({
                        "type": "disconnected",
                        "message": format!("{controller_name} disconnected")
                    });
                    let _ = socket.send(Message::Text(gone.to_string().into())).await;
                    break;
                }

                // Deliver button presses immediately for crisp UI feel
                if key_changed && last_sent.elapsed() >= Duration::from_millis(6) {
                    let frame = build_frame(&axes, &buttons, current_hz);
                    if let Ok(text) = serde_json::to_string(&frame) {
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                        dirty = false;
                        last_sent = Instant::now();
                    }
                }
            }
            _ = frame_tick.tick() => {
                let elapsed = hz_window_start.elapsed();
                let mut hz_updated = false;
                if elapsed >= Duration::from_millis(500) {
                    let new_hz = ((f64::from(syn_count_window)) / elapsed.as_secs_f64()).round() as u32;
                    syn_count_window = 0;
                    hz_window_start = Instant::now();
                    if new_hz != current_hz {
                        current_hz = new_hz;
                        hz_updated = true;
                    }
                }

                if dirty || hz_updated {
                    let frame = build_frame(&axes, &buttons, current_hz);
                    if let Ok(text) = serde_json::to_string(&frame) {
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                        dirty = false;
                        last_sent = Instant::now();
                    }
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    debug!("Stopped live gamepad tester on {event_path}");
}
