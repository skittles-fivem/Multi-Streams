//! Pretend networks and downloads, for the tests and the demo. The app itself never shows any.

use std::num::NonZeroU64;
use std::path::Path;

use multi_streams_types::engine::{Command, NetworkList, Notice, NoticeId, Reply, Snapshot};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::fakes::{download, finished, source, upload};
use multi_streams_types::ids::{DownloadId, NetworkId, ServerId, StreamId};
use multi_streams_types::remote::{
    EntryKind, FilesAtOnce, Greeting, Listing, RemoteEntry, RemoteName, RemotePath, ResumeSupport,
    ServerAddress, ServerSoftware, ServerTest, ServerView,
};
use multi_streams_types::state::{
    AttemptKind, BlockStatus, Claim, Download, DownloadNetwork, DownloadStatus, NetworkAddress,
    NetworkInterface, NetworkKind, NetworkStatus, Stream, StreamStatus, Streams, Transfer,
    UnixMillis,
};
use multi_streams_types::upload::{
    Checked, FileState, FolderProgress, LeftOut, PlannedFile, Question, QuestionId, QuestionKind,
    SourceSummary, UploadPlan, UploadStep, WaitReason, Waiting,
};

pub const NOW: UnixMillis = 1_798_300_800_000;
const MB: f64 = 1024.0 * 1024.0;

pub fn id(number: u8) -> DownloadId {
    DownloadId::from_random_bytes([number; 16])
}

pub fn network(id: &str, name: &str, ip: &str, kind: NetworkKind) -> NetworkInterface {
    NetworkInterface {
        id: id.into(),
        device: id.into(),
        display_name: name.into(),
        addresses: vec![NetworkAddress {
            ip: ip.parse().expect("an address"),
            prefix_len: Some(24),
        }],
        kind,
        mac: None,
    }
}

pub fn networks() -> Vec<NetworkInterface> {
    vec![
        network("eth", "Ethernet", "192.168.1.9", NetworkKind::Ethernet),
        network("wifi", "Wi-Fi", "192.168.40.5", NetworkKind::Wifi),
        network("usb", "Galaxy S26", "10.77.1.4", NetworkKind::Usb),
        network("vm", "vEthernet (WSL)", "172.29.0.1", NetworkKind::Ethernet),
    ]
}

/// A running download with 16 streams on each of the first three networks.
pub fn running(number: u8, name: &str, share: f64) -> Download {
    let mut held = download(number, NOW - 312_000);
    held.info.file_name = name.into();
    held.info.url = format!("https://me:secret@mirror.test/files/{name}");
    held.info.destination_path = Some(format!(r"C:\Users\Someone\Downloads\{name}").into());
    let speeds = [41.0 * MB, 22.0 * MB, 9.5 * MB];
    held.info.networks = networks()
        .iter()
        .take(3)
        .map(|network| DownloadNetwork::new(network, true))
        .collect();
    held.info.total_bytes = 960 * 8_000_000;
    held.info.peak_speed = Some(80.0 * MB);
    let Transfer::Http(http) = &mut held.transfer else {
        unreachable!("made as a web download")
    };
    http.details.block_size = 8_000_000;
    http.details.peak_streams = 48;
    http.blocks = multi_streams_types::layout::plan_blocks(held.info.total_bytes, 8_000_000)
        .expect("a size that can be planned");
    let done = (http.blocks.len() as f64 * share) as usize;
    let order: Vec<NetworkId> = held
        .info
        .networks
        .iter()
        .map(|part| part.id.clone())
        .collect();
    for (at, block) in http.blocks.iter_mut().enumerate() {
        // Each network's part, about as its speed is.
        let owner = &order[[0, 0, 1, 0, 1, 2, 0, 1][(at * 7 + at / 5) % 8]];
        let size = block.size().expect("a known size");
        if at < done {
            block.status = BlockStatus::Completed;
            block.network = Some(owner.clone());
            block.progress.credit(owner, size);
        } else if at < done + 48 {
            let stream = at - done;
            let owner = &order[stream / 16];
            block.status = BlockStatus::Downloading;
            block.network = Some(owner.clone());
            block
                .progress
                .credit(owner, size * (stream as u64 % 10) / 10);
        }
    }
    for block in &http.blocks {
        for (network, bytes) in block.progress.shares() {
            held.info.bytes_downloaded += bytes;
            let part = held
                .info
                .networks
                .iter_mut()
                .find(|part| part.id == *network);
            part.expect("one of the three").bytes_downloaded += bytes;
        }
    }
    http.streams = (0..48)
        .map(|at| {
            let mut stream = Stream::new(StreamId(at as u32), order[at / 16].clone());
            stream.speed = speeds[at / 16] / 16.0;
            stream.status = StreamStatus::Downloading(Claim {
                block: done + at,
                kind: AttemptKind::Primary,
            });
            stream
        })
        .collect();
    for (at, speed) in speeds.into_iter().enumerate() {
        held.info.networks[at].speed = speed;
        let wave = (0..60).map(|slot| {
            let slot = f64::from(slot) + at as f64 * 9.0;
            speed * (0.86 + 0.14 * (slot * 0.4).sin() * (slot * 0.13).cos())
        });
        held.info
            .speed_history
            .insert(order[at].clone(), wave.collect());
    }
    held.info.speed = speeds.iter().sum();
    let left = held.info.total_bytes - held.info.bytes_downloaded;
    held.info.time_left_seconds = Some(left as f64 / held.info.speed);
    held
}

/// The same one, stopped.
pub fn stopped(mut held: Download, status: DownloadStatus) -> Download {
    held.info.status = status;
    held.info.speed = 0.0;
    held.info.time_left_seconds = None;
    for network in &mut held.info.networks {
        network.speed = 0.0;
    }
    if let Transfer::Http(http) = &mut held.transfer {
        http.streams.clear();
        for block in &mut http.blocks {
            if block.status == BlockStatus::Downloading {
                block.status = BlockStatus::Pending;
            }
        }
    }
    held
}

pub fn snapshot() -> Snapshot {
    let since = NOW - 60_000;
    let queued = |place| DownloadStatus::Queued { place, since };
    let refused = DownloadStatus::Failed {
        error: Error::range_status(403),
        resumable: true,
    };
    let lost = DownloadStatus::Failed {
        error: Error::http_status(500),
        resumable: false,
    };
    let mut first = running(1, "ubuntu-26.04-desktop-amd64.iso", 0.43);
    first.info.networks[2].status = NetworkStatus::On;
    let mut second = running(2, "blender-5.1-windows-x64.zip", 0.12);
    second.info.networks[1].set_enabled(false);
    second.info.networks[1].speed = 0.0;
    let mut never_began = stopped(download(6, NOW - 9_000), lost);
    never_began.info.file_name = "nightly-build.7z".into();
    let downloads = vec![
        first,
        second,
        stopped(
            running(3, "dataset-2026-part-3.tar.zst", 0.71),
            DownloadStatus::Paused { since },
        ),
        stopped(running(4, "holiday-video-4k.mkv", 0.02), queued(1)),
        stopped(running(5, "firmware-\u{202e}gpj.exe", 0.35), refused),
        never_began,
        stopped(running(7, "music-archive.zip", 0.0), queued(2)),
    ];
    let mut done = finished(&running(8, "node-v26.2.0-x64.msi", 0.5));
    done.info.speed = 0.0;
    let mut gone = finished(&running(9, "old-installer.exe", 0.5));
    gone.file_missing = true;
    let mut state = Snapshot {
        downloads,
        history: vec![done, gone],
        networks: NetworkList {
            found: Some(networks()),
            error: None,
            can_pin: true,
        },
        ..Snapshot::default()
    };
    let settings = &mut state.settings.settings;
    settings.welcome_done = true;
    let wifi = settings
        .network_preferences
        .entry("wifi".into())
        .or_default();
    wifi.speed_limit = NonZeroU64::new(25 << 20);
    let usb = settings
        .network_preferences
        .entry("usb".into())
        .or_default();
    usb.custom_name = Some("Phone".into());
    usb.data_limit = NonZeroU64::new(50 << 30);
    let vm = settings.network_preferences.entry("vm".into()).or_default();
    vm.hidden = Some("vEthernet (WSL)".into());
    state.usage.insert("usb".into(), 12 << 30);
    state
}

// --- uploads ------------------------------------------------------------------------------------

pub fn server_id(number: u8) -> ServerId {
    ServerId::from_random_bytes([number; 16])
}

pub fn remote(path: &str) -> RemotePath {
    RemotePath::parse(path).expect("a path")
}

pub fn remote_name(name: &str) -> RemoteName {
    RemoteName::new(name).expect("a name")
}

pub fn ftpsrv() -> Greeting {
    Greeting {
        software: ServerSoftware::Ftpsrv,
        version: Some("0.23".into()),
        pid: Some(77),
    }
}

/// A console at home, on the network of the first card, and one that asks for a password.
pub fn servers() -> Vec<ServerView> {
    let view = |number, name: &str, host: &str, port| ServerView {
        id: server_id(number),
        name: name.into(),
        address: ServerAddress::ftp(host, port),
        has_password: false,
        start_folder: remote("/data/games"),
        files_at_once: FilesAtOnce::Auto,
        greeting: Some(ftpsrv()),
        resume: ResumeSupport::Proven,
    };
    let mut box_at_home = view(2, "Attic", "192.168.40.77", 1337);
    box_at_home.address.user = "someone".into();
    box_at_home.has_password = true;
    box_at_home.resume = ResumeSupport::Refused;
    vec![box_at_home, view(1, "PS5", "192.168.1.50", 2121)]
}

pub fn look_at(path: &Path) -> Result<Reply, Error> {
    let shown = path.to_string_lossy().into_owned();
    if shown.contains("gone") {
        return Err(Error::new(ErrorKind::SourceMissing, ""));
    }
    let name = shown.rsplit('\\').next().unwrap_or_default().to_owned();
    let is_folder = !name.contains('.');
    Ok(Reply::Source(Box::new(SourceSummary {
        path: path.to_owned(),
        name: RemoteName::new(name).filter(|_| !shown.contains("odd")),
        is_folder,
        files: if is_folder { 1_234 } else { 1 },
        bytes: 5 << 30,
        left_out: if is_folder {
            vec![LeftOut {
                path: path.join("link"),
                why: "It only points to another place".into(),
            }]
        } else {
            Vec::new()
        },
    })))
}

pub fn listing(folder: &RemotePath) -> Listing {
    let entry = |name: &str, kind, size| RemoteEntry {
        name: remote_name(name),
        kind,
        size,
        modified: Some(NOW - 86_400_000),
    };
    Listing {
        folder: folder.clone(),
        entries: vec![
            entry("notes.txt", EntryKind::File, Some(1_200)),
            entry("saves", EntryKind::Folder, None),
            entry("Games", EntryKind::Folder, None),
        ],
        skipped: 0,
        is_cut: false,
    }
}

pub fn server_test() -> ServerTest {
    ServerTest {
        greeting: ftpsrv(),
        is_encrypted: false,
        is_open: true,
        resume: ResumeSupport::Proven,
        network: "eth".into(),
    }
}

pub fn plan() -> UploadPlan {
    let file = |name: &str, state| PlannedFile {
        source: source(1, 1_000),
        folder: remote("/data/games/pack"),
        name: remote_name(name),
        state,
    };
    UploadPlan {
        folders: Vec::new(),
        files: vec![
            file("waits.bin", FileState::Unfinished),
            file(
                "lost.bin",
                FileState::Failed(Error::remote_full("127.0.0.1")),
            ),
        ],
        left_out: Vec::new(),
    }
}

/// An upload of one file, partly there.
pub fn uploading(number: u8, name: &str, share: f64) -> Download {
    let mut held = upload(number, NOW - 120_000);
    held.info.file_name = name.into();
    held.info.networks = vec![DownloadNetwork::new(&networks()[0], true)];
    let Transfer::Upload(up) = &mut held.transfer else {
        unreachable!("made as an upload")
    };
    up.details.name = remote_name(name);
    up.details.greeting = Some(ftpsrv());
    let file = &mut up.details.files[0];
    file.final_name = remote_name(name);
    file.partial_name = file.final_name.partial("abcd1234");
    file.source.path = format!(r"C:\Mine\{name}").into();
    let confirmed = (file.source.size as f64 * share) as u64;
    file.confirmed = confirmed;
    file.sent_mark = file.source.size;
    file.step = UploadStep::Sending;
    held.info.url = up
        .details
        .address
        .link(&up.details.folder.join(remote_name(name)));
    held.info.bytes_downloaded = confirmed;
    held.info.bytes_sent = held.info.total_bytes / 100;
    held.info.networks[0].bytes_downloaded = confirmed;
    held.info.networks[0].speed = 88.0 * MB;
    held.info.speed = 88.0 * MB;
    held.info.peak_speed = Some(95.0 * MB);
    let eth: NetworkId = "eth".into();
    held.info
        .speed_history
        .insert(eth.clone(), vec![88.0 * MB; 60]);
    let mut stream = Stream::new(StreamId(0), eth);
    stream.speed = 88.0 * MB;
    stream.status = StreamStatus::Downloading(Claim {
        block: 0,
        kind: AttemptKind::Primary,
    });
    up.streams = vec![stream];
    held
}

pub fn details_of(held: &mut Download) -> &mut multi_streams_types::upload::UploadDetails {
    match &mut held.transfer {
        Transfer::Upload(up) => &mut up.details,
        _ => unreachable!("only for uploads"),
    }
}

pub fn quiet(mut held: Download, status: DownloadStatus) -> Download {
    held.info.status = status;
    held.info.speed = 0.0;
    held.info.bytes_sent = 0;
    held.info.time_left_seconds = None;
    for network in &mut held.info.networks {
        network.speed = 0.0;
    }
    if let Transfer::Upload(up) = &mut held.transfer {
        up.streams.clear();
    }
    held
}

pub fn asking(number: u8, name: &str, kind: QuestionKind) -> Download {
    let mut held = uploading(number, name, 0.4);
    held = quiet(held, DownloadStatus::Paused { since: NOW - 5_000 });
    details_of(&mut held).question = Some(Question {
        id: QuestionId(7),
        file: Some(0),
        kind,
    });
    held
}

pub fn name_taken(name: &str) -> QuestionKind {
    QuestionKind::NameTaken {
        name: remote_name(name),
        is_folder: false,
        size: Some(9_000_000),
        modified: Some(NOW - 3_600_000),
    }
}

/// Uploads in each state beside some downloads, with two saved servers.
pub fn with_uploads() -> Snapshot {
    let mut state = snapshot();
    state.downloads.truncate(1);
    state.history.truncate(1);
    state.servers = servers();
    let since = NOW - 60_000;
    let mut waiting = quiet(
        uploading(32, "waits-for-console.pkg", 0.6),
        DownloadStatus::Queued { place: 1, since },
    );
    details_of(&mut waiting).waiting = Some(Waiting {
        reason: WaitReason::Server(Error::other("No answer")),
        since,
    });
    let mut folder = uploading(33, "pack", 0.5);
    details_of(&mut folder).progress = Some(FolderProgress {
        source: r"C:\Mine\pack".into(),
        files_at_once: FilesAtOnce::Auto,
        total: 1_234,
        done: 610,
        skipped: 2,
        failed: 3,
        done_bytes: 1_000_000,
        unsettled: 0,
        is_ours: true,
    });
    state.downloads.extend([
        uploading(31, "game-part-1.pkg", 0.43),
        waiting,
        folder,
        asking(34, "taken.pkg", name_taken("taken.pkg")),
    ]);
    let whole = finished(&quiet(
        uploading(35, "sent.pkg", 1.0),
        DownloadStatus::Downloading,
    ));
    let mut unsure = quiet(
        uploading(36, "unsure.pkg", 1.0),
        DownloadStatus::Downloading,
    );
    details_of(&mut unsure).files[0].suspect_from = Some(5_000_000);
    let mut unsure = finished(&unsure);
    if let multi_streams_types::state::Details::Upload(upload) = &mut unsure.details {
        let file = &mut upload.files[0];
        file.result = Some(file.result_with(Checked::ResumePoints));
    }
    state.history.extend([whole, unsure]);
    state
}

pub fn notice(number: u64, text: &str) -> Notice {
    Notice {
        id: NoticeId(number),
        text: text.into(),
    }
}

/// Changes a download as an engine would that does at once what it is told.
#[allow(dead_code, reason = "the tests answer for themselves")]
pub fn obey(command: &Command, held: &mut Download) {
    let now = NOW;
    match command {
        Command::Pause(_) => {
            *held = stopped(held.clone(), DownloadStatus::Paused { since: now });
        }
        Command::Resume(_) => held.info.status = DownloadStatus::Downloading,
        Command::SetNetwork { network, on, .. } => {
            let part = held
                .info
                .networks
                .iter_mut()
                .find(|part| part.id == *network);
            if let Some(part) = part {
                part.set_enabled(*on);
                part.speed = 0.0;
            }
        }
        Command::SetStreams { streams, .. } => set_streams(held, *streams),
        _ => {}
    }
}

pub fn set_streams(held: &mut Download, streams: Streams) {
    if let Transfer::Http(http) = &mut held.transfer {
        http.details.streams_per_network = Some(streams);
    }
}
