//! Event-driven async Linux evdev activity watcher for idle auto-off (with stick deadzone filtering).

use crate::devices::{ControllerInfo, now_epoch_secs};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;

// Standard gamepad analog stick & trigger codes
const STICK_AXES: &[u16] = &[0, 1, 3, 4]; // ABS_X, ABS_Y, ABS_RX, ABS_RY
const TRIGGER_AXES: &[u16] = &[2, 5]; // ABS_Z, ABS_RZ
const HAT_AXES: &[u16] = &[16, 17]; // ABS_HAT0X, ABS_HAT0Y

// ioctl EVIOCGABS(axis): _IOR('E', 0x40 + axis, struct input_absinfo[6 ints = 24 bytes])
const EVIOCGABS_BASE: libc::c_ulong = 0x8018_4540;

#[repr(C)]
#[derive(Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[derive(Debug, Clone, Copy)]
pub struct AxisCalibration {
    pub minimum: i32,
    pub maximum: i32,
    pub center: f64,
    pub deadzone: f64,
}

fn read_axis_calibration(fd: libc::c_int, code: u16) -> AxisCalibration {
    let mut info = InputAbsInfo::default();
    let req = EVIOCGABS_BASE + u64::from(code);
    // SAFETY: `info` matches Linux `struct input_absinfo` (6 x i32 = 24 bytes) for EVIOCGABS.
    let rc = unsafe { libc::ioctl(fd, req as _, &mut info) };
    if rc >= 0 && info.maximum > info.minimum {
        let center = (f64::from(info.minimum) + f64::from(info.maximum)) / 2.0;
        let span = f64::from(info.maximum - info.minimum);
        return AxisCalibration {
            minimum: info.minimum,
            maximum: info.maximum,
            center,
            deadzone: span * 0.22,
        };
    }

    // PlayStation default (0..255)
    AxisCalibration {
        minimum: 0,
        maximum: 255,
        center: 127.5,
        deadzone: 55.0,
    }
}

/// Return true if an evdev event represents intentional user input (ignoring drift/noise).
pub fn is_meaningful_input(
    ev_type: u16,
    ev_code: u16,
    ev_value: i32,
    axis_cal: Option<&HashMap<u16, AxisCalibration>>,
) -> bool {
    if ev_type == EV_KEY {
        return true;
    }

    if ev_type == EV_ABS {
        if HAT_AXES.contains(&ev_code) {
            return ev_value != 0;
        }

        let cal = axis_cal.and_then(|m| m.get(&ev_code));
        if TRIGGER_AXES.contains(&ev_code) {
            if let Some(c) = cal {
                let threshold = f64::from(c.minimum) + f64::from(c.maximum - c.minimum) * 0.15;
                return f64::from(ev_value) > threshold;
            }
            return ev_value > 30;
        }

        if STICK_AXES.contains(&ev_code) {
            if let Some(c) = cal {
                return (f64::from(ev_value) - c.center).abs() > c.deadzone;
            }
            return (f64::from(ev_value) - 127.5).abs() > 55.0;
        }
    }

    false
}

struct WatchedTask {
    event_path: String,
    handle: JoinHandle<()>,
}

/// Watches connected Bluetooth controllers' evdev nodes via epoll (`AsyncFd`) and tracks last input time.
pub struct IdleMonitor {
    watched: HashMap<String, WatchedTask>,
    last_activity: Arc<Mutex<HashMap<String, f64>>>,
}

impl IdleMonitor {
    pub fn new() -> Self {
        Self {
            watched: HashMap::new(),
            last_activity: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Open newly connected BT controller event nodes and stop watchers for disconnected ones.
    pub fn sync_controllers(&mut self, controllers: &[ControllerInfo], now: f64) {
        let mut desired: HashMap<String, String> = HashMap::new();
        let mut active_keys: HashSet<String> = HashSet::new();

        for ctrl in controllers {
            let key = ctrl.identifier().to_string();
            active_keys.insert(key.clone());
            if ctrl.is_bluetooth()
                && let Some(ref ev) = ctrl.event_dev
            {
                desired.insert(key, ev.clone());
            }
        }

        // Stop watchers for disconnected, changed, or finished tasks
        let to_remove: Vec<String> = self
            .watched
            .iter()
            .filter(|(k, w)| {
                w.handle.is_finished()
                    || desired.get(*k).map(String::as_str) != Some(w.event_path.as_str())
            })
            .map(|(k, _)| k.clone())
            .collect();

        for key in to_remove {
            if let Some(task) = self.watched.remove(&key) {
                task.handle.abort();
            }
        }

        // Remove stale activity timestamps and seed new ones
        {
            let mut act = self.last_activity.lock().unwrap();
            act.retain(|k, _| active_keys.contains(k));
            for key in desired.keys() {
                act.entry(key.clone()).or_insert(now);
            }
        }

        // Spawn event-driven watchers for newly connected BT controllers
        for (key, ev_path) in desired {
            if self.watched.contains_key(&key) {
                continue;
            }
            match spawn_evdev_watcher(key.clone(), ev_path.clone(), self.last_activity.clone()) {
                Ok(handle) => {
                    debug!("Watching {} for idle activity ({})", ev_path, key);
                    self.watched.insert(
                        key,
                        WatchedTask {
                            event_path: ev_path,
                            handle,
                        },
                    );
                }
                Err(e) => {
                    warn!("Cannot open {} for idle monitoring: {}", ev_path, e);
                }
            }
        }
    }

    /// Reset all idle timers to `now` (e.g. when toggling idle auto-off ON).
    pub fn reset_all(&self, now: f64) {
        let mut act = self.last_activity.lock().unwrap();
        for ts in act.values_mut() {
            *ts = now;
        }
    }

    pub fn idle_seconds(&self, key: &str, now: f64) -> f64 {
        let act = self.last_activity.lock().unwrap();
        match act.get(key) {
            Some(&last) => (now - last).max(0.0),
            None => 0.0,
        }
    }

    pub fn stop(&mut self) {
        for (_, task) in self.watched.drain() {
            task.handle.abort();
        }
    }
}

impl Drop for IdleMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_evdev_watcher(
    key: String,
    event_path: String,
    last_activity: Arc<Mutex<HashMap<String, f64>>>,
) -> std::io::Result<JoinHandle<()>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&event_path)?;

    let raw_fd = file.as_raw_fd();
    let mut axis_cal: HashMap<u16, AxisCalibration> = HashMap::new();
    for &code in STICK_AXES.iter().chain(TRIGGER_AXES.iter()) {
        axis_cal.insert(code, read_axis_calibration(raw_fd, code));
    }

    let owned_fd: OwnedFd = file.into();
    // SAFETY: `owned_fd` is a valid, exclusively owned, non-blocking file descriptor.
    let async_fd = unsafe { AsyncFd::register_with_interest(owned_fd, Interest::READABLE)? };

    let handle = tokio::spawn(async move {
        let mut events: [libc::input_event; 32] = unsafe { std::mem::zeroed() };
        let event_size = std::mem::size_of::<libc::input_event>();
        let buf_bytes = events.len() * event_size;

        loop {
            let mut guard = match async_fd.readable().await {
                Ok(g) => g,
                Err(_) => break,
            };

            let mut active = false;
            let mut device_gone = false;
            let mut reads = 0usize;

            loop {
                let raw = async_fd.get_ref().as_raw_fd();
                // SAFETY: `events` is valid writable memory of size `buf_bytes`.
                let n = unsafe { libc::read(raw, events.as_mut_ptr().cast(), buf_bytes) };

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
                    if is_meaningful_input(ev.type_, ev.code, ev.value, Some(&axis_cal)) {
                        active = true;
                    }
                }

                reads += 1;
                if reads >= 16 {
                    // Yield back to executor under heavy input bursts; readiness remains set.
                    break;
                }
            }

            if active {
                let now = now_epoch_secs();
                let mut act = last_activity.lock().unwrap();
                act.insert(key.clone(), now);
            }

            if device_gone {
                debug!("Evdev watcher exiting (device disconnected): {}", event_path);
                break;
            }
        }
    });

    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_deadzone_filtering() {
        let mut cal = HashMap::new();
        cal.insert(
            0,
            AxisCalibration {
                minimum: 0,
                maximum: 255,
                center: 127.5,
                deadzone: 55.0,
            },
        );
        cal.insert(
            2,
            AxisCalibration {
                minimum: 0,
                maximum: 255,
                center: 127.5,
                deadzone: 55.0,
            },
        );

        // Button press -> active
        assert!(is_meaningful_input(EV_KEY, 304, 1, Some(&cal)));
        // Stick drift near center -> ignored
        assert!(!is_meaningful_input(EV_ABS, 0, 128, Some(&cal)));
        assert!(!is_meaningful_input(EV_ABS, 0, 150, Some(&cal)));
        // Deliberate stick push -> active
        assert!(is_meaningful_input(EV_ABS, 0, 230, Some(&cal)));
        assert!(is_meaningful_input(EV_ABS, 0, 10, Some(&cal)));
        // Trigger noise vs deliberate pull
        assert!(!is_meaningful_input(EV_ABS, 2, 10, Some(&cal)));
        assert!(is_meaningful_input(EV_ABS, 2, 120, Some(&cal)));
        // D-pad hat
        assert!(!is_meaningful_input(EV_ABS, 16, 0, Some(&cal)));
        assert!(is_meaningful_input(EV_ABS, 16, -1, Some(&cal)));
    }
}
