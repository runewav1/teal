//! Kitty keyboard protocol support.
//!
//! This is a port of `src/terminal/kitty/key.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Zig's `packed struct(u5)` becomes [`Flags`] with five `bool` fields and
//!   explicit bit conversion. Rust has no 5-bit integer, so [`Flags::int`]
//!   returns `u8`.
//! - The Zig stack index is a wrapping `u3`; the index here is a `usize`
//!   reduced modulo the fixed stack length, which produces the same push/pop
//!   eviction behavior without relying on integer overflow.
//! - `Flags.disabled` and `Flags.@"true"` become [`Flags::DISABLED`] and
//!   [`Flags::TRUE`].
//! - `SetMode.@"or"` becomes [`SetMode::Or`].

/// The number of flags in the stack.
const STACK_LEN: usize = 8;

/// Stack for the key flags. This implements the push/pop behavior
/// of the CSI > u and CSI < u sequences. We implement the stack as
/// fixed size to avoid heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagStack {
    flags: [Flags; STACK_LEN],
    idx: usize,
}

impl Default for FlagStack {
    fn default() -> Self {
        Self {
            flags: [Flags::DISABLED; STACK_LEN],
            idx: 0,
        }
    }
}

impl FlagStack {
    /// Return the current stack value
    pub const fn current(&self) -> Flags {
        self.flags[self.idx]
    }

    /// Perform the "set" operation as described in the spec for
    /// the CSI = u sequence.
    pub const fn set(&mut self, mode: SetMode, value: Flags) {
        let current = &mut self.flags[self.idx];
        *current = match mode {
            SetMode::Set => value,
            SetMode::Or => Flags::from_int(current.int() | value.int()),
            SetMode::Not => Flags::from_int(current.int() & !value.int()),
        };
    }

    /// Push a new set of flags onto the stack. If the stack is full
    /// then the oldest entry is evicted.
    pub const fn push(&mut self, flags: Flags) {
        // Wrap around if we're full, which evicts the oldest entry.
        self.idx = (self.idx + 1) % STACK_LEN;
        self.flags[self.idx] = flags;
    }

    /// Pop `n` entries from the stack. This will just wrap around
    /// if `n` is greater than the amount in the stack.
    pub fn pop(&mut self, n: usize) {
        // If n is more than our length then we just reset the stack.
        // This also avoids a DoS vector where a malicious client
        // could send a huge number of pop commands to waste cpu.
        if n >= STACK_LEN {
            self.idx = 0;
            self.flags = [Flags::DISABLED; STACK_LEN];
            return;
        }

        for _ in 0..n {
            self.flags[self.idx] = Flags::DISABLED;
            self.idx = (self.idx + STACK_LEN - 1) % STACK_LEN;
        }
    }
}

/// The possible flags for the Kitty keyboard protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Flags {
    pub disambiguate: bool,
    pub report_events: bool,
    pub report_alternates: bool,
    pub report_all: bool,
    pub report_associated: bool,
}

impl Flags {
    /// Kitty keyboard protocol disabled (all flags off).
    pub const DISABLED: Self = Self {
        disambiguate: false,
        report_events: false,
        report_alternates: false,
        report_all: false,
        report_associated: false,
    };

    /// Sets all modes on.
    pub const TRUE: Self = Self {
        disambiguate: true,
        report_events: true,
        report_alternates: true,
        report_all: true,
        report_associated: true,
    };

    /// The flags as a bit field. Bit order matches the Zig packed struct.
    pub const fn int(self) -> u8 {
        (self.disambiguate as u8)
            | ((self.report_events as u8) << 1)
            | ((self.report_alternates as u8) << 2)
            | ((self.report_all as u8) << 3)
            | ((self.report_associated as u8) << 4)
    }

    /// Build flags from the low five bits of `bits`.
    const fn from_int(bits: u8) -> Self {
        Self {
            disambiguate: bits & 0b00001 != 0,
            report_events: bits & 0b00010 != 0,
            report_alternates: bits & 0b00100 != 0,
            report_all: bits & 0b01000 != 0,
            report_associated: bits & 0b10000 != 0,
        }
    }
}

/// The possible modes for setting the key flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetMode {
    Set,
    Or,
    Not,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_stack_push_pop() {
        let mut stack = FlagStack::default();
        stack.push(Flags {
            disambiguate: true,
            ..Flags::default()
        });
        assert_eq!(
            Flags {
                disambiguate: true,
                ..Flags::default()
            },
            stack.current()
        );

        stack.pop(1);
        assert_eq!(Flags::default(), stack.current());
    }

    #[test]
    fn flag_stack_pop_big_number() {
        let mut stack = FlagStack::default();
        stack.pop(100);
        assert_eq!(Flags::default(), stack.current());
    }

    #[test]
    fn flag_stack_set() {
        let mut stack = FlagStack::default();
        stack.set(
            SetMode::Set,
            Flags {
                disambiguate: true,
                ..Flags::default()
            },
        );
        assert_eq!(
            Flags {
                disambiguate: true,
                ..Flags::default()
            },
            stack.current()
        );

        stack.set(
            SetMode::Or,
            Flags {
                report_events: true,
                ..Flags::default()
            },
        );
        assert_eq!(
            Flags {
                disambiguate: true,
                report_events: true,
                ..Flags::default()
            },
            stack.current()
        );

        stack.set(
            SetMode::Not,
            Flags {
                report_events: true,
                ..Flags::default()
            },
        );
        assert_eq!(
            Flags {
                disambiguate: true,
                ..Flags::default()
            },
            stack.current()
        );
    }
}
