//! Wire-format I/O helpers.
//!
//! This is a port of `src/terminal/snapshot/io.zig`.
//!
//! # Divergence from Ghostty
//!
//! Upstream writes through `std.Io.Writer` and reads through
//! `std.Io.Reader`. This port writes little-endian integers directly to
//! `Vec<u8>` and reads them from a bounds-checked cursor over `&[u8]`.

/// Failure to read a value from the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The input ended before the requested bytes were available.
    EndOfStream,
}

/// Write a little-endian integer.
pub fn write_int<T: LittleEndianInt>(out: &mut Vec<u8>, value: T) {
    out.extend_from_slice(value.to_le_bytes().as_ref());
}

/// A cursor over a byte slice with bounds-checked little-endian reads.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Create a reader over the given bytes.
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// The current byte offset.
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// The number of unread bytes.
    pub const fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// True when every byte has been consumed.
    pub const fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    /// The complete input slice.
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Return the next byte without consuming it.
    pub fn peek_u8(&self) -> Result<u8, Error> {
        self.data.get(self.pos).copied().ok_or(Error::EndOfStream)
    }

    /// Read one byte.
    pub fn read_u8(&mut self) -> Result<u8, Error> {
        let value = self.peek_u8()?;
        self.pos += 1;
        Ok(value)
    }

    /// Read exactly `len` bytes.
    pub fn read_exact(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(len).ok_or(Error::EndOfStream)?;
        let slice = self.data.get(self.pos..end).ok_or(Error::EndOfStream)?;
        self.pos = end;
        Ok(slice)
    }

    /// Discard exactly `len` bytes.
    pub fn discard(&mut self, len: usize) -> Result<(), Error> {
        self.read_exact(len).map(|_| ())
    }

    /// Read a little-endian integer.
    pub fn read_int<T: LittleEndianInt>(&mut self) -> Result<T, Error> {
        let bytes = self.read_exact(std::mem::size_of::<T>())?;
        Ok(T::from_le_bytes(bytes))
    }
}

/// Integers that have a fixed-size little-endian representation.
pub trait LittleEndianInt: Copy {
    fn to_le_bytes(self) -> impl AsRef<[u8]>;
    fn from_le_bytes(bytes: &[u8]) -> Self;
}

macro_rules! impl_le_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl LittleEndianInt for $ty {
                fn to_le_bytes(self) -> impl AsRef<[u8]> {
                    <$ty>::to_le_bytes(self)
                }

                fn from_le_bytes(bytes: &[u8]) -> Self {
                    <$ty>::from_le_bytes(bytes.try_into().expect("integer width"))
                }
            }
        )*
    };
}

impl_le_int!(u16, u32, u64, i32);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_round_trip() {
        let mut encoded = Vec::new();
        write_int(&mut encoded, 0x1234u16);
        write_int(&mut encoded, 0x5678_9abcu32);
        write_int(&mut encoded, -5i32);

        let mut reader = Reader::new(&encoded);
        assert_eq!(0x1234, reader.read_int::<u16>().unwrap());
        assert_eq!(0x5678_9abc, reader.read_int::<u32>().unwrap());
        assert_eq!(-5, reader.read_int::<i32>().unwrap());
        assert!(reader.is_empty());
    }
}
