//! Kitty clipboard protocol (OSC 5522) session password grants:
//! requests carrying a granted password skip the permission prompt, and
//! paste events mint one-time passwords.
//!
//! This is a port of `src/terminal/kitty/clipboard_grants.zig`.
//!
//! # Divergence from Ghostty
//!
//! - [`Grants`] owns its password strings; allocator parameters and
//!   `deinit` are replaced by [`Drop`].
//! - `Grants.use` is named [`Grants::use_grant`] because `use` is a Rust
//!   keyword.
//! - [`generate_otp`] takes a [`RandomIo`] instead of `std.Io`, matching
//!   [`crate::terminal::sys`].
//! - The tests use a small deterministic [`RandomIo`] implementation because
//!   this port has no `std.Io`; entropy direction and consumption behavior
//!   are unchanged.

use crate::terminal::sys::{self, RandomIo, RandomSecureError};

use super::clipboard_command::MAX_PW_LEN;

/// The length of a one-time password generated for paste events.
pub const OTP_LEN: usize = 22;

/// The one-time password alphabet. This matches kitty (alphanumeric
/// without easily-confused characters), but the spec doesn't demand
/// this.
pub const OTP_ALPHABET: &[u8] = b"23456789abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ";

/// Serializes tests that install a process-wide secure-random override.
#[cfg(test)]
static TEST_OVERRIDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Session password grants, used to skip permission prompts for
/// requests carrying a known pw. Callers can choose to scope these
/// however they want, e.g. Kitty does it per window and the spec
/// doesn't demand anything.
#[derive(Debug, Default)]
pub struct Grants {
    entries: Vec<Entry>,
}

const MAX_ENTRIES: usize = 32;

/// The direction a grant applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Read,
    Write,
}

#[derive(Debug)]
struct Entry {
    /// Owned by the grant store.
    pw: Vec<u8>,
    read: bool,
    write: bool,
    one_time: bool,
}

impl Grants {
    /// Create an empty grant store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a grant for `pw`. An existing grant for the same password
    /// gains the new direction.
    pub fn grant(&mut self, pw: &[u8], dir: Direction, one_time: bool) {
        if pw.is_empty() || pw.len() > MAX_PW_LEN {
            return;
        }

        let idx = if let Some(idx) = self.find_index(pw) {
            let entry = &mut self.entries[idx];
            entry.one_time = entry.one_time && one_time;
            idx
        } else {
            // Evict the oldest grant once full.
            if self.entries.len() >= MAX_ENTRIES {
                self.entries.remove(0);
            }

            self.entries.push(Entry {
                pw: pw.to_vec(),
                read: false,
                write: false,
                one_time,
            });
            self.entries.len() - 1
        };

        let entry = &mut self.entries[idx];
        match dir {
            Direction::Read => entry.read = true,
            Direction::Write => entry.write = true,
        }
    }

    /// Check whether `pw` grants the given direction. A one-time grant is
    /// consumed by this check even when the direction doesn't match,
    /// matching kitty's pop-on-check behavior.
    pub fn use_grant(&mut self, pw: &[u8], dir: Direction) -> bool {
        if pw.is_empty() {
            return false;
        }
        let Some(idx) = self.find_index(pw) else {
            return false;
        };

        let entry = &self.entries[idx];
        let allowed = match dir {
            Direction::Read => entry.read,
            Direction::Write => entry.write,
        };
        if entry.one_time {
            self.entries.swap_remove(idx);
        }
        allowed
    }

    fn find_index(&self, pw: &[u8]) -> Option<usize> {
        self.entries.iter().position(|entry| entry.pw == pw)
    }
}

/// Generate a one-time password for a paste event.
///
/// The password is a secret: a program that learns it can read the
/// clipboard without a prompt. Entropy comes from the `sys` secure-random
/// override if set, otherwise from the [`RandomIo`] passed in.
pub fn generate_otp(io: &impl RandomIo) -> Result<[u8; OTP_LEN], RandomSecureError> {
    let mut result = [0u8; OTP_LEN];
    let mut len = 0;
    while len < result.len() {
        let mut raw = [0u8; 2 * OTP_LEN];
        sys::random_secure(io, &mut raw)?;
        let limit = (u8::MAX as usize + 1) / OTP_ALPHABET.len() * OTP_ALPHABET.len();
        for byte in raw {
            if byte as usize >= limit {
                continue;
            }
            result[len] = OTP_ALPHABET[byte as usize % OTP_ALPHABET.len()];
            len += 1;
            if len == result.len() {
                break;
            }
        }
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU8, Ordering};

    use super::*;

    #[test]
    fn grants_basic_grant_and_use() {
        let mut grants = Grants::new();
        assert!(!grants.use_grant(b"pw1", Direction::Read));

        grants.grant(b"pw1", Direction::Read, false);
        assert!(grants.use_grant(b"pw1", Direction::Read));
        // Persistent grants survive use.
        assert!(grants.use_grant(b"pw1", Direction::Read));
        assert!(!grants.use_grant(b"pw1", Direction::Write));
    }

    #[test]
    fn grants_one_time_consumed_on_check() {
        let mut grants = Grants::new();
        grants.grant(b"otp", Direction::Read, true);
        assert!(grants.use_grant(b"otp", Direction::Read));
        assert!(!grants.use_grant(b"otp", Direction::Read));
    }

    #[test]
    fn grants_one_time_consumed_even_on_direction_mismatch() {
        let mut grants = Grants::new();
        grants.grant(b"otp", Direction::Read, true);
        assert!(!grants.use_grant(b"otp", Direction::Write));
        assert!(!grants.use_grant(b"otp", Direction::Read));
    }

    #[test]
    fn grants_directions_are_independent() {
        let mut grants = Grants::new();
        grants.grant(b"pw", Direction::Read, false);
        grants.grant(b"pw", Direction::Write, false);
        assert!(grants.use_grant(b"pw", Direction::Read));
        assert!(grants.use_grant(b"pw", Direction::Write));
    }

    #[test]
    fn grants_capacity_evicts_the_oldest() {
        let mut grants = Grants::new();

        for i in 0..MAX_ENTRIES + 1 {
            grants.grant(format!("pw{i}").as_bytes(), Direction::Read, false);
        }

        // The oldest grant was evicted; the newest survives.
        assert!(!grants.use_grant(b"pw0", Direction::Read));
        let newest = format!("pw{MAX_ENTRIES}");
        assert!(grants.use_grant(newest.as_bytes(), Direction::Read));
    }

    struct CountingIo {
        counter: Cell<u8>,
    }

    impl CountingIo {
        fn new() -> Self {
            Self {
                counter: Cell::new(0),
            }
        }
    }

    impl RandomIo for CountingIo {
        fn random_secure(&self, buffer: &mut [u8]) -> Result<(), RandomSecureError> {
            for byte in buffer {
                *byte = self.counter.get();
                self.counter.set(self.counter.get().wrapping_add(1));
            }
            Ok(())
        }
    }

    struct FailingIo;

    impl RandomIo for FailingIo {
        fn random_secure(&self, _: &mut [u8]) -> Result<(), RandomSecureError> {
            Err(RandomSecureError::EntropyUnavailable)
        }
    }

    #[test]
    fn generate_otp_length_and_alphabet_with_a_real_io() {
        // This port has no `std.Io`; a deterministic source stands in for a
        // real one. It still advances between calls, so a repeat would mean
        // the generator consumed no entropy.
        let io = CountingIo::new();
        let otp = generate_otp(&io).unwrap();
        assert_eq!(OTP_LEN, otp.len());
        for c in otp {
            assert!(OTP_ALPHABET.contains(&c));
        }

        // Two passwords don't collide (a repeat would mean no entropy).
        let other = generate_otp(&io).unwrap();
        assert_ne!(otp, other);
    }

    #[test]
    fn generate_otp_no_entropy_is_an_error_never_a_weak_password() {
        assert_eq!(
            Err(RandomSecureError::EntropyUnavailable),
            generate_otp(&FailingIo)
        );
    }

    static OVERRIDE_COUNTER: AtomicU8 = AtomicU8::new(0);

    fn fill_override(buffer: &mut [u8]) -> Result<(), RandomSecureError> {
        for byte in buffer {
            *byte = OVERRIDE_COUNTER.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    #[test]
    fn generate_otp_sys_override_supplies_entropy_without_an_io_source() {
        // Other tests in this crate install the same process-wide override,
        // so hold the test lock and retry if a concurrent writer replaced it
        // with a failing source between our set and use.
        let _guard = TEST_OVERRIDE_LOCK.lock().unwrap();
        let mut otp = None;
        for _ in 0..100 {
            sys::set_random_secure(Some(fill_override));
            match generate_otp(&FailingIo) {
                Ok(value) => {
                    otp = Some(value);
                    break;
                }
                Err(_) => continue,
            }
        }
        sys::set_random_secure(None);

        let otp = otp.expect("override never supplied entropy");
        for c in otp {
            assert!(OTP_ALPHABET.contains(&c));
        }
    }
}
