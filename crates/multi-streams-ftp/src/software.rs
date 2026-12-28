//! Which program answers, and what is known of its ways.
//!
//! Those of ftpsrv v0.23 and etaHEN 2.5B were read from their source, and are imitated by
//! multi-streams-testkit's servers (08, 2; `tools/ps5-upload`).

use multi_streams_types::remote::{Greeting, RemotePath, ServerSoftware};

/// Offsets up to here fit the smallest number any server keeps them in.
pub(crate) const FITS_31_BITS: u64 = (1 << 31) - 1;

/// What a session knows of its server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Traits {
    pub software: ServerSoftware,
    /// It deletes an unfinished file if it was begun with `REST` and `STOR` and its process ends.
    pub is_pure_ftpd: bool,
    /// Sizes and contents are those of the files as they are stored. Off if ftpsrv's switch for
    /// unpacking programs didn't say so: then nothing it says of a file proves anything.
    pub is_plain: bool,
    pub has_mlst: bool,
    pub has_mlsd: bool,
}

pub(crate) fn greeting(text: &str) -> Greeting {
    let first = text.lines().next().unwrap_or_default();
    if text.contains("ftpsrv.elf") {
        let after = |mark: &str| text.split_once(mark).map(|(_, rest)| rest);
        let pid = after("running on pid ").map(|rest| {
            let end = rest.find(|c: char| !c.is_ascii_digit());
            &rest[..end.unwrap_or(rest.len())]
        });
        let version = after("Version: ").and_then(|rest| rest.split_whitespace().next());
        return Greeting {
            // Only the copy in etaHEN has the time it was built on the first line.
            software: match first.contains("compiled at") {
                true => ServerSoftware::EtaHenOldFtpsrv,
                false => ServerSoftware::Ftpsrv,
            },
            version: version.map(shortened),
            pid: pid.and_then(|pid| pid.parse().ok()),
        };
    }
    if text.contains("FTP server") && text.contains("by LM") {
        let version = text
            .split_once("FTP server ")
            .and_then(|(_, rest)| rest.split_whitespace().next());
        return Greeting {
            software: ServerSoftware::EtaHen,
            version: version.map(shortened),
            pid: None,
        };
    }
    // Its first line stands for the version, so that another program there is noticed. Without the
    // time of day, which some put there.
    let words = first.split_whitespace().filter(|word| !word.contains(':'));
    let first = words.collect::<Vec<_>>().join(" ");
    Greeting {
        software: ServerSoftware::Unknown,
        version: Some(shortened(&first)).filter(|line| !line.is_empty()),
        pid: None,
    }
}

fn shortened(text: &str) -> String {
    let clean = text.chars().filter(|c| !c.is_control());
    let short: String = clean.take(100).collect();
    short.trim().to_owned()
}

impl Traits {
    pub fn new(greeting: &Greeting, text: &str) -> Self {
        Self {
            software: greeting.software.clone(),
            is_pure_ftpd: text.contains("Pure-FTPd"),
            is_plain: true,
            has_mlst: false,
            has_mlsd: false,
        }
    }

    /// One of a PS5's, whose source was read.
    pub fn is_known(&self) -> bool {
        self.software != ServerSoftware::Unknown
    }

    /// ftpsrv, the old copy in etaHEN too. When its `STOR` ends, however and whenever that is, it
    /// cuts the file to where that `STOR` had got to.
    pub fn is_ftpsrv(&self) -> bool {
        use ServerSoftware::*;
        matches!(self.software, Ftpsrv | EtaHenOldFtpsrv)
    }

    pub fn is_etahen(&self) -> bool {
        self.software == ServerSoftware::EtaHen
    }

    /// The nearest place at or before `offset` where `REST` works.
    ///
    /// etaHEN puts the new position into a number of 32 bits and takes a negative one for an error.
    /// So it fails from 2 to 4 GiB, from 6 to 8, and so on.
    pub fn usable_offset(&self, offset: u64) -> u64 {
        const BIT: u64 = FITS_31_BITS + 1;
        if self.is_etahen() && offset & BIT != 0 {
            (offset & !(BIT | FITS_31_BITS)) | FITS_31_BITS
        } else {
            offset
        }
    }

    /// etaHEN sends these run through the console's own decryption, which may refuse them too.
    pub fn is_unreadable(&self, path: &RemotePath) -> bool {
        let path = path.to_string();
        self.is_etahen() && (path.contains(".ps.bundle") || path.contains(".jsbundle"))
    }

    /// The longest path in bytes. Those of a PS5 have room for 1024, and it isn't sure that they
    /// refuse a longer one rather than cut it short.
    pub fn longest_path(&self) -> usize {
        if self.is_known() { 1000 } else { 4000 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn traits(text: &str) -> Traits {
        Traits::new(&greeting(text), text)
    }

    #[test]
    fn a_server_is_known_by_its_greeting() {
        let known = |text: &str| {
            let greeting = greeting(text);
            (greeting.software, greeting.version, greeting.pid)
        };
        let ftpsrv = "Welcome to ftpsrv.elf running on pid 81\nVersion: v0.23 (built Jan)\nReady";
        let version = Some("v0.23".into());
        assert_eq!(known(ftpsrv), (ServerSoftware::Ftpsrv, version, Some(81)));
        let etahen = "FTP server 1.0A for PS5 by LM.";
        let version = Some("1.0A".into());
        assert_eq!(known(etahen), (ServerSoftware::EtaHen, version, None));
        let old = "Welcome to ftpsrv.elf running on pid 5, compiled at Jan 1\nReady";
        let old_kind = ServerSoftware::EtaHenOldFtpsrv;
        assert_eq!(known(old), (old_kind, None, Some(5)));
        let other = "(vsFTPd 3.0.5)\nsecond";
        let version = Some("(vsFTPd 3.0.5)".into());
        assert_eq!(known(other), (ServerSoftware::Unknown, version, None));
        assert_eq!(
            greeting("Ready at 12:03:04 now").version,
            Some("Ready at now".into())
        );
        assert_eq!(known(""), (ServerSoftware::Unknown, None, None));
        // Too large a number is no pid.
        let odd = "ftpsrv.elf running on pid 99999999999";
        assert_eq!(greeting(odd).pid, None);
        assert!(traits("--- Welcome to Pure-FTPd [TLS] ---").is_pure_ftpd);
    }

    #[test]
    fn etahens_offsets_that_look_negative_are_avoided() {
        const GIB: u64 = 1 << 30;
        let etahen = traits("FTP server 1.0A for PS5 by LM.");
        let usable = |offset| etahen.usable_offset(offset);
        for same in [0, 1, 2 * GIB - 1, 4 * GIB, 5 * GIB, 6 * GIB - 1, 8 * GIB] {
            assert_eq!(usable(same), same);
        }
        for offset in [2 * GIB, 3 * GIB, 4 * GIB - 1] {
            assert_eq!(usable(offset), 2 * GIB - 1);
        }
        for offset in [6 * GIB, 7 * GIB + 5] {
            assert_eq!(usable(offset), 6 * GIB - 1);
        }
        assert_eq!(traits("ftpsrv.elf").usable_offset(3 * GIB), 3 * GIB);
    }
}
