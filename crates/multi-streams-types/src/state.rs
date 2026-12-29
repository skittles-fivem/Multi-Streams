//! What a download, its networks and the settings look like. Plain data: the rules that change it
//! live with the code that does the work.
//!
//! How the parts fit together:
//!
//! - [`Download`] is [`DownloadInfo`] (what every download has) and a [`Transfer`] (what its kind
//!   adds). Each kind's struct holds its `details`, which last, beside its live connections and
//!   its blocks, which only an unfinished download has.
//! - [`FinishedDownload`] is the same info and [`Details`] alone.
//! - A [`Block`] is the piece of work all four kinds share: an HTTP or Telegram block, a torrent
//!   piece or a Usenet article. Only its status type differs.
//!
//! Conventions: sizes are bytes in `u64`; speeds are bytes a second in `f64`, finite and never
//! negative; times are [`UnixMillis`] and always handed in, as nothing here reads a clock.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::num::{NonZeroU8, NonZeroU64};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::error::{Error, ErrorKind};
use crate::identity::FileIdentity;
use crate::ids::{DownloadId, NetworkId, PeerId, StreamId};
use crate::protocol::Direction;
use crate::upload::UploadDetails;
pub use crate::upload::UploadTransfer;

/// Wall-clock time, in milliseconds since 1970 (UTC).
pub type UnixMillis = i64;

// --- streams per network ------------------------------------------------------------------------

/// The most streams per network the user can pick.
pub const MAX_PICKED_STREAMS: u8 = 128;

/// A picked number of streams, always from 1 to [`MAX_PICKED_STREAMS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamCount(NonZeroU8);

impl StreamCount {
    pub const fn new(count: u32) -> Option<Self> {
        if count > MAX_PICKED_STREAMS as u32 {
            return None;
        }
        match NonZeroU8::new(count as u8) {
            Some(count) => Some(Self(count)),
            None => None,
        }
    }

    pub const fn get(self) -> u32 {
        self.0.get() as u32
    }
}

/// How many streams a download runs on each network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Streams {
    /// Decided while it runs, by what the network and the server can take.
    #[default]
    Auto,
    Fixed(StreamCount),
}

impl Streams {
    /// What the picker offers. Any count from 1 to 128 is valid all the same.
    pub const CHOICES: [Self; 7] = [
        Self::Auto,
        Self::choice(4),
        Self::choice(8),
        Self::choice(16),
        Self::choice(32),
        Self::choice(64),
        Self::choice(128),
    ];

    const fn choice(count: u32) -> Self {
        match StreamCount::new(count) {
            Some(count) => Self::Fixed(count),
            None => Self::Auto,
        }
    }

    /// A picked count; 0 and anything over 128 are refused with a message for the user.
    pub fn fixed(count: u32) -> Result<Self, Error> {
        StreamCount::new(count).map(Self::Fixed).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidRequest,
                format!("Pick from 1 to {MAX_PICKED_STREAMS} streams."),
            )
        })
    }

    /// The picked count; `None` for Auto.
    pub const fn picked(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Fixed(count) => Some(count.get()),
        }
    }
}

// --- blocks -------------------------------------------------------------------------------------

/// Where a block lies in the download: a first byte and a last one, both included, as in an HTTP
/// `Range` header. Never empty, and its size always fits in a `u64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ByteRange {
    first: u64,
    last: Option<u64>,
}

impl ByteRange {
    /// `None` if `last` comes before `first`, or the size would not fit in a `u64`.
    pub const fn new(first: u64, last: u64) -> Option<Self> {
        if last < first || last - first == u64::MAX {
            return None;
        }
        Some(Self {
            first,
            last: Some(last),
        })
    }

    /// The `size` bytes from `first` on. `None` if there are none, or they would run past `u64`.
    pub const fn with_size(first: u64, size: u64) -> Option<Self> {
        let Some(before_last) = size.checked_sub(1) else {
            return None;
        };
        match first.checked_add(before_last) {
            Some(last) => Self::new(first, last),
            None => None,
        }
    }

    /// From `first` to the end of a file whose size isn't known.
    pub const fn open(first: u64) -> Self {
        Self { first, last: None }
    }

    pub const fn first(self) -> u64 {
        self.first
    }

    /// The last byte, included. `None` when open-ended.
    pub const fn last(self) -> Option<u64> {
        self.last
    }

    /// How many bytes it covers. `None` when open-ended.
    pub const fn size(self) -> Option<u64> {
        match self.last {
            Some(last) => Some(last - self.first + 1),
            None => None,
        }
    }
}

/// How much of a block is secured, and which networks delivered it.
///
/// The count is its frontier: how many bytes, from the block's first one on, are in. For a torrent
/// piece it counts verified bytes only, so it is either nothing or the whole piece. The networks'
/// shares always add up to the count, because these methods are the only way to change either.
/// They don't know the block's length: whoever credits a block stops at its end.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Progress {
    downloaded: u64,
    /// Never holds a share of 0. In the order the networks first delivered, which decides who
    /// loses bytes first when some are taken back.
    shares: Vec<(NetworkId, u64)>,
}

impl Progress {
    /// What each network delivered, as saved. Shares of the same network are added together.
    /// `None` if they add up to more than a `u64` holds.
    pub fn from_shares(shares: impl IntoIterator<Item = (NetworkId, u64)>) -> Option<Self> {
        let mut progress = Self::default();
        for (network, bytes) in shares {
            if progress.credit(&network, bytes) != bytes {
                return None;
            }
        }
        Some(progress)
    }

    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }

    /// Each network that delivered any of it, with how many bytes.
    pub fn shares(&self) -> impl ExactSizeIterator<Item = (&NetworkId, u64)> {
        self.shares.iter().map(|(network, bytes)| (network, *bytes))
    }

    pub fn share_of(&self, network: &NetworkId) -> u64 {
        self.shares()
            .find(|(id, _)| *id == network)
            .map_or(0, |(_, bytes)| bytes)
    }

    /// Records that `network` delivered `bytes` more. Returns how many were counted: all of them,
    /// unless the total would pass what a `u64` holds.
    pub fn credit(&mut self, network: &NetworkId, bytes: u64) -> u64 {
        let counted = bytes.min(u64::MAX - self.downloaded);
        if counted == 0 {
            return 0;
        }
        self.downloaded += counted;
        match self.shares.iter_mut().find(|(id, _)| id == network) {
            Some((_, share)) => *share += counted,
            None => self.shares.push((network.clone(), counted)),
        }
        counted
    }

    /// Forgets the last `bytes`, which turned out not to be there. They come off `blamed` first
    /// (the network that wrote last), then off the others in order. Returns how many were removed.
    pub fn take_back(&mut self, bytes: u64, blamed: Option<&NetworkId>) -> u64 {
        let removed = bytes.min(self.downloaded);
        self.downloaded -= removed;
        let mut left = removed;
        let mut take = |share: &mut u64| {
            let taken = left.min(*share);
            *share -= taken;
            left -= taken;
        };
        if let Some((_, share)) = self.shares.iter_mut().find(|(id, _)| Some(id) == blamed) {
            take(share);
        }
        for (_, share) in &mut self.shares {
            take(share);
        }
        self.shares.retain(|(_, share)| *share > 0);
        removed
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// What every kind of block's status has in common.
pub trait UnitStatus: Copy + PartialEq + fmt::Debug {
    /// Waiting to be fetched: where every block starts.
    const PENDING: Self;
    /// All of it is in.
    const COMPLETED: Self;

    /// Whether nothing more will be fetched for it: it is in, or was given up on purpose.
    fn is_done(self) -> bool;
}

/// The status of an HTTP or Telegram block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum BlockStatus {
    #[default]
    Pending,
    Downloading,
    Completed,
}

/// The status of a torrent piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum PieceStatus {
    #[default]
    Pending,
    Downloading {
        /// Bytes received in this run whose hash isn't checked yet: live activity, never saved.
        /// Gone again if the check fails.
        unverified_bytes: u64,
    },
    Completed,
    /// None of the files chosen for this torrent needs it.
    Skipped,
}

/// The status of a Usenet article.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum ArticleStatus {
    #[default]
    Pending,
    Downloading,
    Completed,
    /// The news server no longer has it, or sent it damaged. What it held is left as zeros in its
    /// file, for a par2 repair to restore.
    Missing,
}

impl UnitStatus for BlockStatus {
    const PENDING: Self = Self::Pending;
    const COMPLETED: Self = Self::Completed;

    fn is_done(self) -> bool {
        self == Self::Completed
    }
}

impl UnitStatus for PieceStatus {
    const PENDING: Self = Self::Pending;
    const COMPLETED: Self = Self::Completed;

    fn is_done(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped)
    }
}

impl UnitStatus for ArticleStatus {
    const PENDING: Self = Self::Pending;
    const COMPLETED: Self = Self::Completed;

    fn is_done(self) -> bool {
        matches!(self, Self::Completed | Self::Missing)
    }
}

/// One unit of a download's work. See [`FileBlock`], [`TorrentPiece`] and [`Article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block<S> {
    /// Its place in the download's list of blocks.
    pub index: usize,
    pub range: ByteRange,
    pub status: S,
    /// The network working on it now, or the last one that did. For who delivered its bytes, see
    /// `progress`: a block can start on one network and finish on another.
    pub network: Option<NetworkId>,
    pub progress: Progress,
}

/// A block of an HTTP or a Telegram download. A file of unknown size is one open-ended block.
pub type FileBlock = Block<BlockStatus>;
/// A piece of a torrent. Its range lies in the torrent's files laid end to end.
pub type TorrentPiece = Block<PieceStatus>;
/// One Usenet article. Its range lies in the NZB's own byte count, the articles as posted one
/// after the other: the files' real sizes are only known once they come in.
pub type Article = Block<ArticleStatus>;

impl<S: UnitStatus> Block<S> {
    /// A block nobody has started on.
    pub fn new(index: usize, range: ByteRange) -> Self {
        Self {
            index,
            range,
            status: S::PENDING,
            network: None,
            progress: Progress::default(),
        }
    }

    /// Its size. `None` when it runs to the end of a file of unknown size.
    pub fn size(&self) -> Option<u64> {
        self.range.size()
    }

    /// Bytes of it that are secured, from its first one on.
    pub fn downloaded(&self) -> u64 {
        self.progress.downloaded()
    }

    pub fn is_completed(&self) -> bool {
        self.status == S::COMPLETED
    }

    /// Whether nothing more will be fetched for it: in, skipped or missing.
    pub fn is_done(&self) -> bool {
        self.status.is_done()
    }

    /// Back to how it was planned: waiting, with nothing in.
    pub fn reset(&mut self) {
        self.status = S::PENDING;
        self.network = None;
        self.progress.clear();
    }
}

// --- connections --------------------------------------------------------------------------------

/// Why a stream is on a block. The rules are the scheduler's (`multi-streams-http`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttemptKind {
    /// It fetches a block nobody else was on.
    Primary,
    /// It races a stream that is too slow. Whichever finishes first wins.
    Hedge,
    /// It fetches the back part of what another stream had left. Each fetches its own part.
    Split,
}

/// The block a stream is fetching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Claim {
    /// The block's index.
    pub block: usize,
    pub kind: AttemptKind,
}

/// What a stream is doing. It holds a block exactly while it is downloading. A stream that fails
/// for good leaves the list; what went wrong is its network's to say ([`NetworkStatus::Failed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum StreamStatus {
    /// Waiting for work: no block is free for it, or it hasn't started.
    #[default]
    Pending,
    Downloading(Claim),
    /// Waiting before it tries again.
    Retrying,
    Paused,
    Completed,
    Cancelled,
}

/// One connection fetching a download through one network: an HTTP stream, a connection to a news
/// server, or a Telegram reader (whose network is only the one its bytes count for, as the system
/// picks Telegram's route). They come and go while a download runs; what a network has done
/// overall is kept in its [`DownloadNetwork`].
#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    pub id: StreamId,
    pub network: NetworkId,
    /// New bytes it has delivered.
    pub bytes_downloaded: u64,
    pub speed: f64,
    pub status: StreamStatus,
}

impl Stream {
    /// A stream that has yet to take any work.
    pub fn new(id: StreamId, network: NetworkId) -> Self {
        Self {
            id,
            network,
            bytes_downloaded: 0,
            speed: 0.0,
            status: StreamStatus::Pending,
        }
    }

    /// The block it is fetching, if it is on one.
    pub fn claim(&self) -> Option<Claim> {
        match self.status {
            StreamStatus::Downloading(claim) => Some(claim),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerStatus {
    Connected,
    Receiving,
}

/// A live torrent peer. It owns no piece: it may send parts of several, and several peers may
/// send parts of one.
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    /// Shown as "Peer #(id + 1)".
    pub id: PeerId,
    pub network: NetworkId,
    pub status: PeerStatus,
    /// The program it runs, as it names itself ("qBittorrent 4.6.2").
    pub client: Option<String>,
    pub bytes_downloaded: u64,
    pub speed: f64,
    pub bytes_uploaded: u64,
    pub upload_speed: f64,
}

// --- networks -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum NetworkKind {
    Wifi,
    Usb,
    Ethernet,
    Bridge,
    #[default]
    Other,
}

/// An address a network has on this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetworkAddress {
    pub ip: IpAddr,
    /// How many leading bits name its subnet; 24 for the mask 255.255.255.0. `None` if unknown.
    pub prefix_len: Option<u8>,
}

impl NetworkAddress {
    /// Its IPv4 subnet ("192.168.1.0/24"), for warning about two networks that share one. `None`
    /// for IPv6, or without a valid prefix length.
    pub fn ipv4_subnet(&self) -> Option<String> {
        let IpAddr::V4(ip) = self.ip else {
            return None;
        };
        let prefix = self.prefix_len.filter(|&bits| bits <= 32)?;
        let mask = u32::MAX
            .checked_shl(32 - u32::from(prefix))
            .unwrap_or_default();
        Some(format!("{}/{prefix}", ip & Ipv4Addr::from(mask)))
    }
}

/// A network of this computer, as the system reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    pub id: NetworkId,
    /// The system's name for the device. On Windows the same as `id`.
    pub device: String,
    pub display_name: String,
    pub addresses: Vec<NetworkAddress>,
    pub kind: NetworkKind,
    pub mac: Option<String>,
}

/// How a network is doing in one download. Whether the user has it on is part of it: every state
/// but `Off` is a network they want used.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetworkStatus {
    /// In use.
    On,
    /// The user switched it off. A network that turns up mid-download starts this way.
    #[default]
    Off,
    /// Not connected to this computer. Used again as soon as it is.
    Offline,
    /// Connected, but the server can't be reached through it. One connection keeps trying, and
    /// the rest follow once it gets through.
    Unreachable,
    /// The server kept refusing requests over it. Switching it off and on, reconnecting it, or
    /// resuming the download tries again.
    Failed(Error),
    /// It has used up its data for the period ([`NetworkPreference::data_limit`]). Used again
    /// once the period ends or the limit is raised.
    LimitReached,
}

/// A network as one download sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadNetwork {
    pub id: NetworkId,
    /// Its name and kind as the system last reported them, kept for when it is gone.
    pub label: String,
    pub kind: NetworkKind,
    pub status: NetworkStatus,
    /// Bytes of the file it delivered. For an upload, what the server has confirmed of those it
    /// carried: that can go down.
    pub bytes_downloaded: u64,
    pub speed: f64,
    /// See [`DownloadInfo::bytes_sent`].
    pub bytes_sent: u64,
    /// Requests over it that failed and were tried again.
    pub retries: u32,
    /// Bytes sent to torrent peers. Always 0 for other kinds.
    pub bytes_uploaded: u64,
    pub upload_speed: f64,
}

impl DownloadNetwork {
    /// `interface` joining a download that has used nothing of it yet.
    pub fn new(interface: &NetworkInterface, enabled: bool) -> Self {
        Self {
            id: interface.id.clone(),
            label: interface.display_name.clone(),
            kind: interface.kind,
            status: if enabled {
                NetworkStatus::On
            } else {
                NetworkStatus::Off
            },
            bytes_downloaded: 0,
            speed: 0.0,
            bytes_sent: 0,
            retries: 0,
            bytes_uploaded: 0,
            upload_speed: 0.0,
        }
    }

    /// Whether the user has it on for this download, however it is doing.
    pub fn is_enabled(&self) -> bool {
        self.status != NetworkStatus::Off
    }

    /// Switches it on or off for this download. Does nothing if it already is, so a network that
    /// failed isn't tried again by being switched on twice.
    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled != self.is_enabled() {
            self.status = if enabled {
                NetworkStatus::On
            } else {
                NetworkStatus::Off
            };
        }
    }
}

// --- downloads ----------------------------------------------------------------------------------

/// Where a download stands, with what only means something there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadStatus {
    /// Waiting for one of the downloads running at once to end, or for the schedule to open.
    Queued {
        /// Its place in the queue, lowest first. A sort key, not a true time.
        place: i64,
        /// When it stopped or began waiting: waiting isn't time spent downloading.
        since: UnixMillis,
    },
    Downloading,
    Paused {
        since: UnixMillis,
    },
    Completed {
        at: UnixMillis,
    },
    Failed {
        error: Error,
        /// Whether resuming can pick up where it stopped. Not when its progress was thrown away,
        /// as when the file changed on the server.
        resumable: bool,
    },
    Cancelled,
}

impl DownloadStatus {
    /// Whether a download may go from this status to `next`. Anything else is a bug.
    pub fn can_become(&self, next: &Self) -> bool {
        use DownloadStatus::*;
        match self {
            Queued { .. } => !matches!(next, Completed { .. } | Failed { .. }),
            Downloading => true,
            Paused { .. } => !matches!(next, Completed { .. }),
            Completed { .. } => matches!(next, Completed { .. }),
            // Resumed, or removed by the user.
            Failed { .. } => !matches!(next, Paused { .. } | Completed { .. }),
            Cancelled => matches!(next, Cancelled),
        }
    }
}

/// What a download has whatever its kind.
#[derive(Clone, PartialEq)]
pub struct DownloadInfo {
    pub id: DownloadId,
    /// `Upload` exactly if its transfer is a [`Transfer::Upload`].
    pub direction: Direction,
    /// The link it fetches now, a magnet link, or the path of a file on this computer. For an
    /// upload, where it goes, without a login.
    pub url: String,
    pub file_name: String,
    /// Where the file is or will be. `None` for an upload, always: nothing may delete, recycle or
    /// write over the user's own file, so there is no path here that would let it.
    pub destination_path: Option<PathBuf>,
    /// 0 when the size isn't known ahead of time.
    pub total_bytes: u64,
    /// For an upload, what the server has confirmed. It can go down, after a lost connection.
    pub bytes_downloaded: u64,
    /// Of an upload, what was handed to the socket and isn't confirmed yet. It is 0 unless it is
    /// running, and for everything that isn't an upload. Never saved.
    pub bytes_sent: u64,
    /// For an upload, the speed it sends with.
    pub speed: f64,
    /// Seconds left at this speed, smoothed. `None` when there's no telling: the size is unknown,
    /// or nothing is moving.
    pub time_left_seconds: Option<f64>,
    pub status: DownloadStatus,
    pub started_at: UnixMillis,
    /// Time spent paused or queued up to its last start, in milliseconds. A pause still going on
    /// isn't in it yet (see [`DownloadStatus`]).
    pub total_paused_ms: u64,
    /// When it stopped, if it failed: see [`Self::stopped_at`].
    pub failed_at: Option<UnixMillis>,
    /// The schedule runs it: paused by the schedule, it starts again by itself, also after the app
    /// restarts. Pausing it by hand takes it out.
    pub scheduled: bool,
    pub networks: Vec<DownloadNetwork>,
    /// Each network's speed, sampled once a second over the last [`SPEED_HISTORY_SECONDS`] it ran.
    /// Every list is as long as the others, so they line up in time.
    pub speed_history: BTreeMap<NetworkId, Vec<f64>>,
    /// The best combined speed held for a few seconds, so it only ever rises. `None` until it has
    /// run that long.
    pub peak_speed: Option<f64>,
}

/// Without its links.
impl fmt::Debug for DownloadInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            id,
            direction,
            url: _,
            file_name,
            destination_path,
            total_bytes,
            bytes_downloaded,
            bytes_sent,
            speed,
            time_left_seconds,
            status,
            started_at,
            total_paused_ms,
            failed_at,
            scheduled,
            networks,
            speed_history,
            peak_speed,
        } = self;
        f.debug_struct("DownloadInfo")
            .field("id", id)
            .field("direction", direction)
            .field("url", &HiddenLink)
            .field("file_name", file_name)
            .field("destination_path", destination_path)
            .field("total_bytes", total_bytes)
            .field("bytes_downloaded", bytes_downloaded)
            .field("bytes_sent", bytes_sent)
            .field("speed", speed)
            .field("time_left_seconds", time_left_seconds)
            .field("status", status)
            .field("started_at", started_at)
            .field("total_paused_ms", total_paused_ms)
            .field("failed_at", failed_at)
            .field("scheduled", scheduled)
            .field("networks", networks)
            .field("speed_history", speed_history)
            .field("peak_speed", peak_speed)
            .finish()
    }
}

/// Seconds of speed history a download keeps, and so the span its chart shows.
pub const SPEED_HISTORY_SECONDS: usize = 60;

impl DownloadInfo {
    /// Its entry for a network, if it has one.
    pub fn network(&self, id: &NetworkId) -> Option<&DownloadNetwork> {
        self.networks.iter().find(|network| network.id == *id)
    }

    /// Since when it hasn't been running, if it can go on: from then on no time is spent
    /// downloading.
    pub fn stopped_at(&self) -> Option<UnixMillis> {
        match self.status {
            DownloadStatus::Paused { since } | DownloadStatus::Queued { since, .. } => Some(since),
            DownloadStatus::Failed { .. } => self.failed_at,
            _ => None,
        }
    }

    /// It failed, at `now` if it was still running.
    pub fn fail(&mut self, error: Error, resumable: bool, now: UnixMillis) {
        self.failed_at = self.stopped_at().or(Some(now));
        self.status = DownloadStatus::Failed { error, resumable };
    }
}

/// What lasts of an HTTP download, beside its [`DownloadInfo`].
#[derive(Clone, PartialEq, Eq, Default)]
pub struct HttpDetails {
    /// The link it was given, when `url` is where that redirected to. Asked for a fresh one when
    /// `url` runs out.
    pub requested_url: Option<String>,
    /// The most streams it ran at once.
    pub peak_streams: u32,
    /// Bytes in each block; the last one holds the rest.
    pub block_size: u64,
    /// `None` when the file can't be split, and so runs over a single stream.
    pub streams_per_network: Option<Streams>,
    /// The disk can't keep up: most streams are waiting for their writes.
    pub disk_limited: bool,
    /// The browser it came from.
    pub from_browser: Option<String>,
}

/// Without its links.
impl fmt::Debug for HttpDetails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            requested_url,
            peak_streams,
            block_size,
            streams_per_network,
            disk_limited,
            from_browser,
        } = self;
        f.debug_struct("HttpDetails")
            .field("requested_url", &requested_url.as_ref().map(|_| HiddenLink))
            .field("peak_streams", peak_streams)
            .field("block_size", block_size)
            .field("streams_per_network", streams_per_network)
            .field("disk_limited", disk_limited)
            .field("from_browser", from_browser)
            .finish()
    }
}

/// Which of a torrent's files are downloaded. Always at least one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChoice {
    total: u32,
    /// Ascending, without repeats, and never every file: that is `None`.
    selected: Option<Vec<u32>>,
}

impl FileChoice {
    /// Every one of `total` files. `None` if there are none.
    pub fn all(total: u32) -> Option<Self> {
        (total > 0).then_some(Self {
            total,
            selected: None,
        })
    }

    /// The files at these indexes, in any order. `None` if there are none, or one isn't there.
    pub fn some(total: u32, indexes: impl IntoIterator<Item = u32>) -> Option<Self> {
        let mut selected: Vec<u32> = indexes.into_iter().collect();
        selected.sort_unstable();
        selected.dedup();
        if *selected.last()? >= total {
            return None;
        }
        // Distinct and all below `total`: as many as there are files means every one.
        let every = selected.len() as u64 == u64::from(total);
        Some(Self {
            total,
            selected: (!every).then_some(selected),
        })
    }

    pub fn total(&self) -> u32 {
        self.total
    }

    /// How many files are chosen.
    pub fn chosen(&self) -> u32 {
        // No more than `total`, so the cast loses nothing.
        self.selected
            .as_ref()
            .map_or(self.total, |selected| selected.len() as u32)
    }

    /// The chosen indexes, ascending. `None` when every file is chosen.
    pub fn selected(&self) -> Option<&[u32]> {
        self.selected.as_deref()
    }

    pub fn contains(&self, index: u32) -> bool {
        match &self.selected {
            Some(selected) => selected.binary_search(&index).is_ok(),
            None => index < self.total,
        }
    }
}

/// What lasts of a torrent download.
#[derive(Debug, Clone, PartialEq)]
pub struct TorrentDetails {
    pub peak_peers: u32,
    /// Bytes in each piece; the last one holds the rest.
    pub piece_length: u32,
    pub files: FileChoice,
    /// Its files come in the torrent's own folder (`file_name`), rather than as one file.
    pub folder: bool,
    /// Of `total_bytes`, the bytes of pieces no chosen file needs.
    pub skipped_bytes: u64,
    pub bytes_uploaded: u64,
    pub upload_speed: f64,
}

/// What lasts of a Telegram download.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TelegramDetails {
    pub peak_readers: u32,
    pub block_size: u64,
}

/// One file of an NZB download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbFile {
    /// As it is saved in the download's folder.
    pub name: String,
    /// What its articles add up to, as the NZB counts them: a little more than the file, as the
    /// articles are encoded.
    pub bytes: u64,
    /// Its real size, as its articles give it. `None` until one has come in.
    pub size: Option<u64>,
    pub articles: u32,
    /// Articles the server didn't have, or sent damaged ([`ArticleStatus::Missing`]).
    pub missing: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PostProcessStage {
    Verifying,
    Repairing,
    Unpacking,
}

/// Repairing an NZB download with its .par2 files, then unpacking its archives.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PostProcess {
    /// What it is at while it runs. Saved set, it was stopped partway (a quit, a crash), and runs
    /// again when the download is resumed.
    pub stage: Option<PostProcessStage>,
    /// How far along the stage is, when known.
    pub percent: Option<u8>,
    /// Its missing articles were restored from its .par2 files.
    pub repaired: bool,
    /// Its archives were unpacked into its folder.
    pub unpacked: bool,
    /// What unpacking has moved into the folder so far, so that a restart can remove what an
    /// unpack cut short had added.
    pub unpacked_names: Vec<String>,
    /// The files unpacking added, relative to the folder. They belong to the download as its
    /// NZB's files do.
    pub unpacked_files: Vec<String>,
    /// Why it left something undone: an archive with a password, or a damaged one.
    pub note: Option<String>,
}

/// What lasts of a Usenet download.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NzbDetails {
    pub peak_streams: u32,
    pub files: Vec<NzbFile>,
    /// Of `total_bytes`, the bytes of articles that are missing.
    pub missing_bytes: u64,
    /// Articles the news server didn't have that came from the backup server.
    pub from_backup: u32,
    /// Why the backup server was left out, or that it can't be reached for now. Cleared once it
    /// answers, and on each run.
    pub backup_error: Option<Error>,
    /// The news server's host name.
    pub server: String,
    /// `None` until its articles are in.
    pub post_process: Option<PostProcess>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HttpTransfer {
    pub details: HttpDetails,
    pub streams: Vec<Stream>,
    pub blocks: Vec<FileBlock>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentTransfer {
    pub details: TorrentDetails,
    pub peers: Vec<Peer>,
    pub pieces: Vec<TorrentPiece>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TelegramTransfer {
    pub details: TelegramDetails,
    pub readers: Vec<Stream>,
    pub blocks: Vec<FileBlock>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NzbTransfer {
    pub details: NzbDetails,
    pub streams: Vec<Stream>,
    pub articles: Vec<Article>,
}

/// What a download's kind adds to it, with its live connections and its blocks.
///
/// Its blocks are all there, each at the place its `index` says.
#[derive(Debug, Clone, PartialEq)]
pub enum Transfer {
    Http(HttpTransfer),
    Torrent(TorrentTransfer),
    Telegram(TelegramTransfer),
    Nzb(NzbTransfer),
    /// The one kind that sends. It has no blocks, so every update holds all of it.
    Upload(Box<UploadTransfer>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DownloadKind {
    Http,
    Torrent,
    Telegram,
    Nzb,
    /// An upload to an FTP server. Downloads from one aren't built yet.
    Ftp,
}

impl Transfer {
    pub fn kind(&self) -> DownloadKind {
        match self {
            Self::Http(_) => DownloadKind::Http,
            Self::Torrent(_) => DownloadKind::Torrent,
            Self::Telegram(_) => DownloadKind::Telegram,
            Self::Nzb(_) => DownloadKind::Nzb,
            Self::Upload(_) => DownloadKind::Ftp,
        }
    }

    /// How many blocks, pieces or articles it holds.
    pub fn block_count(&self) -> usize {
        match self {
            Self::Http(http) => http.blocks.len(),
            Self::Torrent(torrent) => torrent.pieces.len(),
            Self::Telegram(telegram) => telegram.blocks.len(),
            Self::Nzb(nzb) => nzb.articles.len(),
            Self::Upload(_) => 0,
        }
    }

    /// What is worth keeping of it once it's done.
    pub fn into_details(self) -> Details {
        match self {
            Self::Http(http) => Details::Http(http.details),
            Self::Torrent(torrent) => Details::Torrent(torrent.details),
            Self::Telegram(telegram) => Details::Telegram(telegram.details),
            Self::Nzb(nzb) => Details::Nzb(nzb.details),
            Self::Upload(upload) => Details::Upload(Box::new(upload.details)),
        }
    }

    /// Whether its blocks are the first `total` in order, so that they stand on their own.
    fn is_whole(&self, total: usize) -> bool {
        fn whole<S>(blocks: &[Block<S>], total: usize) -> bool {
            blocks.len() == total && blocks.iter().enumerate().all(|(at, b)| b.index == at)
        }
        match self {
            Self::Http(http) => whole(&http.blocks, total),
            Self::Torrent(torrent) => whole(&torrent.pieces, total),
            Self::Telegram(telegram) => whole(&telegram.blocks, total),
            Self::Nzb(nzb) => whole(&nzb.articles, total),
            Self::Upload(_) => total == 0,
        }
    }

    /// Whether each of its blocks has a place among `total`.
    fn fits_in(&self, total: usize) -> bool {
        fn fits<S>(blocks: &[Block<S>], total: usize) -> bool {
            blocks.iter().all(|block| block.index < total)
        }
        match self {
            Self::Http(http) => fits(&http.blocks, total),
            Self::Torrent(torrent) => fits(&torrent.pieces, total),
            Self::Telegram(telegram) => fits(&telegram.blocks, total),
            Self::Nzb(nzb) => fits(&nzb.articles, total),
            Self::Upload(_) => true,
        }
    }

    /// Becomes `next`, whose blocks are only the changed ones; the rest stay as they are here.
    /// Both must be of one kind, and `next`'s blocks must fit.
    fn take_changes(&mut self, next: Self) {
        /// `changed` becomes every block: the ones held, with the changed ones put in.
        fn merge<S>(held: &mut Vec<Block<S>>, changed: &mut Vec<Block<S>>) {
            for block in changed.drain(..) {
                let at = block.index;
                if let Some(place) = held.get_mut(at) {
                    *place = block;
                }
            }
            std::mem::swap(held, changed);
        }
        let mut next = next;
        match (&mut *self, &mut next) {
            (Self::Http(held), Self::Http(next)) => merge(&mut held.blocks, &mut next.blocks),
            (Self::Torrent(held), Self::Torrent(next)) => merge(&mut held.pieces, &mut next.pieces),
            (Self::Telegram(held), Self::Telegram(next)) => {
                merge(&mut held.blocks, &mut next.blocks);
            }
            (Self::Nzb(held), Self::Nzb(next)) => merge(&mut held.articles, &mut next.articles),
            (Self::Upload(_), Self::Upload(_)) => {}
            _ => return,
        }
        *self = next;
    }
}

/// A download that isn't finished, or has only just: everything about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Download {
    pub info: DownloadInfo,
    pub transfer: Transfer,
    /// The update this is as of (see [`DownloadUpdate`]).
    pub seq: u64,
}

impl Download {
    pub fn id(&self) -> DownloadId {
        self.info.id
    }

    pub fn kind(&self) -> DownloadKind {
        self.transfer.kind()
    }

    /// Whether it failed because its link ran out: a fresh link to the same file picks it up.
    pub fn link_expired(&self) -> bool {
        self.kind() == DownloadKind::Http
            && matches!(&self.info.status, DownloadStatus::Failed { error, .. } if error.is_link_refused())
    }
}

/// What a finished download's kind adds to it.
#[derive(Debug, Clone, PartialEq)]
pub enum Details {
    Http(HttpDetails),
    Torrent(TorrentDetails),
    Telegram(TelegramDetails),
    Nzb(NzbDetails),
    Upload(Box<UploadDetails>),
}

impl Details {
    pub fn kind(&self) -> DownloadKind {
        match self {
            Self::Http(_) => DownloadKind::Http,
            Self::Torrent(_) => DownloadKind::Torrent,
            Self::Telegram(_) => DownloadKind::Telegram,
            Self::Nzb(_) => DownloadKind::Nzb,
            Self::Upload(_) => DownloadKind::Ftp,
        }
    }
}

/// A finished download as the history keeps it: without its blocks and connections, which only a
/// running one needs.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedDownload {
    /// Its status is [`DownloadStatus::Completed`].
    pub info: DownloadInfo,
    pub details: Details,
    /// The blocks it was written in: for a torrent those its chosen files needed, for an NZB the
    /// articles that came in.
    pub units_written: u32,
    /// Its file or folder is no longer where it was saved. Looked up when listed, never saved.
    pub file_missing: bool,
    /// A torrent's chosen files or an NZB's files, relative to its folder, so that removing it
    /// deletes only what is its own.
    pub downloaded_files: Vec<String>,
    /// Which file it became, so that another that has its name by now is never taken for it.
    /// `None` for one of an older version's or the original's. `None` for an
    /// upload too, whose file is the user's own.
    pub file: Option<FileIdentity>,
}

// --- updates ------------------------------------------------------------------------------------

/// What the engine sends as a download changes: everything but its blocks, and of those only the
/// ones that changed. A download can have tens of thousands, and copying them all several times a
/// second would cost too much. A snapshot is the same with every block in it.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadUpdate {
    /// Counts up by one with each update of this download, so that a missing one shows. A snapshot
    /// carries the number of the last update sent.
    pub seq: u64,
    pub info: DownloadInfo,
    /// Its blocks are only the changed ones, each with its real `index`.
    pub transfer: Transfer,
    /// How many blocks the download has.
    pub total_blocks: usize,
}

/// What became of a [`DownloadUpdate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[must_use = "after a missed update the download stays out of date until a snapshot is applied"]
pub enum Applied {
    /// The download is now as of this update.
    Yes,
    /// Nothing changed: the download is already as of this update or a later one.
    Stale,
    /// Nothing changed: an update before this one is missing. Ask for a snapshot.
    NeedsSnapshot,
}

impl DownloadUpdate {
    /// Brings `current` up to date, for anything that watches a download. A snapshot also stands
    /// on its own, replacing nothing or another download.
    pub fn apply_to(self, current: &mut Option<Download>) -> Applied {
        let held = current.as_mut().filter(|held| {
            held.info.id == self.info.id && held.transfer.kind() == self.transfer.kind()
        });
        if held.as_ref().is_some_and(|held| held.seq >= self.seq) {
            return Applied::Stale;
        }
        if self.transfer.is_whole(self.total_blocks) {
            *current = Some(Download {
                info: self.info,
                transfer: self.transfer,
                seq: self.seq,
            });
            return Applied::Yes;
        }
        let Some(held) = held else {
            return Applied::NeedsSnapshot;
        };
        if held.seq.checked_add(1) != Some(self.seq)
            || held.transfer.block_count() != self.total_blocks
            || !self.transfer.fits_in(self.total_blocks)
        {
            return Applied::NeedsSnapshot;
        }
        held.info = self.info;
        held.seq = self.seq;
        held.transfer.take_changes(self.transfer);
        Applied::Yes
    }
}

// --- checking a link, and starting a download ---------------------------------------------------

/// What tells one version of a file on a server from another, so a download isn't resumed onto a
/// different file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileValidators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// What checking a link found.
#[derive(Clone, PartialEq, Eq)]
pub struct Probe {
    pub requested_url: String,
    /// Where redirects led: what the download fetches.
    pub final_url: String,
    pub supports_ranges: bool,
    /// `None` when the server didn't say; `Some(0)` is a file known to be empty.
    pub total_bytes: Option<u64>,
    pub suggested_file_name: String,
    pub content_type: Option<String>,
    pub validators: FileValidators,
    pub source: ProbeSource,
}

/// Without its links.
impl fmt::Debug for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            requested_url: _,
            final_url: _,
            supports_ranges,
            total_bytes,
            suggested_file_name,
            content_type,
            validators,
            source,
        } = self;
        f.debug_struct("Probe")
            .field("requested_url", &HiddenLink)
            .field("final_url", &HiddenLink)
            .field("supports_ranges", supports_ranges)
            .field("total_bytes", total_bytes)
            .field("suggested_file_name", suggested_file_name)
            .field("content_type", content_type)
            .field("validators", validators)
            .field("source", source)
            .finish()
    }
}

/// What kind of download a checked link makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeSource {
    Http,
    Torrent(TorrentInfo),
    Nzb(NzbInfo),
}

#[derive(Clone, PartialEq, Eq)]
pub struct TorrentInfo {
    pub info_hash: String,
    pub piece_length: u32,
    /// Where each file will be written, relative to the destination folder, already made safe.
    pub files: Vec<TorrentFile>,
    /// Trackers named in the torrent itself.
    pub trackers: Vec<String>,
    /// Marked private (BEP 27).
    pub is_private: bool,
}

/// Without its links.
impl fmt::Debug for TorrentInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            info_hash,
            piece_length,
            files,
            trackers,
            is_private,
        } = self;
        f.debug_struct("TorrentInfo")
            .field("info_hash", info_hash)
            .field("piece_length", piece_length)
            .field("files", files)
            .field(
                "trackers",
                &trackers.iter().map(|_| HiddenLink).collect::<Vec<_>>(),
            )
            .field("is_private", is_private)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    /// The torrent's own folder first, with `/` between the parts.
    pub path: String,
    pub length: u64,
}

/// What an NZB holds: Usenet articles, grouped into the files they make up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbInfo {
    /// Identifies it among those checked lately.
    pub hash: String,
    pub files: Vec<NzbInfoFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbInfoFile {
    /// As it will be saved in the download's folder.
    pub name: String,
    /// What its articles add up to: a little more than the file itself.
    pub bytes: u64,
    pub articles: u32,
}

/// What to download, and where to.
#[derive(Clone, PartialEq, Eq)]
pub struct StartRequest {
    pub url: String,
    pub destination_dir: PathBuf,
    pub suggested_file_name: String,
    /// 0 when unknown.
    pub total_bytes: u64,
    /// The networks to start on. Every other one starts switched off.
    pub networks: Vec<NetworkId>,
    pub source: StartSource,
}

/// Without its links.
impl fmt::Debug for StartRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            url: _,
            destination_dir,
            suggested_file_name,
            total_bytes,
            networks,
            source,
        } = self;
        f.debug_struct("StartRequest")
            .field("url", &HiddenLink)
            .field("destination_dir", destination_dir)
            .field("suggested_file_name", suggested_file_name)
            .field("total_bytes", total_bytes)
            .field("networks", networks)
            .field("source", source)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartSource {
    Http(HttpSource),
    /// Starts from the torrent kept when its link was checked.
    Torrent {
        info_hash: String,
        files: FileChoice,
    },
    Telegram {
        /// The Saved Messages message the media is on. The media is looked up as the download
        /// starts, and again whenever Telegram says the reference to it went stale.
        message_id: i32,
        media: TelegramMediaType,
    },
    /// Starts from the NZB kept when its link was checked ([`NzbInfo::hash`]).
    Nzb {
        hash: String,
    },
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct HttpSource {
    /// The link as it was given, when `url` is where it redirected to. A signed link can run out
    /// mid-download; this one is asked for a fresh one then.
    pub requested_url: Option<String>,
    pub supports_ranges: bool,
    pub validators: FileValidators,
    pub streams: Streams,
    pub browser: Option<BrowserContext>,
}

/// Without its links.
impl fmt::Debug for HttpSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            requested_url,
            supports_ranges,
            validators,
            streams,
            browser,
        } = self;
        f.debug_struct("HttpSource")
            .field("requested_url", &requested_url.as_ref().map(|_| HiddenLink))
            .field("supports_ranges", supports_ranges)
            .field("validators", validators)
            .field("streams", streams)
            .field("browser", browser)
            .finish()
    }
}

/// What a Saved Messages attachment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TelegramMediaType {
    Photo,
    Video,
    Audio,
    Voice,
    Document,
    Animation,
    Sticker,
}

/// So a link that needs a signed-in session, or checks the page it came from, works as it does in
/// the browser. Never saved in the clear.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct BrowserContext {
    pub cookies: Vec<BrowserCookie>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    /// The browser's name.
    pub name: Option<String>,
}

/// Without its links.
impl fmt::Debug for BrowserContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Taken apart, so that a field added later isn't forgotten.
        let Self {
            cookies,
            referer,
            user_agent,
            name,
        } = self;
        f.debug_struct("BrowserContext")
            .field("cookies", cookies)
            .field("referer", &referer.as_ref().map(|_| HiddenLink))
            .field("user_agent", user_agent)
            .field("name", name)
            .finish()
    }
}

/// A cookie, with the fields that decide where it is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserCookie {
    pub name: String,
    pub value: Secret,
    /// With or without a leading dot: `host_only` decides whether subdomains get it.
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
}

/// A password or a cookie's value. Left out of `Debug`, so that logging what holds it can't give
/// it away.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value itself, for sending or sealing. Never for a log or the window.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

/// Stands for a link in `Debug`, as links hold passwords, keys and what someone downloads.
struct HiddenLink;

impl fmt::Debug for HiddenLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Link(..)")
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

// --- settings -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Theme {
    Light,
    Dark,
}

/// How speeds are shown everywhere. Sizes stay in bytes either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum SpeedUnit {
    /// MB/s.
    #[default]
    Bytes,
    /// Mbps, as internet plans and speed tests count.
    Bits,
}

/// The calendar period a data limit counts over, in local time. Weeks start on Monday.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum DataLimitPeriod {
    Day,
    Week,
    #[default]
    Month,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum ProxyType {
    #[default]
    Http,
    Https,
    Socks4,
    Socks5,
}

/// A saved password.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SavedPassword {
    #[default]
    None,
    Known(Secret),
    /// One was saved but can't be read here (sealed by another account, or not imported). It has
    /// to be typed again. Until then the connection fails: it never goes on without one.
    Unreadable,
}

/// The proxy one network's connections go through. While it is on, a connection that can't use it
/// fails; none ever goes around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub enabled: bool,
    pub kind: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: SavedPassword,
}

impl ProxyConfig {
    /// Whether a password saved for this proxy may go to `next`: only to the proxy and account it
    /// was typed for. After a change of type, host, port or username it has to be typed again.
    pub fn same_endpoint(&self, next: &Self) -> bool {
        // As typed: an IPv6 address with or without its brackets, in any case.
        fn host(proxy: &ProxyConfig) -> String {
            let host = proxy.host.trim();
            let host = host.strip_prefix('[').unwrap_or(host);
            host.strip_suffix(']').unwrap_or(host).to_lowercase()
        }
        fn username(proxy: &ProxyConfig) -> &str {
            proxy.username.as_deref().unwrap_or_default().trim()
        }
        self.kind == next.kind
            && self.port == next.port
            && host(self) == host(next)
            && username(self) == username(next)
    }
}

/// What the user set for one network. Kept by [`NetworkId`]; one with nothing set isn't kept.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkPreference {
    pub custom_name: Option<String>,
    /// One of the app's own swatches rather than a colour, so that text on it is always legible.
    pub color_id: Option<String>,
    pub proxy: Option<ProxyConfig>,
    /// Left out of the last download started, so the next one starts without it too.
    pub off: bool,
    /// Hidden by the user: the app acts as if it weren't there. Holds its name at the time, to
    /// offer it back by.
    pub hidden: Option<String>,
    /// Bytes a second all downloads together may take over it.
    pub speed_limit: Option<NonZeroU64>,
    /// Bytes the app may receive over it in each period.
    pub data_limit: Option<NonZeroU64>,
    pub data_limit_period: DataLimitPeriod,
}

pub type NetworkPreferences = BTreeMap<NetworkId, NetworkPreference>;

/// Moves what is saved under a network's device name to its id, for a network whose id is no
/// longer that name, so that its name, limits and proxy aren't lost. Nothing moves onto an id that
/// already has settings. Returns whether anything moved.
pub fn carry_over_device_preferences<'a>(
    preferences: &mut NetworkPreferences,
    networks: impl IntoIterator<Item = (&'a NetworkId, &'a str)>,
) -> bool {
    let mut moved = false;
    for (id, device) in networks {
        if id.as_str() == device || preferences.contains_key(id) {
            continue;
        }
        if let Some(preference) = preferences.remove(device) {
            preferences.insert(id.clone(), preference);
            moved = true;
        }
    }
    moved
}

/// How many downloads run at once. The rest wait in the queue. The most there is stands for no
/// limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DownloadsAtOnce(u16);

impl DownloadsAtOnce {
    pub const MIN: Self = Self(1);
    /// No limit.
    pub const MAX: Self = Self(1000);

    /// The nearest allowed count.
    pub fn clamped(count: u32) -> Self {
        // Within the two once clamped, so the cast loses nothing.
        Self(count.clamp(Self::MIN.0.into(), Self::MAX.0.into()) as u16)
    }

    pub fn is_unlimited(self) -> bool {
        self == Self::MAX
    }

    /// Whether one more may run beside so many.
    pub fn has_room(self, running: usize) -> bool {
        self.is_unlimited() || running < self.get()
    }

    pub const fn get(self) -> usize {
        self.0 as usize
    }
}

impl Default for DownloadsAtOnce {
    fn default() -> Self {
        Self(2)
    }
}

/// A day of the calendar, always a real one. Written as `YYYY-MM-DD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CalendarDate {
    // In this order, so that comparing dates compares time.
    year: u16,
    month: u8,
    day: u8,
}

impl CalendarDate {
    /// `None` if there is no such day. Years run from 0 to 9999.
    pub const fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        if year > 9999 || day == 0 || day > days {
            return None;
        }
        Some(Self { year, month, day })
    }

    pub const fn year(self) -> u16 {
        self.year
    }

    /// 1 for January.
    pub const fn month(self) -> u8 {
        self.month
    }

    pub const fn day(self) -> u8 {
        self.day
    }
}

impl fmt::Display for CalendarDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Text that isn't a `YYYY-MM-DD` date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDate;

impl fmt::Display for InvalidDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a date")
    }
}

impl std::error::Error for InvalidDate {}

impl FromStr for CalendarDate {
    type Err = InvalidDate;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = text.as_bytes();
        let well_formed = bytes.len() == 10
            && bytes.iter().enumerate().all(|(at, byte)| match at {
                4 | 7 => *byte == b'-',
                _ => byte.is_ascii_digit(),
            });
        if !well_formed {
            return Err(InvalidDate);
        }
        let number = |from: usize, to: usize| {
            bytes[from..to]
                .iter()
                .fold(0u16, |number, digit| number * 10 + u16::from(digit - b'0'))
        };
        // Two digits always fit in a u8.
        Self::new(number(0, 4), number(5, 7) as u8, number(8, 10) as u8).ok_or(InvalidDate)
    }
}

/// The hours downloads may run in, repeating on the chosen days, in local time. Plain data: what
/// makes one valid, and what it allows when, is in [`crate::schedule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSchedule {
    pub enabled: bool,
    /// Minutes since local midnight. An end before the start is on the next day.
    pub start_minute: u16,
    pub end_minute: u16,
    /// The days a window starts on, Sunday first.
    pub days: [bool; 7],
    /// The last day a window may start on.
    pub end_date: Option<CalendarDate>,
}

impl Default for DownloadSchedule {
    /// Off; once switched on, midnight to seven every day.
    fn default() -> Self {
        Self {
            enabled: false,
            start_minute: 0,
            end_minute: 7 * 60,
            days: [true; 7],
            end_date: None,
        }
    }
}

/// The app's settings. `Settings::default()` is a fresh install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The welcome dialog was finished.
    pub welcome_done: bool,
    pub download_schedule: DownloadSchedule,
    /// `None` until one is picked: the system's is used.
    pub theme: Option<Theme>,
    /// Which of the window's looks, by its number. Only the window knows which there are, and it
    /// has a first choice for `None` and for one it doesn't know.
    pub look: Option<NonZeroU8>,
    /// The last folder picked.
    pub destination_dir: Option<PathBuf>,
    /// When set, every new download starts here instead of in the last folder picked.
    pub default_destination_dir: Option<PathBuf>,
    pub network_preferences: NetworkPreferences,
    pub downloads_at_once: DownloadsAtOnce,
    /// Bytes a second for all downloads together, over every network. `None`: no limit.
    pub speed_limit: Option<NonZeroU64>,
    /// While on, `slow_mode_speed` stands in for `speed_limit`: a lower limit one click away.
    pub slow_mode: bool,
    pub slow_mode_speed: NonZeroU64,
    pub speed_unit: SpeedUnit,
    /// The browser extension has been in touch at least once. From then on closing the window leaves
    /// the app in the tray, where the extension can still reach it.
    pub browser_extension_used: bool,
    /// Downloads handed over by the browser start right away, rather than wait for a look at them.
    pub start_from_browser: bool,
    /// The file they were in was damaged, so proxies and limits may be missing, and the user hasn't
    /// said since that these will do. Until then nothing from the browser starts by itself.
    pub were_lost: bool,
}

/// 2 MB/s.
pub const DEFAULT_SLOW_MODE_SPEED: NonZeroU64 = NonZeroU64::new(2 * 1024 * 1024).unwrap();

impl Default for Settings {
    fn default() -> Self {
        Self {
            welcome_done: false,
            download_schedule: DownloadSchedule::default(),
            theme: None,
            look: None,
            destination_dir: None,
            default_destination_dir: None,
            network_preferences: NetworkPreferences::new(),
            downloads_at_once: DownloadsAtOnce::default(),
            speed_limit: None,
            slow_mode: false,
            slow_mode_speed: DEFAULT_SLOW_MODE_SPEED,
            speed_unit: SpeedUnit::default(),
            browser_extension_used: false,
            start_from_browser: true,
            were_lost: false,
        }
    }
}

impl Settings {
    /// The limit all downloads together keep to now, in bytes a second.
    pub fn speed_limit_now(&self) -> Option<NonZeroU64> {
        if self.slow_mode {
            Some(self.slow_mode_speed)
        } else {
            self.speed_limit
        }
    }

    /// Where a new download goes unless another folder is picked for it. `downloads` is the system's.
    pub fn folder_for_new<'a>(&'a self, downloads: &'a Path) -> &'a Path {
        let own = self.default_destination_dir.as_deref();
        own.or(self.destination_dir.as_deref()).unwrap_or(downloads)
    }
}

/// How to reach one news server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsServer {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: String,
    pub password: SavedPassword,
    /// How many connections it allows at once, for every network together.
    pub connections: u32,
}

/// Where NZB downloads come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsenetSettings {
    /// While off, an NZB link downloads as a plain file.
    pub enabled: bool,
    pub server: NewsServer,
    /// For the articles `server` doesn't have.
    pub backup: Option<NewsServer>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    const D1: DownloadId = DownloadId::from_random_bytes([1; 16]);
    const D2: DownloadId = DownloadId::from_random_bytes([2; 16]);

    fn info(id: DownloadId, total_bytes: u64) -> DownloadInfo {
        DownloadInfo {
            id,
            direction: Direction::Download,
            url: "http://example.test/file".into(),
            file_name: "file".into(),
            destination_path: Some("/tmp/file".into()),
            total_bytes,
            bytes_downloaded: 0,
            bytes_sent: 0,
            speed: 0.0,
            time_left_seconds: None,
            status: DownloadStatus::Downloading,
            started_at: 0,
            total_paused_ms: 0,
            failed_at: None,
            scheduled: false,
            networks: Vec::new(),
            speed_history: BTreeMap::new(),
            peak_speed: None,
        }
    }

    fn block(index: usize, downloaded: u64) -> FileBlock {
        let mut block = FileBlock::new(
            index,
            ByteRange::with_size(index as u64 * 100, 100).unwrap(),
        );
        block.progress.credit(&"a".into(), downloaded);
        block.status = match downloaded {
            0 => BlockStatus::Pending,
            100 => BlockStatus::Completed,
            _ => BlockStatus::Downloading,
        };
        block
    }

    fn update(seq: u64, blocks: Vec<FileBlock>, id: DownloadId) -> DownloadUpdate {
        DownloadUpdate {
            seq,
            info: info(id, 400),
            transfer: Transfer::Http(HttpTransfer {
                blocks,
                ..HttpTransfer::default()
            }),
            total_blocks: 4,
        }
    }

    fn full(seq: u64, id: DownloadId) -> DownloadUpdate {
        update(seq, (0..4).map(|index| block(index, 0)).collect(), id)
    }

    fn downloaded(download: &Option<Download>) -> Vec<u64> {
        match &download.as_ref().unwrap().transfer {
            Transfer::Http(http) => http.blocks.iter().map(Block::downloaded).collect(),
            _ => panic!("expected an HTTP download"),
        }
    }

    // --- e2e/downloadUpdate.spec.ts ---

    #[test]
    fn changed_blocks_land_on_the_ones_already_there() {
        let mut download = None;
        assert_eq!(full(1, D1).apply_to(&mut download), Applied::Yes);
        let next = update(2, vec![block(1, 50)], D1);
        assert_eq!(next.apply_to(&mut download), Applied::Yes);
        assert_eq!(downloaded(&download), [0, 50, 0, 0]);
        assert_eq!(download.unwrap().seq, 2);
    }

    #[test]
    fn an_update_sent_before_a_snapshot_was_taken_arriving_after_it_is_ignored() {
        let mut download = None;
        let blocks = vec![block(0, 100), block(1, 80), block(2, 0), block(3, 0)];
        assert_eq!(update(5, blocks, D1).apply_to(&mut download), Applied::Yes);
        let snapshot = download.clone();
        let late = update(4, vec![block(1, 40)], D1);
        assert_eq!(late.apply_to(&mut download), Applied::Stale);
        assert_eq!(download, snapshot);
        // And a snapshot older than what is already there changes nothing.
        let next = update(6, vec![block(1, 100)], D1);
        assert_eq!(next.apply_to(&mut download), Applied::Yes);
        let newer = download.clone();
        assert_eq!(full(5, D1).apply_to(&mut download), Applied::Stale);
        assert_eq!(download, newer);
    }

    #[test]
    fn a_download_with_no_whole_picture_yet_waits_for_one() {
        // A window that has just loaded can be sent a partial update before its snapshot.
        let partial = |id| update(3, vec![block(2, 10)], id);
        let mut download = None;
        assert_eq!(partial(D1).apply_to(&mut download), Applied::NeedsSnapshot);
        assert_eq!(download, None);
        assert_eq!(full(1, D1).apply_to(&mut download), Applied::Yes);
        let previous = download.clone();
        assert_eq!(partial(D2).apply_to(&mut download), Applied::NeedsSnapshot);
        assert_eq!(download, previous);
        // A new download's first update has every block, and stands on its own.
        assert_eq!(full(1, D2).apply_to(&mut download), Applied::Yes);
        assert_eq!(download.unwrap().id(), D2);
    }

    #[test]
    fn torrent_piece_updates_merge_independently_from_live_peer_state() {
        let piece = |index: usize, unverified_bytes: u64| {
            let mut piece = TorrentPiece::new(
                index,
                ByteRange::with_size(index as u64 * 100, 100).unwrap(),
            );
            if unverified_bytes > 0 {
                piece.status = PieceStatus::Downloading { unverified_bytes };
            }
            piece
        };
        let torrent_update = |seq, pieces| DownloadUpdate {
            seq,
            info: info(D1, 200),
            transfer: Transfer::Torrent(TorrentTransfer {
                details: TorrentDetails {
                    peak_peers: 0,
                    piece_length: 100,
                    files: FileChoice::all(1).unwrap(),
                    folder: false,
                    skipped_bytes: 0,
                    bytes_uploaded: 0,
                    upload_speed: 0.0,
                },
                peers: Vec::new(),
                pieces,
            }),
            total_blocks: 2,
        };
        let mut download = None;
        let first = torrent_update(1, vec![piece(0, 0), piece(1, 0)]);
        assert_eq!(first.apply_to(&mut download), Applied::Yes);
        let next = torrent_update(2, vec![piece(1, 40)]);
        assert_eq!(next.apply_to(&mut download), Applied::Yes);
        let Transfer::Torrent(torrent) = download.unwrap().transfer else {
            panic!("expected a torrent");
        };
        let statuses: Vec<_> = torrent.pieces.iter().map(|piece| piece.status).collect();
        assert_eq!(
            statuses,
            [
                PieceStatus::Pending,
                PieceStatus::Downloading {
                    unverified_bytes: 40
                }
            ]
        );
        assert_eq!(torrent.peers, []);
    }

    // --- updates, beyond the original's tests ---

    #[test]
    fn a_missing_update_asks_for_a_snapshot() {
        let mut download = None;
        assert_eq!(full(1, D1).apply_to(&mut download), Applied::Yes);
        let before = download.clone();
        let skipped = update(3, vec![block(1, 50)], D1);
        assert_eq!(skipped.apply_to(&mut download), Applied::NeedsSnapshot);
        assert_eq!(download, before);
        // The snapshot can be of any later number.
        assert_eq!(full(9, D1).apply_to(&mut download), Applied::Yes);
    }

    #[test]
    fn an_update_that_doesnt_fit_the_download_changes_nothing() {
        let mut download = None;
        assert_eq!(full(1, D1).apply_to(&mut download), Applied::Yes);
        let before = download.clone();
        let outside = update(2, vec![block(4, 50)], D1);
        assert_eq!(outside.apply_to(&mut download), Applied::NeedsSnapshot);
        let mut other_size = update(2, vec![block(0, 50)], D1);
        other_size.total_blocks = 5;
        assert_eq!(other_size.apply_to(&mut download), Applied::NeedsSnapshot);
        // As many blocks as there are, but not each of them.
        let twice = update(1, (0..4).map(|_| block(0, 0)).collect(), D2);
        assert_eq!(twice.apply_to(&mut download), Applied::NeedsSnapshot);
        assert_eq!(download, before);
    }

    #[test]
    fn whatever_order_updates_come_in_the_window_ends_up_with_the_engines_state() {
        for seed in 0..200 {
            let mut random = Random(seed);
            let mut engine: Vec<u64> = vec![0; 4];
            let mut window = None;
            assert_eq!(full(1, D1).apply_to(&mut window), Applied::Yes);
            for seq in 2..40 {
                let at = random.below(4) as usize;
                engine[at] = (engine[at] + random.below(40)).min(100);
                match random.below(4) {
                    0 => {} // Lost on the way.
                    _ => {
                        let sent = update(seq, vec![block(at, engine[at])], D1);
                        let again = sent.clone();
                        if sent.apply_to(&mut window) == Applied::NeedsSnapshot {
                            let blocks = engine.iter().enumerate();
                            let blocks = blocks.map(|(at, bytes)| block(at, *bytes)).collect();
                            let snapshot = update(seq, blocks, D1);
                            assert_eq!(snapshot.apply_to(&mut window), Applied::Yes);
                        }
                        assert_eq!(again.apply_to(&mut window), Applied::Stale);
                        assert_eq!(downloaded(&window), engine, "seed {seed}");
                    }
                }
            }
        }
    }

    // --- e2e/errors.spec.ts, the linkExpired half of each case ---

    #[test]
    fn a_failed_download_with_a_refused_link_wants_a_new_one() {
        let mut download = None;
        assert_eq!(full(1, D1).apply_to(&mut download), Applied::Yes);
        let mut download = download.unwrap();
        assert!(!download.link_expired());
        let mut failed_with = |status| {
            download.info.status = DownloadStatus::Failed {
                error: Error::range_status(status),
                resumable: true,
            };
            download.link_expired()
        };
        for status in [401, 403, 404, 410, 416] {
            assert!(failed_with(status), "{status}");
        }
        assert!(!failed_with(503));
    }

    // --- e2e/linuxAdapters.spec.ts, "settings saved under a device name" ---

    fn named(name: &str) -> NetworkPreference {
        NetworkPreference {
            custom_name: Some(name.into()),
            ..NetworkPreference::default()
        }
    }

    #[test]
    fn move_to_the_id_the_network_now_has() {
        let mut saved = NetworkPreferences::from([
            ("enxdongle".into(), named("Office")),
            ("wlp3s0".into(), named("Home")),
        ]);
        assert!(carry_over_device_preferences(
            &mut saved,
            [(&"usb:ABC".into(), "enxdongle")]
        ));
        assert_eq!(
            saved,
            NetworkPreferences::from([
                ("usb:ABC".into(), named("Office")),
                ("wlp3s0".into(), named("Home")),
            ])
        );
    }

    #[test]
    fn do_not_replace_what_the_new_id_already_has() {
        let mut saved = NetworkPreferences::from([
            ("enxdongle".into(), named("Old")),
            ("usb:ABC".into(), named("New")),
        ]);
        let before = saved.clone();
        assert!(!carry_over_device_preferences(
            &mut saved,
            [(&"usb:ABC".into(), "enxdongle")]
        ));
        assert_eq!(saved, before);
    }

    #[test]
    fn stay_where_they_are_when_the_id_is_the_device_name() {
        let mut saved = NetworkPreferences::from([("wlp3s0".into(), named("Home"))]);
        let before = saved.clone();
        assert!(!carry_over_device_preferences(
            &mut saved,
            [(&"wlp3s0".into(), "wlp3s0")]
        ));
        assert_eq!(saved, before);
    }

    // --- the types' own rules ---

    #[test]
    fn a_picked_stream_count_is_from_1_to_128() {
        for count in [1, 4, 128] {
            assert_eq!(Streams::fixed(count).unwrap().picked(), Some(count));
        }
        for count in [0, 129, 256, 257, u32::MAX] {
            let error = Streams::fixed(count).unwrap_err();
            assert_eq!(error.user_text(), "Pick from 1 to 128 streams.");
        }
        assert_eq!(
            Streams::CHOICES.map(Streams::picked),
            [
                None,
                Some(4),
                Some(8),
                Some(16),
                Some(32),
                Some(64),
                Some(128)
            ]
        );
    }

    #[test]
    fn a_range_is_never_empty_or_too_long_to_count() {
        assert_eq!(ByteRange::new(5, 4), None);
        assert_eq!(ByteRange::new(0, u64::MAX), None);
        assert_eq!(ByteRange::with_size(5, 0), None);
        assert_eq!(ByteRange::with_size(2, u64::MAX), None);
        assert_eq!(ByteRange::new(1, u64::MAX).unwrap().size(), Some(u64::MAX));
        assert_eq!(ByteRange::with_size(100, 50), ByteRange::new(100, 149));
        assert_eq!(ByteRange::open(7).size(), None);
        assert_eq!(ByteRange::open(7).last(), None);
    }

    #[test]
    fn bytes_taken_back_come_off_the_blamed_network_first_then_the_others_in_order() {
        let mut progress =
            Progress::from_shares([("a".into(), 30), ("b".into(), 20), ("c".into(), 10)]).unwrap();
        assert_eq!(progress.take_back(15, Some(&"b".into())), 15);
        assert_eq!(progress.share_of(&"b".into()), 5);
        assert_eq!(progress.take_back(10, Some(&"b".into())), 10);
        let left: Vec<_> = progress
            .shares()
            .map(|(id, bytes)| (id.as_str(), bytes))
            .collect();
        assert_eq!(left, [("a", 25), ("c", 10)]);
        // A network that never delivered anything can't lose anything.
        assert_eq!(progress.take_back(99, Some(&"z".into())), 35);
        assert_eq!(progress, Progress::default());
    }

    #[test]
    fn networks_shares_always_add_up_to_the_bytes_downloaded() {
        let networks: [NetworkId; 3] = ["a".into(), "b".into(), "c".into()];
        for seed in 0..300 {
            let mut random = Random(seed);
            let mut progress = Progress::default();
            for _ in 0..60 {
                let network = &networks[random.below(3) as usize];
                // Now and then an amount no file has, as a hostile server might claim.
                let bytes = match random.below(10) {
                    0 => u64::MAX - random.below(5),
                    _ => random.below(1000),
                };
                let before = progress.downloaded();
                match random.below(5) {
                    0 | 1 => {
                        let blamed = (random.below(2) == 0).then_some(network);
                        let removed = progress.take_back(bytes, blamed);
                        assert_eq!(progress.downloaded(), before - removed);
                        assert_eq!(removed, bytes.min(before));
                    }
                    _ => {
                        let counted = progress.credit(network, bytes);
                        assert_eq!(progress.downloaded(), before + counted);
                    }
                }
                let sum: u128 = progress.shares().map(|(_, bytes)| u128::from(bytes)).sum();
                assert_eq!(sum, u128::from(progress.downloaded()), "seed {seed}");
                assert!(progress.shares().all(|(_, bytes)| bytes > 0));
                let ids: Vec<_> = progress.shares().map(|(id, _)| id.clone()).collect();
                assert_eq!(
                    Progress::from_shares(progress.shares.clone()),
                    Some(progress.clone())
                );
                assert!((1..ids.len()).all(|at| !ids[..at].contains(&ids[at])));
            }
        }
    }

    #[test]
    fn saved_shares_that_dont_fit_are_refused() {
        assert_eq!(
            Progress::from_shares([("a".into(), u64::MAX), ("b".into(), 1)]),
            None
        );
        let twice = Progress::from_shares([("a".into(), 1), ("b".into(), 0), ("a".into(), 2)]);
        assert_eq!(
            twice.unwrap().shares().collect::<Vec<_>>(),
            [(&"a".into(), 3)]
        );
    }

    #[test]
    fn a_block_that_was_given_up_is_done_but_not_completed() {
        assert!(PieceStatus::Skipped.is_done());
        assert!(ArticleStatus::Missing.is_done());
        let mut piece = TorrentPiece::new(0, ByteRange::open(0));
        piece.status = PieceStatus::Skipped;
        assert!(piece.is_done() && !piece.is_completed());
        let mut block = block(0, 100);
        assert!(block.is_done() && block.is_completed());
        block.reset();
        assert_eq!(block, FileBlock::new(0, block.range));
    }

    /// `ALLOWED_NEXT` in e2e/fixtures.ts, in the order queued, downloading, paused, completed,
    /// error, cancelled.
    #[test]
    fn a_download_only_changes_status_as_the_original_allows() {
        let statuses = [
            DownloadStatus::Queued { place: 0, since: 0 },
            DownloadStatus::Downloading,
            DownloadStatus::Paused { since: 0 },
            DownloadStatus::Completed { at: 0 },
            DownloadStatus::Failed {
                error: Error::other("x"),
                resumable: true,
            },
            DownloadStatus::Cancelled,
        ];
        let allowed = [
            [true, true, true, false, false, true],
            [true, true, true, true, true, true],
            [true, true, true, false, true, true],
            [false, false, false, true, false, false],
            [true, true, false, false, true, true],
            [false, false, false, false, false, true],
        ];
        for (from, row) in statuses.iter().zip(allowed) {
            assert_eq!(
                statuses.each_ref().map(|to| from.can_become(to)),
                row,
                "{from:?}"
            );
        }
    }

    #[test]
    fn switching_on_a_network_that_is_on_doesnt_hide_why_it_failed() {
        let wifi = NetworkInterface {
            id: "Wi-Fi".into(),
            device: "Wi-Fi".into(),
            display_name: "Wi-Fi".into(),
            addresses: Vec::new(),
            kind: NetworkKind::Wifi,
            mac: None,
        };
        let mut network = DownloadNetwork::new(&wifi, false);
        assert!(!network.is_enabled());
        network.set_enabled(true);
        assert_eq!(network.status, NetworkStatus::On);
        let failed = NetworkStatus::Failed(Error::range_status(503));
        network.status = failed.clone();
        network.set_enabled(true);
        assert_eq!(network.status, failed);
        network.set_enabled(false);
        network.set_enabled(true);
        assert_eq!(network.status, NetworkStatus::On);
    }

    #[test]
    fn a_choice_of_files_is_sorted_and_real() {
        let some = FileChoice::some(4, [3, 1, 3]).unwrap();
        assert_eq!(some.selected(), Some(&[1, 3][..]));
        assert_eq!((some.chosen(), some.total()), (2, 4));
        assert!(some.contains(3) && !some.contains(0));
        assert_eq!(FileChoice::some(2, [1, 0]), FileChoice::all(2));
        assert_eq!(FileChoice::some(2, [2]), None);
        assert_eq!(FileChoice::some(2, []), None);
        assert_eq!(FileChoice::all(0), None);
        assert!(!FileChoice::all(2).unwrap().contains(2));
    }

    #[test]
    fn an_ipv4_address_knows_its_subnet() {
        let subnet = |ip: &str, prefix_len| {
            NetworkAddress {
                ip: ip.parse().unwrap(),
                prefix_len,
            }
            .ipv4_subnet()
        };
        assert_eq!(subnet("192.168.1.77", Some(24)).unwrap(), "192.168.1.0/24");
        assert_eq!(subnet("10.1.2.3", Some(0)).unwrap(), "0.0.0.0/0");
        assert_eq!(subnet("10.1.2.3", Some(32)).unwrap(), "10.1.2.3/32");
        assert_eq!(subnet("10.1.2.3", Some(33)), None);
        assert_eq!(subnet("10.1.2.3", None), None);
        assert_eq!(subnet("fe80::1", Some(24)), None);
    }

    #[test]
    fn a_proxy_password_stays_with_the_proxy_it_was_typed_for() {
        let saved = ProxyConfig {
            enabled: true,
            kind: ProxyType::Socks5,
            host: "[FE80::1]".into(),
            port: 1080,
            username: Some("u".into()),
            password: SavedPassword::Known(Secret::new("hunter2")),
        };
        let with = |change: fn(&mut ProxyConfig)| {
            let mut next = saved.clone();
            change(&mut next);
            saved.same_endpoint(&next)
        };
        assert!(with(|next| next.host = " fe80::1 ".into()));
        assert!(with(|next| next.username = Some(" u ".into())));
        assert!(with(|next| next.enabled = false));
        assert!(!with(|next| next.host = "fe80::2".into()));
        assert!(!with(|next| next.port = 1081));
        assert!(!with(|next| next.kind = ProxyType::Http));
        assert!(!with(|next| next.username = None));
        assert!(!format!("{saved:?}").contains("hunter2"));
    }

    #[test]
    fn a_date_is_a_real_day() {
        for good in ["2024-02-29", "2000-02-29", "2026-12-31", "0000-01-01"] {
            assert_eq!(good.parse::<CalendarDate>().unwrap().to_string(), good);
        }
        for bad in [
            "2026-02-29",
            "1900-02-29",
            "2026-04-31",
            "2026-13-01",
            "2026-00-10",
            "2026-01-00",
            "2026-1-01",
            "+026-01-01",
            "2026-01-011",
            "",
            "2026-01-é",
        ] {
            assert_eq!(bad.parse::<CalendarDate>(), Err(InvalidDate), "{bad}");
        }
        assert!(CalendarDate::new(2025, 12, 31) < CalendarDate::new(2026, 1, 1));
    }

    #[test]
    fn slow_mode_stands_in_for_the_speed_limit() {
        let mut settings = Settings {
            speed_limit: NonZeroU64::new(9),
            ..Settings::default()
        };
        assert_eq!(settings.speed_limit_now(), NonZeroU64::new(9));
        settings.slow_mode = true;
        assert_eq!(settings.speed_limit_now(), Some(DEFAULT_SLOW_MODE_SPEED));
    }

    #[test]
    fn downloads_at_once_goes_from_1_to_no_limit() {
        assert_eq!(DownloadsAtOnce::default().get(), 2);
        assert_eq!(
            [0, 1, 4, 5, 999, 1000, 1001, u32::MAX].map(|n| DownloadsAtOnce::clamped(n).get()),
            [1, 1, 4, 5, 999, 1000, 1000, 1000]
        );
        let five = DownloadsAtOnce::clamped(5);
        assert!(five.has_room(4) && !five.has_room(5));
        assert!(!DownloadsAtOnce::clamped(999).has_room(999));
        assert!(DownloadsAtOnce::MAX.has_room(5_000));
    }

    #[test]
    fn debug_output_shows_no_link() {
        const LINK: &str = "https://user:hunter2@h.test/f?X-Amz-Signature=s3cret";
        let link = || LINK.to_owned();
        let info = DownloadInfo {
            url: link(),
            ..info(D1, 5)
        };
        let http = HttpSource {
            requested_url: Some(link()),
            browser: Some(BrowserContext {
                referer: Some(link()),
                ..BrowserContext::default()
            }),
            ..HttpSource::default()
        };
        let finished = FinishedDownload {
            info: info.clone(),
            details: Details::Http(HttpDetails {
                requested_url: Some(link()),
                ..HttpDetails::default()
            }),
            units_written: 1,
            file_missing: false,
            downloaded_files: Vec::new(),
            file: None,
        };
        let request = StartRequest {
            url: link(),
            destination_dir: "/tmp".into(),
            suggested_file_name: "file".into(),
            total_bytes: 0,
            networks: Vec::new(),
            source: StartSource::Http(http),
        };
        let probe = Probe {
            requested_url: link(),
            final_url: link(),
            supports_ranges: true,
            total_bytes: None,
            suggested_file_name: "file".into(),
            content_type: None,
            validators: FileValidators::default(),
            source: ProbeSource::Torrent(TorrentInfo {
                info_hash: "abc".into(),
                piece_length: 1,
                files: Vec::new(),
                trackers: vec![link()],
                is_private: true,
            }),
        };
        for (shown, links) in [
            (format!("{finished:?}"), 2),
            (format!("{request:?}"), 3),
            (format!("{probe:?}"), 3),
        ] {
            assert!(!shown.contains("h.test"), "{shown}");
            assert_eq!(shown.matches("Link(..)").count(), links, "{shown}");
        }
    }
}
