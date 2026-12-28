//! Servers that files are sent to, and what is on them. Plain data and the rules for names.
//!
//! What a server says about its names is not to be trusted, so a name or path that could lead
//! elsewhere or break a command in two can't be put in a [`RemoteName`] or [`RemotePath`] at all.

use std::borrow::Cow;
use std::fmt;

use crate::error::{Error, ErrorKind};
use crate::ids::{NetworkId, ServerId};
use crate::protocol::Protocol;
use crate::settings::PasswordChange;
use crate::state::{Secret, UnixMillis};

/// The most entries one listing, or one folder that is uploaded, may have.
pub const MOST_ENTRIES: usize = 100_000;
/// The most folders one inside the other.
pub const MOST_DEPTH: usize = 64;
/// What nearly every file system takes for a name, in bytes.
pub const LONGEST_NAME: usize = 255;

// --- names --------------------------------------------------------------------------------------

/// The name of one file or folder on a server, exactly as the server has it: bytes, as not every
/// server speaks UTF-8.
///
/// Never empty, `.` or `..`, and never with a `/`, `\`, CR, LF or NUL in it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteName(Vec<u8>);

impl RemoteName {
    /// `None` for one that no command may hold. Never changed quietly into another.
    pub fn new(name: impl Into<Vec<u8>>) -> Option<Self> {
        let name = name.into();
        let is_bad = |byte: &u8| matches!(byte, b'/' | b'\\' | b'\r' | b'\n' | 0);
        let is_fine = !matches!(&name[..], b"" | b"." | b"..") && !name.iter().any(is_bad);
        is_fine.then_some(Self(name))
    }

    /// For sending. Doubling a 0xFF, as Telnet wants, is up to whoever writes the command.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// For showing.
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }

    /// The name it has on the server until it is finished: `.NAME.<tag>.multi-part`, with NAME
    /// shortened if need be. `tag` is 8 random letters or digits.
    pub fn partial(&self, tag: &str) -> Option<Self> {
        let is_plain = tag.len() == 8 && tag.bytes().all(|byte| byte.is_ascii_alphanumeric());
        if !is_plain {
            return None;
        }
        let room = LONGEST_NAME - ".".len() - ".".len() - tag.len() - PARTIAL_END.len();
        let mut keep = self.0.len().min(room);
        // Not in the middle of a letter.
        while keep > 0 && self.0.get(keep).is_some_and(|byte| byte & 0xc0 == 0x80) {
            keep -= 1;
        }
        let name = [
            b".",
            &self.0[..keep],
            b".",
            tag.as_bytes(),
            PARTIAL_END.as_bytes(),
        ];
        Self::new(name.concat())
    }

    /// Whether it looks like one [`Self::partial`] makes. The one kind of file Multi Streams may delete
    /// without being told to.
    pub fn is_partial(&self) -> bool {
        self.0.starts_with(b".") && self.0.ends_with(PARTIAL_END.as_bytes())
    }

    /// The next name to try for "keep both": `a (1).pkg` for `a.pkg`.
    pub fn numbered(&self, number: u32) -> Self {
        let dot = self.0.iter().rposition(|byte| *byte == b'.');
        let (stem, end) = self
            .0
            .split_at(dot.filter(|at| *at > 0).unwrap_or(self.0.len()));
        Self([stem, format!(" ({number})").as_bytes(), end].concat())
    }
}

const PARTIAL_END: &str = ".multi-part";

impl fmt::Display for RemoteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

impl fmt::Debug for RemoteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.text())
    }
}

/// A file or folder on a server, from its root. The root itself has no parts.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RemotePath(Vec<RemoteName>);

impl RemotePath {
    pub const ROOT: Self = Self(Vec::new());

    /// `/data/x`, as the user types it or a server names it. Empty parts are left out. An error to
    /// show for `..`, a `\` or anything else a [`RemoteName`] can't be, and for one that is too deep.
    pub fn parse(path: impl AsRef<[u8]>) -> Result<Self, Error> {
        let parts = path.as_ref().split(|byte| *byte == b'/');
        let parts = parts.filter(|part| !part.is_empty() && *part != b".");
        let parts: Option<Vec<_>> = parts.map(RemoteName::new).collect();
        parts
            .filter(|parts| parts.len() <= MOST_DEPTH)
            .map(Self)
            .ok_or_else(|| {
                let text =
                    "That isn’t a folder Multi Streams can use. Write it like this: /data/files";
                Error::new(ErrorKind::InvalidRequest, text)
            })
    }

    /// What is called `name` in it.
    pub fn join(&self, name: RemoteName) -> Self {
        let mut parts = self.0.clone();
        parts.push(name);
        Self(parts)
    }

    /// `None` for the root.
    pub fn parent(&self) -> Option<Self> {
        let (_, parents) = self.0.split_last()?;
        Some(Self(parents.to_vec()))
    }

    /// Its last part. `None` for the root.
    pub fn name(&self) -> Option<&RemoteName> {
        self.0.last()
    }

    pub fn parts(&self) -> &[RemoteName] {
        &self.0
    }

    /// `/data/x`; `/` for the root.
    pub fn to_bytes(&self) -> Vec<u8> {
        if self.0.is_empty() {
            return b"/".to_vec();
        }
        let parts = self.0.iter();
        parts
            .flat_map(|part| [b"/", part.as_bytes()].concat())
            .collect()
    }
}

impl fmt::Display for RemotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.to_bytes()))
    }
}

impl fmt::Debug for RemotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_string())
    }
}

// --- servers ------------------------------------------------------------------------------------

/// Whether what goes to a server can be read on the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Protection {
    /// Anyone on the network can read it, and the login. The only one built.
    #[default]
    None,
    /// Encrypted. Not built yet: refused, never taken for [`Self::None`].
    Tls,
}

/// Where a server is, and as whom it is used. A password belongs to exactly one of these: see
/// [`Self::is_same_login`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ServerAddress {
    pub protocol: Protocol,
    pub protection: Protection,
    /// A name or an address, an IPv6 one without its brackets.
    pub host: String,
    pub port: u16,
    /// Empty for a server that asks for none, as those of a PS5.
    pub user: String,
}

impl ServerAddress {
    /// Plain FTP, without a user.
    pub fn ftp(host: impl Into<String>, port: u16) -> Self {
        Self {
            protocol: Protocol::Ftp,
            protection: Protection::None,
            host: host.into(),
            port,
            user: String::new(),
        }
    }

    /// Whether a password saved for the one may be sent to the other. Anything that differs, and it
    /// has to be typed again.
    pub fn is_same_login(&self, other: &Self) -> bool {
        self.host.eq_ignore_ascii_case(&other.host)
            && (self.protocol, self.protection, self.port, &self.user)
                == (other.protocol, other.protection, other.port, &other.user)
    }

    /// A link to what is at `path`, without the user or a password.
    pub fn link(&self, path: &RemotePath) -> String {
        let scheme = match self.protocol {
            Protocol::Http => "http",
            Protocol::Https => "https",
            Protocol::Ftp => "ftp",
            Protocol::Ftps => "ftps",
            Protocol::Sftp => "sftp",
        };
        let mut link = match self.host.contains(':') {
            true => format!("{scheme}://[{}]", self.host),
            false => format!("{scheme}://{}", self.host),
        };
        if self.port != self.protocol.default_port() {
            link.push_str(&format!(":{}", self.port));
        }
        for byte in path.to_bytes() {
            match byte {
                b'/' | b'-' | b'.' | b'_' | b'~' => link.push(byte.into()),
                _ if byte.is_ascii_alphanumeric() => link.push(byte.into()),
                _ => link.push_str(&format!("%{byte:02X}")),
            }
        }
        link
    }
}

/// Without the user.
impl fmt::Debug for ServerAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            protocol,
            protection,
            host,
            port,
            user: _,
        } = self;
        f.debug_struct("ServerAddress")
            .field("protocol", protocol)
            .field("protection", protection)
            .field("host", host)
            .field("port", port)
            .finish_non_exhaustive()
    }
}

/// What a server is given to let someone in. The user is in its [`ServerAddress`].
///
/// It is held in memory by the engine and what talks to the server, and by nothing that is
/// published, logged or put in an upload's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerLogin {
    pub address: ServerAddress,
    pub password: Option<Secret>,
}

/// Which program answers, as far as its greeting and its answers tell.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ServerSoftware {
    /// ftpsrv, most often on port 2121.
    Ftpsrv,
    /// The server in etaHEN, most often on port 1337.
    EtaHen,
    /// The older ftpsrv that some versions of etaHEN start.
    EtaHenOldFtpsrv,
    #[default]
    Unknown,
}

/// What a server said of itself as it was connected to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Greeting {
    pub software: ServerSoftware,
    pub version: Option<String>,
    /// The number of its process. Another one proves that it was started again; the same one proves
    /// nothing.
    pub pid: Option<u32>,
}

/// Whether a server lets an upload go on where it stopped. Forgotten when its greeting changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ResumeSupport {
    #[default]
    Unknown,
    Proven,
    /// Said before an upload starts: if the connection is lost, the file starts again, and only
    /// after the user said so.
    Refused,
}

/// A server the user saved, as the engine and the store have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedServer {
    pub id: ServerId,
    pub name: String,
    pub login: ServerLogin,
    pub start_folder: RemotePath,
    pub files_at_once: FilesAtOnce,
    pub greeting: Option<Greeting>,
    pub resume: ResumeSupport,
}

impl SavedServer {
    pub fn view(&self) -> ServerView {
        ServerView {
            id: self.id,
            name: self.name.clone(),
            address: self.login.address.clone(),
            has_password: self.login.password.is_some(),
            start_folder: self.start_folder.clone(),
            files_at_once: self.files_at_once,
            greeting: self.greeting.clone(),
            resume: self.resume,
        }
    }
}

/// The same, as the window has it: without the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerView {
    pub id: ServerId,
    pub name: String,
    pub address: ServerAddress,
    pub has_password: bool,
    pub start_folder: RemotePath,
    pub files_at_once: FilesAtOnce,
    pub greeting: Option<Greeting>,
    pub resume: ResumeSupport,
}

/// What the user filled in for a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDraft {
    pub name: String,
    pub address: ServerAddress,
    /// `None` keeps the one there is, but only if the address is still the
    /// [same login](ServerAddress::is_same_login). Otherwise it is dropped.
    pub password: Option<PasswordChange>,
    pub start_folder: RemotePath,
    pub files_at_once: FilesAtOnce,
}

/// How many files of a folder are sent at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FilesAtOnce {
    /// [`Self::AUTO`] of them.
    #[default]
    Auto,
    Fixed(std::num::NonZeroU8),
}

impl FilesAtOnce {
    pub const AUTO: u8 = 3;
    /// What can be picked, beside Auto.
    pub const PICKS: [u8; 5] = [1, 2, 4, 8, 16];

    /// `None` for one that isn't among [`Self::PICKS`].
    pub fn fixed(count: u8) -> Option<Self> {
        let count = Some(count).filter(|count| Self::PICKS.contains(count))?;
        std::num::NonZeroU8::new(count).map(Self::Fixed)
    }

    pub const fn count(self) -> u8 {
        match self {
            Self::Auto => Self::AUTO,
            Self::Fixed(count) => count.get(),
        }
    }
}

// --- what is there ------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Folder,
    /// A link or a device. Shown, but not gone into.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: RemoteName,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub modified: Option<UnixMillis>,
}

/// What is in a folder on a server.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub folder: RemotePath,
    /// As the server gave them.
    pub entries: Vec<RemoteEntry>,
    /// Lines left out: a name that can't be a [`RemoteName`], or a line that makes no sense.
    pub skipped: u32,
    /// There was more than [`MOST_ENTRIES`]. So a name that isn't in it may be there all the same.
    pub is_cut: bool,
}

/// Which server, over which network. `None` for the first of the visible ones that gets there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerPlace {
    pub server: ServerId,
    pub folder: RemotePath,
    pub network: Option<NetworkId>,
}

/// What testing a server found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerTest {
    pub greeting: Greeting,
    /// Nobody on the way can read what is sent.
    pub is_encrypted: bool,
    /// Anyone who can reach it gets in, as with the servers of a PS5.
    pub is_open: bool,
    /// Only once a small file of our own was sent in two parts and read back, which the user is
    /// asked about first.
    pub resume: ResumeSupport,
    pub network: NetworkId,
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    fn name(text: &str) -> RemoteName {
        RemoteName::new(text).unwrap()
    }

    #[test]
    fn a_name_that_leads_elsewhere_or_splits_a_command_cannot_be_made() {
        for bad in ["", ".", "..", "a/b", r"a\b", "a\rb", "a\nDELE b", "a\0"] {
            assert_eq!(RemoteName::new(bad), None, "{bad:?}");
        }
        for good in ["a", "...", ".a", " a ", "ä (1).pkg", "a\tb"] {
            assert_eq!(name(good).as_bytes(), good.as_bytes());
        }
        // Not UTF-8, and still sent back as it came.
        let odd = RemoteName::new([b'a', 0xff, 0xe4]).unwrap();
        assert_eq!(odd.as_bytes(), [b'a', 0xff, 0xe4]);
    }

    #[test]
    fn random_paths_come_back_as_they_were_or_are_refused() {
        let mut random = Random(1);
        for _ in 0..20_000 {
            let length = random.below(12);
            let bytes: Vec<u8> = (0..length)
                .map(|_| random.one_of(b"/.\\a\r\n\0\xff b"))
                .collect();
            let Ok(path) = RemotePath::parse(&bytes) else {
                continue;
            };
            let sent = path.to_bytes();
            assert!(sent.starts_with(b"/"));
            assert!(!sent.iter().any(|byte| b"\\\r\n\0".contains(byte)));
            assert!(!sent.windows(2).any(|two| two == b"//"));
            assert!(path.parts().iter().all(|part| part.as_bytes() != b".."));
            assert_eq!(RemotePath::parse(&sent), Ok(path));
        }
    }

    #[test]
    fn a_path_is_taken_apart_and_put_together() {
        let path = RemotePath::parse("data//x/./").unwrap();
        assert_eq!(path.to_string(), "/data/x");
        assert_eq!(path.name(), Some(&name("x")));
        assert_eq!(path.parent().unwrap().join(name("x")), path);
        assert_eq!(RemotePath::parse("/").unwrap(), RemotePath::ROOT);
        assert_eq!(RemotePath::ROOT.to_string(), "/");
        assert_eq!(RemotePath::ROOT.parent(), None);
        assert!(RemotePath::parse("/a/../b").is_err());
        assert!(RemotePath::parse("/a".repeat(MOST_DEPTH)).is_ok());
        assert!(RemotePath::parse("/a".repeat(MOST_DEPTH + 1)).is_err());
    }

    #[test]
    fn a_partial_name_fits_and_is_known_again() {
        let partial = name("a.pkg").partial("4k2q9x7b").unwrap();
        assert_eq!(partial.text(), ".a.pkg.4k2q9x7b.multi-part");
        assert!(partial.is_partial());
        assert!(!name("a.pkg").is_partial());
        assert!(!name("multi-streams-part").is_partial());
        // A letter of two bytes isn't cut in half, wherever the end falls.
        for extra in ["", "a"] {
            let long = name(&format!("{extra}{}", "ä".repeat(200)));
            let partial = long.partial("4k2q9x7b").unwrap();
            assert!(partial.as_bytes().len() <= LONGEST_NAME);
            assert!(partial.as_bytes().len() >= LONGEST_NAME - 1);
            assert!(std::str::from_utf8(partial.as_bytes()).is_ok());
        }
        for bad in ["", "short", "4k2q9x7bb", "4k2q9/7b"] {
            assert_eq!(name("a").partial(bad), None);
        }
    }

    #[test]
    fn keep_both_numbers_the_name_before_its_ending() {
        for (from, to) in [
            ("a.pkg", "a (2).pkg"),
            ("a", "a (2)"),
            (".hidden", ".hidden (2)"),
            ("a.b.c", "a.b (2).c"),
        ] {
            assert_eq!(name(from).numbered(2), name(to));
        }
    }

    #[test]
    fn a_password_goes_only_where_it_was_saved_for() {
        let mut saved = ServerAddress::ftp("Console", 2121);
        saved.user = "me".into();
        let mut other = saved.clone();
        other.host = "console".into();
        assert!(saved.is_same_login(&other));
        let changes: [fn(&mut ServerAddress); 5] = [
            |a| a.host = "console2".into(),
            |a| a.port = 1337,
            |a| a.user = "Me".into(),
            |a| a.protocol = Protocol::Ftps,
            |a| a.protection = Protection::Tls,
        ];
        for change in changes {
            let mut other = saved.clone();
            change(&mut other);
            assert!(!saved.is_same_login(&other), "{other:?}");
        }
    }

    #[test]
    fn neither_links_nor_logs_show_a_login() {
        let mut address = ServerAddress::ftp("10.0.0.2", 2121);
        address.user = "secret-user".into();
        let path = RemotePath::parse("/data/a b%.pkg").unwrap();
        assert_eq!(address.link(&path), "ftp://10.0.0.2:2121/data/a%20b%25.pkg");
        assert_eq!(
            ServerAddress::ftp("::1", 21).link(&RemotePath::ROOT),
            "ftp://[::1]/"
        );
        let server = SavedServer {
            id: ServerId::from_random_bytes([1; 16]),
            name: "PS5".into(),
            login: ServerLogin {
                address,
                password: Some(Secret::new("secret-password")),
            },
            start_folder: path,
            files_at_once: FilesAtOnce::Auto,
            greeting: None,
            resume: ResumeSupport::Unknown,
        };
        assert!(server.view().has_password);
        for text in [format!("{server:?}"), format!("{:?}", server.view())] {
            assert!(!text.contains("secret"), "{text}");
        }
    }

    #[test]
    fn only_the_offered_numbers_of_files_can_be_picked() {
        assert_eq!(FilesAtOnce::default().count(), 3);
        assert_eq!(FilesAtOnce::fixed(16).unwrap().count(), 16);
        for bad in [0, 3, 17] {
            assert_eq!(FilesAtOnce::fixed(bad), None);
        }
    }
}
