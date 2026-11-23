use core::fmt::{self, Write as _};
use core::mem::MaybeUninit;
use core::ops::Deref;

/// The spelling of one machine instruction, inline. Formatting never allocates or truncates.
#[derive(Clone)]
pub struct Text {
    bytes: [MaybeUninit<u8>; 256],
    len: u16,
}

impl Text {
    /// Empty output sink for an instruction formatter.
    pub const fn new() -> Self {
        Self {
            bytes: [MaybeUninit::uninit(); 256],
            len: 0,
        }
    }

    /// Borrows the formatted instruction without copying.
    pub fn as_str(&self) -> &str {
        // SAFETY: write_str advances len only after copying a whole UTF-8 string.
        unsafe {
            core::str::from_utf8_unchecked(self.bytes[..usize::from(self.len)].assume_init_ref())
        }
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Write for Text {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let start = usize::from(self.len);
        let slot = self.bytes[start..]
            .get_mut(..value.len())
            .ok_or(fmt::Error)?;
        slot.write_copy_of_slice(value.as_bytes());
        self.len += value.len() as u16;
        Ok(())
    }
}

impl From<&str> for Text {
    fn from(value: &str) -> Self {
        let mut text = Self::new();
        text.write_str(value)
            .expect("instruction text exceeds 256 bytes");
        text
    }
}

impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl<Rhs: AsRef<str> + ?Sized> PartialEq<Rhs> for Text {
    fn eq(&self, other: &Rhs) -> bool {
        self.as_str() == other.as_ref()
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Eq for Text {}
