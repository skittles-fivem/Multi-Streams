//! Names for things, each its own type so one can't be passed for another.

use std::borrow::Borrow;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

/// One download: a UUID, as it also names the download's folder on disk. Being a number rather
/// than text, it can never hold a path separator or `..`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DownloadId(u128);

impl DownloadId {
    /// A version 4 UUID out of 16 random bytes. The caller brings the randomness, so nothing here
    /// depends on the system.
    pub const fn from_random_bytes(bytes: [u8; 16]) -> Self {
        let bits = u128::from_be_bytes(bytes);
        let version = (bits & !(0xf << 76)) | (0x4 << 76);
        Self((version & !(0x3 << 62)) | (0x2 << 62))
    }
}

impl fmt::Display for DownloadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = format!("{:032x}", self.0);
        write!(
            f,
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    }
}

impl fmt::Debug for DownloadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DownloadId({self})")
    }
}

/// Text that isn't a UUID as [`DownloadId`] writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDownloadId;

impl fmt::Display for InvalidDownloadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a download id")
    }
}

impl std::error::Error for InvalidDownloadId {}

impl FromStr for DownloadId {
    type Err = InvalidDownloadId;

    /// Takes only the exact form `Display` writes (lowercase, hyphenated), so that an id and its
    /// folder name always match one to one.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 36 {
            return Err(InvalidDownloadId);
        }
        let mut bits: u128 = 0;
        for (at, byte) in text.bytes().enumerate() {
            let digit = match (at, byte) {
                (8 | 13 | 18 | 23, b'-') => continue,
                (8 | 13 | 18 | 23, _) => return Err(InvalidDownloadId),
                (_, b'0'..=b'9') => byte - b'0',
                (_, b'a'..=b'f') => byte - b'a' + 10,
                _ => return Err(InvalidDownloadId),
            };
            bits = (bits << 4) | u128::from(digit);
        }
        Ok(Self(bits))
    }
}

/// One saved server. A UUID too, and written the same way.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerId(DownloadId);

impl ServerId {
    /// As [`DownloadId::from_random_bytes`].
    pub const fn from_random_bytes(bytes: [u8; 16]) -> Self {
        Self(DownloadId::from_random_bytes(bytes))
    }
}

impl fmt::Display for ServerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for ServerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ServerId({self})")
    }
}

impl FromStr for ServerId {
    type Err = InvalidDownloadId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse().map(Self)
    }
}

/// One network of this computer: on Windows the adapter's alias ("Wi-Fi"), or on Linux
/// `usb:<serial>` for a tethered phone, whose device name changes each time it is plugged in.
///
/// Cheap to clone. Maps keyed by it can be searched with a `&str`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetworkId(Arc<str>);

impl NetworkId {
    pub fn new(id: impl Into<Arc<str>>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for NetworkId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

impl From<String> for NetworkId {
    fn from(id: String) -> Self {
        Self::new(id)
    }
}

impl Borrow<str> for NetworkId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NetworkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for NetworkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NetworkId({:?})", &*self.0)
    }
}

/// One connection fetching for a download (an HTTP stream, a news server connection or a Telegram
/// reader). Unique within its download, and never used again there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(pub u32);

/// One torrent peer connection. Unique within its download, in the order the peers connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerId(pub u64);

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use std::collections::BTreeMap;

    #[test]
    fn a_download_id_is_a_version_4_uuid() {
        assert_eq!(
            DownloadId::from_random_bytes([0; 16]).to_string(),
            "00000000-0000-4000-8000-000000000000"
        );
        assert_eq!(
            DownloadId::from_random_bytes([0xff; 16]).to_string(),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
    }

    #[test]
    fn a_download_id_reads_back_only_as_it_was_written() {
        let text = "0f8fad5b-d9cb-469f-a165-70867728950e";
        assert_eq!(text.parse::<DownloadId>().unwrap().to_string(), text);
        for bad in [
            "",
            "..",
            "0F8FAD5B-D9CB-469F-A165-70867728950E",
            "0f8fad5bd9cb469fa16570867728950e",
            "0f8fad5b-d9cb-469f-a165-70867728950",
            "0f8fad5b-d9cb-469f-a165-70867728950e0",
            "0f8fad5b-d9cb-469f-a165-7086772895/e",
            "0f8fad5b0d9cb-469f-a165-70867728950e",
            "0f8fad5b-d9cb-469f-a165-7086772895é",
        ] {
            assert_eq!(bad.parse::<DownloadId>(), Err(InvalidDownloadId), "{bad}");
        }
    }

    #[test]
    fn any_download_id_survives_being_written_and_read() {
        let mut random = Random(1);
        for _ in 0..2_000 {
            let half = [(); 2].map(|()| u128::from(random.next_u64()));
            let id = DownloadId::from_random_bytes((half[0] << 64 | half[1]).to_be_bytes());
            assert_eq!(id.to_string().parse(), Ok(id));
        }
    }

    #[test]
    fn a_map_of_networks_can_be_searched_by_text() {
        let map = BTreeMap::from([(NetworkId::from("Wi-Fi"), 1)]);
        assert_eq!(map.get("Wi-Fi"), Some(&1));
    }
}
