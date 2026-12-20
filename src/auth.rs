//! 6-digit PIN pairing, 256-bit session token, and rate limiting for UziGamepad WebApp.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const MAX_FAILED_ATTEMPTS: u32 = 5;
const LOCKOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAuth {
    pin: String,
    token: String,
}

#[derive(Debug)]
struct RateLimitState {
    failures: u32,
    locked_until: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PairResult {
    Ok(String),
    InvalidPin,
    LockedOut { retry_after_secs: u64 },
}

pub struct AuthManager {
    path: PathBuf,
    inner: Mutex<(StoredAuth, RateLimitState, Option<SystemTime>)>,
}

impl AuthManager {
    pub fn default_path() -> PathBuf {
        crate::config::config_dir().join("auth.json")
    }

    pub fn load_or_create() -> Result<Self> {
        let path = Self::default_path();
        if path.exists() {
            let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
            if let Ok(raw) = fs::read_to_string(&path)
                && let Ok(stored) = serde_json::from_str::<StoredAuth>(&raw)
                && stored.pin.len() == 6
                && stored.token.len() >= 32
            {
                return Ok(Self {
                    path,
                    inner: Mutex::new((
                        stored,
                        RateLimitState {
                            failures: 0,
                            locked_until: None,
                        },
                        mtime,
                    )),
                });
            }
        }

        let fresh = StoredAuth {
            pin: generate_pin()?,
            token: generate_token()?,
        };
        write_secret_file(&path, &fresh)?;
        let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        Ok(Self {
            path,
            inner: Mutex::new((
                fresh,
                RateLimitState {
                    failures: 0,
                    locked_until: None,
                },
                mtime,
            )),
        })
    }

    fn reload_if_changed_locked(
        &self,
        guard: &mut (StoredAuth, RateLimitState, Option<SystemTime>),
    ) {
        let mtime = fs::metadata(&self.path).ok().and_then(|m| m.modified().ok());
        if mtime.is_some()
            && mtime != guard.2
            && let Ok(raw) = fs::read_to_string(&self.path)
            && let Ok(stored) = serde_json::from_str::<StoredAuth>(&raw)
            && stored.pin.len() == 6
            && stored.token.len() >= 32
        {
            guard.0 = stored;
            guard.1.failures = 0;
            guard.1.locked_until = None;
            guard.2 = mtime;
        }
    }

    pub fn pin(&self) -> String {
        let Ok(mut guard) = self.inner.lock() else {
            return String::new();
        };
        self.reload_if_changed_locked(&mut guard);
        guard.0.pin.clone()
    }

    pub fn verify_token(&self, candidate: &str) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        self.reload_if_changed_locked(&mut guard);
        ct_eq(guard.0.token.as_bytes(), candidate.as_bytes())
    }

    pub fn pair_with_pin(&self, candidate_pin: &str) -> PairResult {
        let mut guard = self.inner.lock().unwrap();
        self.reload_if_changed_locked(&mut guard);
        let now = Instant::now();

        if let Some(until) = guard.1.locked_until {
            if now < until {
                let rem = until.saturating_duration_since(now).as_secs().max(1);
                return PairResult::LockedOut {
                    retry_after_secs: rem,
                };
            }
            guard.1.locked_until = None;
            guard.1.failures = 0;
        }

        let trimmed = candidate_pin.trim();
        if ct_eq(guard.0.pin.as_bytes(), trimmed.as_bytes()) {
            guard.1.failures = 0;
            guard.1.locked_until = None;
            return PairResult::Ok(guard.0.token.clone());
        }

        guard.1.failures += 1;
        if guard.1.failures >= MAX_FAILED_ATTEMPTS {
            guard.1.locked_until = Some(now + Duration::from_secs(LOCKOUT_SECS));
            return PairResult::LockedOut {
                retry_after_secs: LOCKOUT_SECS,
            };
        }
        PairResult::InvalidPin
    }

    /// Rotates both PIN and session token, revoking all previously paired devices.
    pub fn rotate(&self) -> Result<String> {
        let fresh = StoredAuth {
            pin: generate_pin()?,
            token: generate_token()?,
        };
        write_secret_file(&self.path, &fresh)?;
        let mtime = fs::metadata(&self.path).ok().and_then(|m| m.modified().ok());
        let new_pin = fresh.pin.clone();
        let mut guard = self.inner.lock().unwrap();
        guard.0 = fresh;
        guard.1 = RateLimitState {
            failures: 0,
            locked_until: None,
        };
        guard.2 = mtime;
        Ok(new_pin)
    }
}

fn write_secret_file(path: &PathBuf, data: &StoredAuth) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(data)?;
    fs::write(path, json).with_context(|| format!("Failed to write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn generate_pin() -> Result<String> {
    let mut bytes = [0u8; 4];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("CSPRNG error: {e}"))?;
    let val = u32::from_be_bytes(bytes) % 1_000_000;
    Ok(format!("{val:06}"))
}

fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("CSPRNG error: {e}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_rate_limits_and_token_verifies() {
        let auth = AuthManager {
            path: PathBuf::from("/tmp/uzigamepad_auth_test_nonexistent.json"),
            inner: Mutex::new((
                StoredAuth {
                    pin: "123456".into(),
                    token: "abcdef0123456789abcdef0123456789".into(),
                },
                RateLimitState {
                    failures: 0,
                    locked_until: None,
                },
                None,
            )),
        };

        assert!(auth.verify_token("abcdef0123456789abcdef0123456789"));
        assert!(!auth.verify_token("wrong"));

        for _ in 0..4 {
            assert_eq!(auth.pair_with_pin("000000"), PairResult::InvalidPin);
        }
        assert!(matches!(
            auth.pair_with_pin("000000"),
            PairResult::LockedOut { .. }
        ));
        assert!(matches!(
            auth.pair_with_pin("123456"),
            PairResult::LockedOut { .. }
        ));
    }
}
