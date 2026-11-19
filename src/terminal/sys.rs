//! System interface for the terminal package.
//!
//! This provides runtime-swappable hooks for operations that depend on
//! external implementations (image decoding and secure randomness). Each hook
//! is unset by default where this port has no built-in implementation.
//!
//! This is a port of `src/terminal/sys.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty stores the hooks in mutable globals (`pub var`). Rust exposes
//!   thread-safe setters backed by a [`std::sync::Mutex`].
//! - PNG decoding has no built-in implementation in this port (Ghostty uses
//!   Wuffs when built as an application), so [`decode_png`] returns `None`
//!   until an embedder installs a decoder.
//! - Zig passes `std.Io` for the secure-random fallback. Rust uses the small
//!   [`RandomIo`] trait so callers can supply the same kind of source.

use std::sync::Mutex;

/// The result of decoding an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Errors decoding image data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The data is not a valid image.
    InvalidData,
}

/// A PNG decoder installed by an embedder.
pub type DecodePngFn = fn(&[u8]) -> Result<Image, DecodeError>;

static DECODE_PNG: Mutex<Option<DecodePngFn>> = Mutex::new(None);

/// Install or remove the PNG decoder.
pub fn set_decode_png(decoder: Option<DecodePngFn>) {
    *DECODE_PNG.lock().expect("decode_png lock poisoned") = decoder;
}

/// Decode PNG data with the installed decoder.
///
/// Returns `None` if no decoder is installed. In that case PNG decoding is
/// unsupported and the exact semantics are up to callers.
pub fn decode_png(data: &[u8]) -> Option<Result<Image, DecodeError>> {
    let decoder = *DECODE_PNG.lock().expect("decode_png lock poisoned");
    decoder.map(|decode| decode(data))
}

/// An error obtaining secure random bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomSecureError {
    EntropyUnavailable,
}

/// A secure-random override installed by an embedder.
pub type RandomSecureFn = fn(&mut [u8]) -> Result<(), RandomSecureError>;

/// A source of secure random bytes, used when no override is installed.
///
/// This is the Rust equivalent of the `std.Io` parameter in Ghostty.
pub trait RandomIo {
    fn random_secure(&self, buffer: &mut [u8]) -> Result<(), RandomSecureError>;
}

static RANDOM_SECURE: Mutex<Option<RandomSecureFn>> = Mutex::new(None);

/// Install or remove the secure-random override.
///
/// When set, the override is used on every target and the [`RandomIo`] is
/// never consulted. It must be a real CSPRNG: this is used for secrets, and
/// an error makes the operation that needed entropy fail rather than falling
/// back to weaker randomness.
pub fn set_random_secure(random: Option<RandomSecureFn>) {
    *RANDOM_SECURE.lock().expect("random_secure lock poisoned") = random;
}

/// Fill `buffer` from the installed override, or from `io` otherwise.
pub fn random_secure(io: &impl RandomIo, buffer: &mut [u8]) -> Result<(), RandomSecureError> {
    let random = *RANDOM_SECURE.lock().expect("random_secure lock poisoned");
    match random {
        Some(random) => random(buffer),
        None => io.random_secure(buffer),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestIo {
        fail: bool,
    }

    impl RandomIo for TestIo {
        fn random_secure(&self, buffer: &mut [u8]) -> Result<(), RandomSecureError> {
            if self.fail {
                return Err(RandomSecureError::EntropyUnavailable);
            }
            buffer.fill(0xCD);
            Ok(())
        }
    }

    fn fill_ab(buffer: &mut [u8]) -> Result<(), RandomSecureError> {
        buffer.fill(0xAB);
        Ok(())
    }

    fn fail(_: &mut [u8]) -> Result<(), RandomSecureError> {
        Err(RandomSecureError::EntropyUnavailable)
    }

    #[test]
    fn random_secure_prefers_the_override_over_the_io() {
        let failing = TestIo { fail: true };

        // Without an override, a failing Io fails.
        let mut buf = [0u8; 8];
        assert_eq!(
            Err(RandomSecureError::EntropyUnavailable),
            random_secure(&failing, &mut buf)
        );

        // With an override, the Io is never consulted.
        set_random_secure(Some(fill_ab));
        random_secure(&failing, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0xAB));

        // An override failure surfaces as the Io's error.
        set_random_secure(Some(fail));
        assert_eq!(
            Err(RandomSecureError::EntropyUnavailable),
            random_secure(&TestIo { fail: false }, &mut buf)
        );

        set_random_secure(None);
    }
}
