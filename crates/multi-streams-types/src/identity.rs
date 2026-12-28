//! Which file a file is, whatever it is called now.

use std::fmt;

/// The drive a file or folder is on, and its number there. It stays the same through a rename, so
/// it tells a download's own file from another with the same name.
///
/// On FAT and exFAT the number is where the file is listed in its folder. A rename can change it,
/// and Multi Streams then only leaves the file alone. But a file that was deleted can also have its place
/// taken by a new one, which then has its identity: there it is good evidence, not proof.
///
/// Saved as two strings: as numbers in JSON, 64 bits and more would lose digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    volume: u64,
    file: u128,
}

impl FileIdentity {
    pub const fn new(volume: u64, file: u128) -> Self {
        Self { volume, file }
    }

    /// Reads back what [`Self::volume`] and [`Self::file`] gave. `None` if it is anything else.
    pub fn from_saved(volume: &str, file: &str) -> Option<Self> {
        let is_hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !is_hex(volume) || !is_hex(file) {
            return None;
        }
        Some(Self {
            volume: u64::from_str_radix(volume, 16).ok()?,
            file: u128::from_str_radix(file, 16).ok()?,
        })
    }

    pub fn volume(&self) -> String {
        format!("{:016x}", self.volume)
    }

    pub fn file(&self) -> String {
        format!("{:032x}", self.file)
    }

    /// Whether the original app would have saved this file as `dev` and `ino`: JavaScript numbers,
    /// so the last digits of a long id are lost. Good enough beside the right name and size, not
    /// alone.
    pub fn matches_original(&self, dev: f64, ino: f64) -> bool {
        // It knew the short forms only.
        f64::from(self.volume as u32) == dev && self.file as u64 as f64 == ino
    }
}

/// What the saved record of a download of several files says of one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SavedFile {
    /// Nothing was written to it, so a file with its name is somebody else's.
    #[default]
    NotWritten,
    /// Something was, but the record doesn't say which file it is: the original app's don't.
    /// Whatever has its name is taken to be it.
    Written,
    /// It is this file, and no other.
    Known(FileIdentity),
}

impl fmt::Debug for FileIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileIdentity({:x}:{:x})", self.volume, self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_identity_comes_back_and_a_damaged_one_is_none() {
        let largest = FileIdentity::new(u64::MAX, u128::MAX - 1);
        let (volume, file) = (largest.volume(), largest.file());
        assert_eq!(FileIdentity::from_saved(&volume, &file), Some(largest));
        for (volume, file) in [
            ("", "1"),
            ("1", ""),
            ("+1", "1"),
            ("1", "-1"),
            ("x", "1"),
            ("1", "é"),
            ("10000000000000000", "1"),
            ("1", "100000000000000000000000000000000"),
        ] {
            assert_eq!(FileIdentity::from_saved(volume, file), None);
        }
    }

    #[test]
    fn numbers_saved_by_the_original_app_are_recognised() {
        let identity = FileIdentity::new(0x1234_5678_90ab_cdef, 0x001b_0000_0009_8765);
        let dev = f64::from(0x90ab_cdef_u32);
        let ino = 0x001b_0000_0009_8765_u64 as f64;
        assert!(identity.matches_original(dev, ino));
        assert!(!identity.matches_original(dev, ino + 1024.0));
        assert!(!identity.matches_original(dev + 1.0, ino));
        assert!(!identity.matches_original(f64::NAN, ino));
    }
}
