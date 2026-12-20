//! Zero-sudo Linux evdev Force-Feedback ("Ping / Find Controller") rumble support.

use crate::devices::ActionResult;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

const EV_FF: u16 = 0x15;
const FF_RUMBLE: u16 = 0x50;
// Verified against <linux/input.h> on x86_64 Linux: sizeof(struct ff_effect) == 48
const EVIOCSFF: libc::c_ulong = 0x4030_4580;
const EVIOCRMFF: libc::c_ulong = 0x4004_4581;

#[repr(C)]
#[derive(Clone, Copy)]
struct FfEffect {
    type_: u16,
    id: i16,
    direction: u16,
    trigger_button: u16,
    trigger_interval: u16,
    replay_length: u16,
    replay_delay: u16,
    _pad0: u16,
    strong_magnitude: u16,
    weak_magnitude: u16,
    _u_pad: [u8; 28],
}

impl FfEffect {
    fn rumble(strong: u16, weak: u16, length_ms: u16) -> Self {
        Self {
            type_: FF_RUMBLE,
            id: -1,
            direction: 0,
            trigger_button: 0,
            trigger_interval: 0,
            replay_length: length_ms,
            replay_delay: 0,
            _pad0: 0,
            strong_magnitude: strong,
            weak_magnitude: weak,
            _u_pad: [0u8; 28],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RumblePattern {
    /// Crisp double-pulse to identify P1/P2 or find a misplaced controller.
    Ping,
    /// Stronger triple-pulse for locating a controller under cushions.
    Find,
    /// Short gentle haptic tick.
    Pulse,
}

impl RumblePattern {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "find" | "strong" => Self::Find,
            "pulse" | "light" | "short" => Self::Pulse,
            _ => Self::Ping,
        }
    }
}

fn write_ff_play(file: &mut std::fs::File, effect_id: i16, repeat: i32) -> std::io::Result<()> {
    let ev = libc::input_event {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_: EV_FF,
        code: effect_id as u16,
        value: repeat,
    };
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&raw const ev).cast::<u8>(),
            std::mem::size_of::<libc::input_event>(),
        )
    };
    file.write_all(bytes)
}

fn run_rumble_blocking(event_path: &str, name: &str, pattern: RumblePattern) -> ActionResult {
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(event_path)
    {
        Ok(f) => f,
        Err(e) => {
            return ActionResult::err(
                format!("Cannot open {event_path} for rumble ({e}). Ensure your user is in the 'input' group."),
                "permission_denied",
            );
        }
    };

    let (strong, weak, pulses, on_ms, gap_ms) = match pattern {
        RumblePattern::Ping => (0xC000u16, 0xFFFFu16, 2usize, 180u16, 120u64),
        RumblePattern::Find => (0xFFFFu16, 0xFFFFu16, 3usize, 320u16, 160u64),
        RumblePattern::Pulse => (0x6000u16, 0xA000u16, 1usize, 140u16, 0u64),
    };

    let mut effect = FfEffect::rumble(strong, weak, on_ms);
    let fd = file.as_raw_fd();

    // SAFETY: `effect` matches Linux kernel `struct ff_effect` (48 bytes) for EVIOCSFF.
    let rc = unsafe { libc::ioctl(fd, EVIOCSFF as _, &mut effect) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return ActionResult::err(
            format!("Controller '{name}' does not support rumble ({err})."),
            "unsupported_ff",
        );
    }

    let effect_id = effect.id;
    let mut play_err: Option<String> = None;

    for idx in 0..pulses {
        if let Err(e) = write_ff_play(&mut file, effect_id, 1) {
            play_err = Some(e.to_string());
            break;
        }
        std::thread::sleep(Duration::from_millis(u64::from(on_ms) + 25));
        let _ = write_ff_play(&mut file, effect_id, 0);
        if idx + 1 < pulses && gap_ms > 0 {
            std::thread::sleep(Duration::from_millis(gap_ms));
        }
    }

    // Remove uploaded effect cleanly
    unsafe {
        let _ = libc::ioctl(fd, EVIOCRMFF as _, libc::c_int::from(effect_id));
    }

    if let Some(err) = play_err {
        return ActionResult::err(format!("Rumble failed for '{name}': {err}"), "ff_error");
    }

    let label = match pattern {
        RumblePattern::Ping => "Pinged",
        RumblePattern::Find => "Buzzing",
        RumblePattern::Pulse => "Pulsed",
    };
    ActionResult::ok(format!("{label} {name}"))
}

/// Trigger a rumble pattern on a controller's evdev node asynchronously.
pub async fn rumble_controller(
    event_path: String,
    name: String,
    pattern: RumblePattern,
) -> ActionResult {
    match tokio::task::spawn_blocking(move || run_rumble_blocking(&event_path, &name, pattern))
        .await
    {
        Ok(res) => res,
        Err(e) => ActionResult::err(format!("Rumble task failed: {e}"), "internal_error"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ff_effect_abi_layout_matches_linux_x86_64() {
        assert_eq!(std::mem::size_of::<FfEffect>(), 48);
        assert_eq!(std::mem::offset_of!(FfEffect, type_), 0);
        assert_eq!(std::mem::offset_of!(FfEffect, id), 2);
        assert_eq!(std::mem::offset_of!(FfEffect, direction), 4);
        assert_eq!(std::mem::offset_of!(FfEffect, trigger_button), 6);
        assert_eq!(std::mem::offset_of!(FfEffect, replay_length), 10);
        assert_eq!(std::mem::offset_of!(FfEffect, strong_magnitude), 16);
        assert_eq!(std::mem::offset_of!(FfEffect, weak_magnitude), 18);
    }
}
