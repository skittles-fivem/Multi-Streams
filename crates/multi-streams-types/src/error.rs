//! What went wrong, typed: a kind for code to act on, the raw detail for the log, and one plain
//! sentence for the user.

use std::{fmt, io};

use crate::remote::{RemoteName, RemotePath};
use crate::text::is_space;

/// What kind of failure an [`Error`] is.
///
/// Kinds without a sentence of their own (see [`Error::user_text`]) show their detail instead, so
/// write that detail for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    // The disk.
    DiskFull,
    PermissionDenied,
    FileNotFound,
    ReadOnlyDrive,
    DiskFailure,

    // The link and what the server said.
    InvalidLink,
    InvalidTorrent,
    /// The server refused a byte range of a download under way (401, 403, 404, 410 or 416): its
    /// link has run out, and a fresh one to the same file carries on. Made by
    /// [`Error::range_status`].
    LinkRefused {
        status: u16,
    },
    /// Any other status that isn't the answer asked for.
    HttpStatus {
        status: u16,
    },
    /// The file on the server is no longer the one the download began with. Shows its detail.
    RemoteChanged,
    /// Every part was meant to be in, but isn't.
    Incomplete,
    /// The finished file isn't as long as it should be.
    SizeMismatch,

    // The connection.
    HostNotFound,
    ConnectionRefused,
    ConnectionInterrupted,
    ConnectionTimedOut,
    Certificate,
    /// Any other failure to connect or stay connected, such as a stall. Shows its detail.
    Connection,
    /// The network has no address that can reach the host (IPv4 against IPv6). Shows its detail.
    NoRoute,

    // The proxy.
    ProxyAuthentication,
    Socks5Authentication,
    ProxyTimedOut,
    ProxyConnectRejected,
    SocksRejected,

    // Servers that files are sent to. Those with a constructor below name the server in their detail,
    // which they show. None of them counts as a connection error: waiting doesn't help.
    LoginNeeded,
    /// Made by [`Error::login_refused`].
    LoginRefused,
    /// These six are for encrypted servers, which aren't built yet. They show their detail.
    HostKeyUnknown,
    HostKeyChanged,
    CertificateNotTrusted,
    CertificateChanged,
    EncryptionRefused,
    ProxyPortBlocked,
    /// Made by [`Error::too_many_connections`]. The one that is waited out.
    TooManyConnections,
    RemoteNotFound,
    /// Made by [`Error::remote_full`].
    RemoteFull,
    /// Made by [`Error::remote_denied`].
    RemoteDenied,
    /// Made by [`Error::remote_exists`].
    RemoteExists,
    /// Made by [`Error::remote_part_changed`].
    RemotePartChanged,
    /// Made by [`Error::cannot_resume`].
    CannotResume,
    /// Made by [`Error::unexpected_reply`].
    UnexpectedReply,
    // The file that is sent. Made by [`Error::from_source`], never by [`Error::from_disk`], which
    // speaks of a folder to save in.
    SourceChanged,
    SourceMissing,
    SourceInUse,

    /// The user asked for something that can't be done. Shows its detail.
    InvalidRequest,
    /// Anything else. Shows its detail.
    Other,
}

impl ErrorKind {
    /// Its sentence for the user, for the kinds that have one.
    const fn text(self) -> Option<&'static str> {
        Some(match self {
            Self::DiskFull => {
                "There isn’t enough space to save this download. Free up space or choose another folder."
            }
            Self::PermissionDenied => {
                "Multi Streams doesn’t have permission to access this file or folder. Check its permissions or choose another folder."
            }
            Self::FileNotFound => {
                "The file or folder is missing. Check the download location and try again."
            }
            Self::ReadOnlyDrive => "This drive is read-only. Choose another download folder.",
            Self::DiskFailure => {
                "Multi Streams couldn’t read or write the download. Check the drive and try again."
            }
            Self::InvalidTorrent => {
                "Multi Streams couldn’t read this torrent. Try another magnet link or .torrent file."
            }
            Self::LinkRefused { .. } => "This link no longer works. Paste a new link to continue.",
            Self::Incomplete => {
                "Multi Streams couldn’t download every part of the file. Try downloading again."
            }
            Self::SizeMismatch => {
                "The downloaded file has an unexpected size. Multi Streams couldn’t save the completed file. Try downloading again."
            }
            Self::ProxyAuthentication => {
                "Proxy authentication failed — check your proxy username and password."
            }
            Self::Socks5Authentication => {
                "SOCKS5 proxy authentication failed — check your username and password."
            }
            Self::ProxyTimedOut => {
                "Connecting to proxy timed out — check the proxy host, port, and your network."
            }
            Self::ProxyConnectRejected => "The HTTP proxy rejected the connection request.",
            Self::SocksRejected => {
                "The SOCKS proxy rejected the connection — check your proxy settings."
            }
            Self::HostNotFound => {
                "Multi Streams couldn’t find the server. Check the link and your connection."
            }
            Self::ConnectionRefused => "The server refused the connection. Try again later.",
            Self::ConnectionInterrupted => "The connection was interrupted. Try again in a moment.",
            Self::ConnectionTimedOut => {
                "The connection timed out. Check your network and try again."
            }
            Self::Certificate => {
                "The server’s security certificate couldn’t be verified. Check the link or try again later."
            }
            Self::InvalidLink => "That doesn’t look like a valid link.",
            Self::HttpStatus { status } => match status {
                401 => "This link requires authentication. Try a direct download link.",
                403 => "The server denied access to this file. Check the link or try a new one.",
                404 => "The file couldn’t be found. Check the link and try again.",
                400..=499 => "The server rejected the download. Check the link and try again.",
                500..=599 => "The server is having trouble. Try again later.",
                _ => return None,
            },
            Self::LoginNeeded => "This server needs a user name and password.",
            Self::ProxyPortBlocked => {
                "The proxy doesn’t allow the connection FTP needs. Choose another network or turn off its proxy."
            }
            Self::RemoteNotFound => "That file or folder isn’t on the server.",
            Self::SourceChanged => "The file on this PC has changed since the upload began.",
            Self::SourceMissing => {
                "The file can’t be found on this PC. Put it back, or connect its drive, and try again."
            }
            Self::SourceInUse => {
                "This file is being changed by another program. Close it there, then resume."
            }
            Self::LoginRefused
            | Self::HostKeyUnknown
            | Self::HostKeyChanged
            | Self::CertificateNotTrusted
            | Self::CertificateChanged
            | Self::EncryptionRefused
            | Self::TooManyConnections
            | Self::RemoteFull
            | Self::RemoteDenied
            | Self::RemoteExists
            | Self::RemotePartChanged
            | Self::CannotResume
            | Self::UnexpectedReply
            | Self::RemoteChanged
            | Self::Connection
            | Self::NoRoute
            | Self::InvalidRequest
            | Self::Other => return None,
        })
    }
}

/// A failure, as every crate reports it and every download keeps it.
///
/// `Display` writes the raw detail, for the log. Show people [`Error::user_text`]. The detail must
/// not hold a link's query string, a cookie or a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    detail: String,
}

/// Statuses that mean a link which worked has stopped working. 416 is one of them: the range the
/// download would go on from isn't there any more, so asking again would only repeat it.
const fn is_refusal(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 410 | 416)
}

impl Error {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// A failure with no kind of its own; `detail` is what the user reads.
    pub fn other(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Other, detail)
    }

    /// The status a server gave when a link was first checked.
    pub fn http_status(status: u16) -> Self {
        Self::new(
            ErrorKind::HttpStatus { status },
            format!("Server responded with status {status}"),
        )
    }

    /// The status a server gave to a byte range of a download under way.
    pub fn range_status(status: u16) -> Self {
        let kind = if is_refusal(status) {
            ErrorKind::LinkRefused { status }
        } else {
            ErrorKind::HttpStatus { status }
        };
        Self::new(
            kind,
            format!("Unexpected status {status} for range request"),
        )
    }

    /// A failed read, write or other file operation. The same system error can mean something
    /// else on a socket: see [`Error::from_connection`].
    pub fn from_disk(error: &io::Error) -> Self {
        use io::ErrorKind as Io;
        let kind = error
            .raw_os_error()
            .and_then(disk_code)
            .unwrap_or(match error.kind() {
                Io::StorageFull | Io::QuotaExceeded => ErrorKind::DiskFull,
                Io::PermissionDenied => ErrorKind::PermissionDenied,
                Io::NotFound => ErrorKind::FileNotFound,
                Io::ReadOnlyFilesystem => ErrorKind::ReadOnlyDrive,
                _ => ErrorKind::Other,
            });
        Self::new(kind, error.to_string())
    }

    /// A failed lookup, connection, or read or write on a socket.
    pub fn from_connection(error: &io::Error) -> Self {
        use io::ErrorKind as Io;
        let kind = error
            .raw_os_error()
            .and_then(lookup_code)
            .unwrap_or(match error.kind() {
                Io::ConnectionRefused => ErrorKind::ConnectionRefused,
                Io::ConnectionReset
                | Io::ConnectionAborted
                | Io::BrokenPipe
                | Io::UnexpectedEof => ErrorKind::ConnectionInterrupted,
                Io::TimedOut => ErrorKind::ConnectionTimedOut,
                _ => ErrorKind::Connection,
            });
        Self::new(kind, error.to_string())
    }

    /// A failed look at, or read of, a file that is sent.
    pub fn from_source(error: &io::Error) -> Self {
        let on_disk = Self::from_disk(error);
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
        let is_in_use = cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33));
        match on_disk.kind {
            _ if is_in_use => Self::new(ErrorKind::SourceInUse, on_disk.detail),
            ErrorKind::FileNotFound => Self::new(ErrorKind::SourceMissing, on_disk.detail),
            ErrorKind::PermissionDenied => {
                Self::other("Multi Streams may not read this file. Check its permissions.")
            }
            _ => Self::other("The file couldn’t be read. Check its drive and try again."),
        }
    }

    pub fn login_refused(host: &str) -> Self {
        let text = format!("{host} refused the user name or password. Check them and try again.");
        Self::new(ErrorKind::LoginRefused, text)
    }

    pub fn too_many_connections(host: &str) -> Self {
        let text =
            format!("{host} allows no more connections right now. Multi Streams will try again.");
        Self::new(ErrorKind::TooManyConnections, text)
    }

    pub fn remote_full(host: &str) -> Self {
        let text = format!("There isn’t enough space on {host}.");
        Self::new(ErrorKind::RemoteFull, text)
    }

    pub fn remote_denied(host: &str, folder: &RemotePath) -> Self {
        let text = format!("{host} doesn’t allow this in {folder}.");
        Self::new(ErrorKind::RemoteDenied, text)
    }

    pub fn remote_exists(name: &RemoteName) -> Self {
        let text = format!("{name} is already on the server.");
        Self::new(ErrorKind::RemoteExists, text)
    }

    pub fn remote_part_changed(host: &str) -> Self {
        let text = format!("The unfinished file on {host} isn’t the one Multi Streams uploaded.");
        Self::new(ErrorKind::RemotePartChanged, text)
    }

    pub fn cannot_resume(host: &str) -> Self {
        let text = format!("{host} doesn’t allow this to be resumed.");
        Self::new(ErrorKind::CannotResume, text)
    }

    pub fn unexpected_reply(host: &str) -> Self {
        let text = format!("{host} gave an answer Multi Streams doesn’t understand.");
        Self::new(ErrorKind::UnexpectedReply, text)
    }

    /// Adds a server's own words, made harmless: no control characters, and not many of them. Only
    /// to an error that shows its detail, and never a reply to a login.
    #[must_use]
    pub fn with_reply(mut self, reply: &str) -> Self {
        let clean = reply.chars().map(|c| if c.is_control() { ' ' } else { c });
        let clean: String = clean.take(200).collect();
        let clean = clean.trim();
        if !clean.is_empty() {
            self.detail.push_str(&format!(" The server said: {clean}"));
        }
        self
    }

    /// An error kept only as text, by the original app: for the downloads imported from it. New
    /// code knows its kind and says so with [`Error::new`].
    pub fn from_saved_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let detail = without_framework_prefix(&text).to_owned();
        Self {
            kind: kind_of_text(&detail),
            detail,
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The raw text, for the log.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// What to tell the user, wherever this error is shown.
    pub fn user_text(&self) -> &str {
        match self.kind.text() {
            Some(text) => text,
            None if self.detail.is_empty() => "Something went wrong",
            None => &self.detail,
        }
    }

    /// Whether a new link to the same file is what gets the download going again.
    pub fn is_link_refused(&self) -> bool {
        matches!(self.kind, ErrorKind::LinkRefused { .. })
    }

    /// Whether this says something about the network or its proxy rather than about what the
    /// server answered. A download never gives up over one of these: it waits and tries again.
    pub fn is_connection(&self) -> bool {
        use ErrorKind::*;
        matches!(
            self.kind,
            HostNotFound
                | ConnectionRefused
                | ConnectionInterrupted
                | ConnectionTimedOut
                | Certificate
                | Connection
                | ProxyAuthentication
                | Socks5Authentication
                | ProxyTimedOut
                | ProxyConnectRejected
                | SocksRejected
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Error {}

/// Whether a file operation may have failed only because another program, usually an antivirus, has
/// the file open, so that trying again soon may work. Access denied counts: it is what Windows says
/// of a file being scanned or deleted, as well as of one we may not touch.
pub fn is_held(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    (cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)))
        || error.kind() == io::ErrorKind::PermissionDenied
}

/// Windows' own codes for a disk error, some of which Rust has no name for. They are grouped as the
/// original's runtime (libuv) named them, by which it chose what to say.
#[cfg(windows)]
fn disk_code(code: i32) -> Option<ErrorKind> {
    Some(match code {
        // ERROR_HANDLE_DISK_FULL, ERROR_CANNOT_MAKE, ERROR_DISK_FULL, ERROR_EA_TABLE_FULL,
        // ERROR_END_OF_MEDIA, ERROR_DISK_QUOTA_EXCEEDED
        39 | 82 | 112 | 277 | 1100 | 1295 => ErrorKind::DiskFull,
        // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION,
        // ERROR_ELEVATION_REQUIRED, ERROR_NOACCESS, ERROR_PRIVILEGE_NOT_HELD,
        // ERROR_CANT_ACCESS_FILE
        5 | 32 | 33 | 740 | 998 | 1314 | 1920 => ErrorKind::PermissionDenied,
        // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_INVALID_DRIVE, ERROR_INVALID_NAME,
        // ERROR_BAD_PATHNAME, ERROR_DIRECTORY, ERROR_INVALID_REPARSE_DATA
        2 | 3 | 15 | 123 | 161 | 267 | 4392 => ErrorKind::FileNotFound,
        // ERROR_WRITE_PROTECT
        19 => ErrorKind::ReadOnlyDrive,
        // ERROR_NOT_READY, ERROR_CRC, ERROR_WRITE_FAULT, ERROR_READ_FAULT, ERROR_GEN_FAILURE (a USB
        // drive giving out), ERROR_OPEN_FAILED, ERROR_SIGNAL_REFUSED, ERROR_NO_SIGNAL_SENT
        21 | 23 | 29 | 30 | 31 | 110 | 156 | 205
        // ERROR_BEGINNING_OF_MEDIA and the like, ERROR_BUS_RESET, ERROR_IO_DEVICE,
        // ERROR_EOM_OVERFLOW, ERROR_DEVICE_REQUIRES_CLEANING, ERROR_DEVICE_DOOR_OPEN,
        // ERROR_DISK_CORRUPT
        | 1101..=1104 | 1106 | 1111 | 1117 | 1129 | 1165 | 1166 | 1393 => ErrorKind::DiskFailure,
        _ => return None,
    })
}

#[cfg(not(windows))]
fn disk_code(code: i32) -> Option<ErrorKind> {
    // EIO, which Rust has no name for.
    (code == 5).then_some(ErrorKind::DiskFailure)
}

/// A name that couldn't be looked up, which Rust has no name for either.
#[cfg(windows)]
fn lookup_code(code: i32) -> Option<ErrorKind> {
    // WSAHOST_NOT_FOUND, WSATRY_AGAIN, WSANO_DATA
    matches!(code, 11001 | 11002 | 11004).then_some(ErrorKind::HostNotFound)
}

#[cfg(not(windows))]
fn lookup_code(_: i32) -> Option<ErrorKind> {
    None
}

/// `text` without what the original's framework put before a message: "Error invoking remote method
/// 'x': ", then "Error: ". It dropped them before it read or showed an error.
fn without_framework_prefix(text: &str) -> &str {
    let message = text
        .strip_prefix("Error invoking remote method '")
        .and_then(|rest| rest.split_once('\''))
        .and_then(|(_method, rest)| rest.strip_prefix(':'))
        .map_or(text, |rest| rest.trim_start_matches(is_space));
    message
        .strip_prefix("Error:")
        .map_or(message, |rest| rest.trim_start_matches(is_space))
}

/// The original app's table of patterns (`src/shared/errors.ts`). The first match wins, so the
/// order matters.
fn kind_of_text(text: &str) -> ErrorKind {
    let has = |parts: &[&str]| parts.iter().any(|part| text.contains(part));
    let lower = text.to_ascii_lowercase();
    let has_any_case = |parts: &[&str]| parts.iter().any(|part| lower.contains(part));

    if has(&["ENOSPC", "EDQUOT"]) {
        return ErrorKind::DiskFull;
    }
    if has(&["EACCES", "EPERM"]) {
        return ErrorKind::PermissionDenied;
    }
    if has(&["ENOENT"]) {
        return ErrorKind::FileNotFound;
    }
    if has(&["EROFS"]) {
        return ErrorKind::ReadOnlyDrive;
    }
    if has(&["EIO"]) {
        return ErrorKind::DiskFailure;
    }
    if has_any_case(&[
        "invalid torrent",
        "invalid info hash",
        "invalid infohash",
        "invalid magnet",
    ]) {
        return ErrorKind::InvalidTorrent;
    }
    if let Some(status) = statuses_after(text, "status ")
        .find(|&(status, rest)| is_refusal(status) && rest.starts_with(" for range request"))
        .map(|(status, _)| status)
    {
        return ErrorKind::LinkRefused { status };
    }
    if has(&["Download is incomplete"]) {
        return ErrorKind::Incomplete;
    }
    if has(&["Download file size does not match"]) {
        return ErrorKind::SizeMismatch;
    }
    if has_any_case(&["proxy authentication required", "http 407"]) {
        return ErrorKind::ProxyAuthentication;
    }
    if has_any_case(&["socks5 authentication failed"]) {
        return ErrorKind::Socks5Authentication;
    }
    if lower.lines().any(|line| {
        line.split_once("connecting to proxy ")
            .is_some_and(|(_, rest)| rest.contains(" timed out"))
    }) {
        return ErrorKind::ProxyTimedOut;
    }
    if has_any_case(&["proxy connect failed"]) {
        return ErrorKind::ProxyConnectRejected;
    }
    if has_any_case(&[
        "socks4 connection rejected",
        "socks4 connection failed",
        "socks5 connection rejected",
        "socks5 connection failed",
    ]) {
        return ErrorKind::SocksRejected;
    }
    if has(&["ENOTFOUND", "EAI_AGAIN"]) {
        return ErrorKind::HostNotFound;
    }
    if has(&["ECONNREFUSED"]) {
        return ErrorKind::ConnectionRefused;
    }
    if has(&["ECONNRESET", "socket hang up"]) {
        return ErrorKind::ConnectionInterrupted;
    }
    if has(&["ETIMEDOUT", "ESOCKETTIMEDOUT"]) {
        return ErrorKind::ConnectionTimedOut;
    }
    // What Node and OpenSSL say, not any message that names a file or host with TLS or SSL in it.
    if has(&["certificate", "SSL routines", "secure TLS connection"]) {
        return ErrorKind::Certificate;
    }
    if has(&["Invalid URL", "ERR_INVALID_URL"]) {
        return ErrorKind::InvalidLink;
    }
    statuses_after(text, "Server responded with status ")
        .chain(statuses_after(text, "Unexpected status "))
        .find(|&(status, rest)| {
            (400..600).contains(&status)
                && !rest.starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_')
        })
        .map_or(ErrorKind::Other, |(status, _)| ErrorKind::HttpStatus {
            status,
        })
}

/// Every three-digit number right after `before` in `text`, with the text that follows it.
fn statuses_after<'a>(text: &'a str, before: &'a str) -> impl Iterator<Item = (u16, &'a str)> {
    text.match_indices(before).filter_map(move |(at, _)| {
        let rest = &text[at + before.len()..];
        let digits = rest.get(..3)?;
        if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some((digits.parse().ok()?, &rest[3..]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    const DEAD_LINK: &str = "This link no longer works. Paste a new link to continue.";
    const CERTIFICATE: &str = "The server’s security certificate couldn’t be verified. Check the link or try again later.";

    fn refused(status: u16) -> String {
        format!("Unexpected status {status} for range request (http://host/file.zip)")
    }

    fn shown(text: &str) -> String {
        Error::from_saved_text(text).user_text().to_owned()
    }

    // e2e/errors.spec.ts. Its linkExpired checks are in state.rs, with Download.

    fn reads_as_a_dead_link(status: u16) {
        for error in [
            Error::from_saved_text(refused(status)),
            Error::range_status(status),
        ] {
            assert_eq!(error.kind(), ErrorKind::LinkRefused { status });
            assert_eq!(error.user_text(), DEAD_LINK);
            assert!(error.is_link_refused());
        }
    }

    #[test]
    fn status_401_during_a_transfer_reads_as_a_dead_link() {
        reads_as_a_dead_link(401);
    }

    #[test]
    fn status_403_during_a_transfer_reads_as_a_dead_link() {
        reads_as_a_dead_link(403);
    }

    #[test]
    fn status_404_during_a_transfer_reads_as_a_dead_link() {
        reads_as_a_dead_link(404);
    }

    #[test]
    fn status_410_during_a_transfer_reads_as_a_dead_link() {
        reads_as_a_dead_link(410);
    }

    #[test]
    fn status_416_during_a_transfer_reads_as_a_dead_link() {
        reads_as_a_dead_link(416);
    }

    #[test]
    fn a_server_error_is_not_a_dead_link() {
        for error in [
            Error::from_saved_text(refused(503)),
            Error::range_status(503),
        ] {
            assert_eq!(
                error.user_text(),
                "The server is having trouble. Try again later."
            );
            assert!(!error.is_link_refused());
        }
    }

    // e2e/format.spec.ts, the case about describeError.
    #[test]
    fn a_name_with_tls_or_ssl_in_it_isnt_read_as_a_certificate_problem() {
        for text in [
            "unable to verify the first certificate",
            "certificate has expired",
            "Client network socket disconnected before secure TLS connection was established",
        ] {
            assert_eq!(shown(text), CERTIFICATE);
        }
        for text in [
            "Windows can’t save a file named Thesis: TLS 1.3.pdf",
            "No selected network has an address compatible with ssl.example.com",
        ] {
            assert_eq!(shown(text), text);
        }
    }

    // Not in the original's tests: one saved text for each row of its table.
    #[test]
    fn every_saved_text_finds_its_kind() {
        use ErrorKind::*;
        let table = [
            ("ENOSPC: no space left on device, write", DiskFull),
            ("EDQUOT: quota exceeded", DiskFull),
            ("EPERM: operation not permitted, open", PermissionDenied),
            ("ENOENT: no such file or directory, stat", FileNotFound),
            ("EROFS: read-only file system, open", ReadOnlyDrive),
            ("EIO: i/o error, write", DiskFailure),
            ("Invalid torrent metadata", InvalidTorrent),
            ("invalid MAGNET link", InvalidTorrent),
            (
                "Download is incomplete — refusing to publish the file",
                Incomplete,
            ),
            (
                "Download file size does not match the expected size",
                SizeMismatch,
            ),
            (
                "Proxy authentication required (HTTP 407)",
                ProxyAuthentication,
            ),
            (
                "SOCKS5 authentication failed on h:1080",
                Socks5Authentication,
            ),
            ("Connecting to proxy h:8080 timed out", ProxyTimedOut),
            ("Connecting to proxy h:8080\n timed out", Other),
            (
                "Proxy CONNECT failed: HTTP/1.1 502 Bad",
                ProxyConnectRejected,
            ),
            ("SOCKS4 connection rejected (91)", SocksRejected),
            ("getaddrinfo ENOTFOUND host", HostNotFound),
            ("connect ECONNREFUSED 127.0.0.1:80", ConnectionRefused),
            ("socket hang up", ConnectionInterrupted),
            ("connect ETIMEDOUT 10.0.0.1:443", ConnectionTimedOut),
            ("Invalid URL", InvalidLink),
            (
                "Server responded with status 401",
                HttpStatus { status: 401 },
            ),
            (
                "Server responded with status 429",
                HttpStatus { status: 429 },
            ),
            ("Server responded with status 4040", Other),
            ("Server responded with status 304", Other),
            ("Server responded with status unknown", Other),
            ("status 404", Other),
            ("Unexpected status 40é", Other),
        ];
        for (text, kind) in table {
            assert_eq!(Error::from_saved_text(text).kind(), kind, "{text}");
        }
    }

    #[test]
    fn a_status_from_checking_a_link_is_not_a_dead_link() {
        let texts = [401, 403, 404, 410, 500].map(|status| {
            let error = Error::http_status(status);
            assert!(!error.is_link_refused());
            assert_eq!(shown(error.detail()), error.user_text());
            error.user_text().to_owned()
        });
        assert_eq!(
            texts,
            [
                "This link requires authentication. Try a direct download link.",
                "The server denied access to this file. Check the link or try a new one.",
                "The file couldn’t be found. Check the link and try again.",
                "The server rejected the download. Check the link and try again.",
                "The server is having trouble. Try again later.",
            ]
        );
        assert_eq!(
            Error::http_status(302).user_text(),
            "Server responded with status 302"
        );
    }

    #[test]
    fn the_same_system_error_means_different_things_on_disk_and_on_a_socket() {
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(
            Error::from_disk(&denied).kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            Error::from_connection(&denied).kind(),
            ErrorKind::Connection
        );
        let reset = io::Error::from(io::ErrorKind::ConnectionReset);
        assert!(Error::from_connection(&reset).is_connection());
        assert!(!Error::from_disk(&reset).is_connection());
    }

    #[cfg(windows)]
    #[test]
    fn a_file_another_program_has_open_is_worth_another_try() {
        for (code, held) in [(5, true), (32, true), (33, true), (2, false), (112, false)] {
            assert_eq!(is_held(&io::Error::from_raw_os_error(code)), held, "{code}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_codes_find_their_kinds() {
        for (code, kind) in [
            (112, ErrorKind::DiskFull),
            (1295, ErrorKind::DiskFull),
            (32, ErrorKind::PermissionDenied),
            (3, ErrorKind::FileNotFound),
            (19, ErrorKind::ReadOnlyDrive),
            (23, ErrorKind::DiskFailure),
            (1117, ErrorKind::DiskFailure),
            (31, ErrorKind::DiskFailure),
            (110, ErrorKind::DiskFailure),
            (1393, ErrorKind::DiskFailure),
            (15, ErrorKind::FileNotFound),
            (123, ErrorKind::FileNotFound),
            (161, ErrorKind::FileNotFound),
            (267, ErrorKind::FileNotFound),
            (1314, ErrorKind::PermissionDenied),
            (82, ErrorKind::DiskFull),
        ] {
            let error = Error::from_disk(&io::Error::from_raw_os_error(code));
            assert_eq!(error.kind(), kind, "{code}");
        }
        let lookup = Error::from_connection(&io::Error::from_raw_os_error(11001));
        assert_eq!(lookup.kind(), ErrorKind::HostNotFound);
        let refused = Error::from_connection(&io::Error::from_raw_os_error(10061));
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    }

    #[test]
    fn there_is_always_something_to_show() {
        assert_eq!(Error::other("").user_text(), "Something went wrong");
        assert_eq!(
            Error::other("The disk is on fire").user_text(),
            "The disk is on fire"
        );
    }

    #[test]
    fn a_saved_text_loses_what_the_framework_put_before_it() {
        for (text, expected) in [
            ("Error: The disk is on fire", "The disk is on fire"),
            (
                "Error invoking remote method 'start': Error:  No room",
                "No room",
            ),
            ("Error invoking remote method 'start': No room", "No room"),
            // Only one of each, and only at the start.
            ("Error: Error: twice", "Error: twice"),
            ("An Error: inside", "An Error: inside"),
            (
                "Error invoking remote method 'x' failed",
                "Error invoking remote method 'x' failed",
            ),
            ("Error:", "Something went wrong"),
        ] {
            assert_eq!(shown(text), expected, "{text}");
        }
        let refused = Error::from_saved_text(format!("Error: {}", refused(403)));
        assert!(refused.is_link_refused());
    }

    #[test]
    fn any_saved_text_is_read_without_panicking() {
        const PARTS: [&str; 14] = [
            "status ",
            "Unexpected ",
            "Server responded with ",
            "404",
            "50",
            "3",
            " for range request",
            "é",
            "’",
            "\n",
            "Connecting to proxy ",
            " timed out",
            "_",
            "SOCKS5 ",
        ];
        let mut random = Random(7);
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..6 {
                text.push_str(random.one_of(&PARTS));
            }
            let error = Error::from_saved_text(text.clone());
            assert_eq!(error.detail(), text);
            assert!(!error.user_text().is_empty());
            assert_eq!(
                error.is_link_refused(),
                error.user_text() == DEAD_LINK,
                "{text}"
            );
        }
    }

    #[test]
    fn a_refused_login_or_a_full_server_is_never_waited_out_like_a_lost_connection() {
        use ErrorKind::*;
        for kind in [
            LoginNeeded,
            LoginRefused,
            HostKeyUnknown,
            HostKeyChanged,
            CertificateNotTrusted,
            CertificateChanged,
            EncryptionRefused,
            ProxyPortBlocked,
            TooManyConnections,
            RemoteNotFound,
            RemoteFull,
            RemoteDenied,
            RemoteExists,
            RemotePartChanged,
            CannotResume,
            UnexpectedReply,
            SourceChanged,
            SourceMissing,
            SourceInUse,
        ] {
            assert!(!Error::new(kind, "x").is_connection(), "{kind:?}");
        }
    }

    #[test]
    fn errors_of_servers_name_them_and_keep_their_words_harmless() {
        let error = Error::remote_full("PS5").with_reply("552 No\r\nroom\u{7} left");
        assert_eq!(
            error.user_text(),
            "There isn’t enough space on PS5. The server said: 552 No  room  left"
        );
        let long = Error::cannot_resume("PS5").with_reply(&"ä".repeat(5_000));
        assert!(long.user_text().chars().count() < 300);
        assert_eq!(
            Error::unexpected_reply("a").with_reply("\n"),
            Error::unexpected_reply("a")
        );
    }

    #[test]
    #[cfg(windows)]
    fn a_source_that_cannot_be_read_never_sends_the_user_to_another_folder() {
        for (code, kind) in [
            (32, ErrorKind::SourceInUse),
            (33, ErrorKind::SourceInUse),
            (2, ErrorKind::SourceMissing),
            (3, ErrorKind::SourceMissing),
            (21, ErrorKind::Other),
            (5, ErrorKind::Other),
        ] {
            let error = Error::from_source(&io::Error::from_raw_os_error(code));
            assert_eq!(error.kind(), kind, "{code}");
            assert!(!error.user_text().contains("folder"), "{error:?}");
        }
    }
}
