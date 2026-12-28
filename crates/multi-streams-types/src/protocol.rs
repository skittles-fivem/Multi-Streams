//! What a link speaks. Only web links can be downloaded; the others are named here so that the code which
//! tells links apart has a place for them from the start.

/// Which way a transfer's bytes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Direction {
    #[default]
    Download,
    /// From this computer to a server: see [`upload`](crate::upload).
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Http,
    Https,
    Ftp,
    /// FTP over TLS. `ftps://` is the kind that is encrypted from the first byte.
    Ftps,
    Sftp,
}

impl Protocol {
    /// By the link's scheme, in any case. `None` for anything else, a magnet link or a path too.
    pub fn of(link: &str) -> Option<Self> {
        let (scheme, _) = link.split_once("://")?;
        let known = [
            ("http", Self::Http),
            ("https", Self::Https),
            ("ftp", Self::Ftp),
            ("ftps", Self::Ftps),
            ("sftp", Self::Sftp),
        ];
        known
            .into_iter()
            .find(|(name, _)| scheme.eq_ignore_ascii_case(name))
            .map(|(_, protocol)| protocol)
    }

    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
            Self::Ftp => 21,
            Self::Ftps => 990,
            Self::Sftp => 22,
        }
    }

    /// Whether this version of the app can download from it. Uploads go to plain FTP servers only.
    pub const fn is_built(self) -> bool {
        matches!(self, Self::Http | Self::Https)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_told_by_its_whole_scheme() {
        for (link, protocol) in [
            ("http://a.test/x", Some(Protocol::Http)),
            ("HTTPS://a.test", Some(Protocol::Https)),
            ("ftp://me@a.test/x", Some(Protocol::Ftp)),
            ("ftps://a.test/x", Some(Protocol::Ftps)),
            ("sftp://a.test/x", Some(Protocol::Sftp)),
            ("magnet:?xt=urn:btih:00", None),
            (r"C:\http\a.torrent", None),
            ("httpx://a.test", None),
            ("http:a.test", None),
            ("", None),
        ] {
            assert_eq!(Protocol::of(link), protocol, "{link}");
        }
        assert!(!Protocol::Ftp.is_built());
        assert!(Protocol::Https.is_built());
    }
}
