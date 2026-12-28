//! What a download is, as manifests and the history hold it: its info and its kind's details in
//! one flat object, with the names the original gave them. Its connections, blocks and speed of
//! the moment aren't saved.

use std::collections::BTreeMap;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::progress::LARGEST_SAVED;
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{
    Details, DownloadInfo, DownloadKind, DownloadNetwork, DownloadStatus, FileChoice, HttpDetails,
    NetworkKind, NetworkStatus, NzbDetails, NzbFile, PostProcess, PostProcessStage,
    SPEED_HISTORY_SECONDS, StreamCount, Streams, TelegramDetails, TorrentDetails, UnixMillis,
};
use serde_json::{Value, json};

use crate::json::{Fields, Object, count, names, path_text, put};
use crate::upload_record;

names!(kind_name, kind_from, DownloadKind,
    DownloadKind::Http => "http",
    DownloadKind::Torrent => "torrent",
    DownloadKind::Telegram => "telegram",
    DownloadKind::Nzb => "nzb",
    DownloadKind::Ftp => "ftp",
);
names!(network_kind_name, network_kind_from, NetworkKind,
    NetworkKind::Wifi => "wifi",
    NetworkKind::Usb => "usb",
    NetworkKind::Ethernet => "ethernet",
    NetworkKind::Bridge => "bridge",
    NetworkKind::Other => "other",
);
names!(stage_name, stage_from, PostProcessStage,
    PostProcessStage::Verifying => "verifying",
    PostProcessStage::Repairing => "repairing",
    PostProcessStage::Unpacking => "unpacking",
);

// --- errors -------------------------------------------------------------------------------------

/// The kinds with nothing in them, by their names in the files. The two with a status are in
/// [`write_error`] and [`read_error`].
const ERROR_KINDS: [(&str, ErrorKind); 43] = [
    ("diskFull", ErrorKind::DiskFull),
    ("permissionDenied", ErrorKind::PermissionDenied),
    ("fileNotFound", ErrorKind::FileNotFound),
    ("readOnlyDrive", ErrorKind::ReadOnlyDrive),
    ("diskFailure", ErrorKind::DiskFailure),
    ("invalidLink", ErrorKind::InvalidLink),
    ("invalidTorrent", ErrorKind::InvalidTorrent),
    ("remoteChanged", ErrorKind::RemoteChanged),
    ("incomplete", ErrorKind::Incomplete),
    ("sizeMismatch", ErrorKind::SizeMismatch),
    ("hostNotFound", ErrorKind::HostNotFound),
    ("connectionRefused", ErrorKind::ConnectionRefused),
    ("connectionInterrupted", ErrorKind::ConnectionInterrupted),
    ("connectionTimedOut", ErrorKind::ConnectionTimedOut),
    ("certificate", ErrorKind::Certificate),
    ("connection", ErrorKind::Connection),
    ("noRoute", ErrorKind::NoRoute),
    ("proxyAuthentication", ErrorKind::ProxyAuthentication),
    ("socks5Authentication", ErrorKind::Socks5Authentication),
    ("proxyTimedOut", ErrorKind::ProxyTimedOut),
    ("proxyConnectRejected", ErrorKind::ProxyConnectRejected),
    ("socksRejected", ErrorKind::SocksRejected),
    ("invalidRequest", ErrorKind::InvalidRequest),
    ("loginNeeded", ErrorKind::LoginNeeded),
    ("loginRefused", ErrorKind::LoginRefused),
    ("hostKeyUnknown", ErrorKind::HostKeyUnknown),
    ("hostKeyChanged", ErrorKind::HostKeyChanged),
    ("certificateNotTrusted", ErrorKind::CertificateNotTrusted),
    ("certificateChanged", ErrorKind::CertificateChanged),
    ("encryptionRefused", ErrorKind::EncryptionRefused),
    ("proxyPortBlocked", ErrorKind::ProxyPortBlocked),
    ("tooManyConnections", ErrorKind::TooManyConnections),
    ("remoteNotFound", ErrorKind::RemoteNotFound),
    ("remoteFull", ErrorKind::RemoteFull),
    ("remoteDenied", ErrorKind::RemoteDenied),
    ("remoteExists", ErrorKind::RemoteExists),
    ("remotePartChanged", ErrorKind::RemotePartChanged),
    ("cannotResume", ErrorKind::CannotResume),
    ("unexpectedReply", ErrorKind::UnexpectedReply),
    ("sourceChanged", ErrorKind::SourceChanged),
    ("sourceMissing", ErrorKind::SourceMissing),
    ("sourceInUse", ErrorKind::SourceInUse),
    ("other", ErrorKind::Other),
];

pub(crate) fn write_error(error: &Error) -> Value {
    let (kind, status) = match error.kind() {
        ErrorKind::LinkRefused { status } => ("linkRefused", Some(status)),
        ErrorKind::HttpStatus { status } => ("httpStatus", Some(status)),
        // A kind added since and not listed keeps its text.
        kind => (
            ERROR_KINDS
                .iter()
                .find(|(_, listed)| *listed == kind)
                .map_or("other", |(name, _)| name),
            None,
        ),
    };
    let mut object = Object::new();
    put(&mut object, "kind", Some(kind));
    put(&mut object, "status", status);
    put(&mut object, "detail", Some(error.detail()));
    Value::Object(object)
}

/// An error as this app writes it, or as the original did: its text alone.
pub(crate) fn read_error(value: Option<&Value>) -> Option<Error> {
    let object = match value? {
        Value::String(text) => return Some(Error::from_saved_text(text.as_str())),
        Value::Object(object) => object,
        _ => return None,
    };
    let detail = object.text("detail").unwrap_or_default();
    let status = object
        .count("status")
        .and_then(|status| u16::try_from(status).ok());
    let kind = match (object.text("kind"), status) {
        (Some("linkRefused"), Some(status)) => Some(ErrorKind::LinkRefused { status }),
        (Some("httpStatus"), Some(status)) => Some(ErrorKind::HttpStatus { status }),
        (name, _) => ERROR_KINDS
            .iter()
            .find(|(listed, _)| Some(*listed) == name)
            .map(|(_, kind)| *kind),
    };
    Some(match kind {
        Some(kind) => Error::new(kind, detail),
        None => Error::from_saved_text(detail),
    })
}

// --- writing ------------------------------------------------------------------------------------

pub(crate) fn write(info: &DownloadInfo, details: &Details) -> Result<Object, Error> {
    let mut state = Object::new();
    let state_ref = &mut state;
    let mut set = |key: &str, value: Value| {
        state_ref.insert(key.to_owned(), value);
    };
    set("id", info.id.to_string().into());
    set("kind", kind_name(details.kind()).into());
    if info.direction == Direction::Upload {
        set("direction", "upload".into());
    }
    set("url", info.url.as_str().into());
    set("fileName", info.file_name.as_str().into());
    let is_upload = matches!(details, Details::Upload(_));
    if is_upload != (info.direction == Direction::Upload)
        || is_upload == info.destination_path.is_some()
    {
        // An upload with a path of its own could lose the user's file.
        return Err(Error::new(
            ErrorKind::InvalidRequest,
            "Only a download has a file of its own",
        ));
    }
    if let Some(destination) = &info.destination_path {
        set("destinationPath", path_text(destination)?.into());
    }
    set("totalBytes", info.total_bytes.into());
    set("bytesDownloaded", info.bytes_downloaded.into());
    set("startedAt", info.started_at.into());
    set("totalPausedMs", info.total_paused_ms.into());
    set(
        "networks",
        info.networks.iter().map(write_network).collect(),
    );
    if info.scheduled {
        set("scheduled", true.into());
    }
    if let Some(peak) = info.peak_speed {
        set("peakSpeedBytesPerSec", peak.into());
    }
    if !info.speed_history.is_empty() {
        let history = info.speed_history.iter();
        let history: Object = history
            .map(|(id, speeds)| (id.to_string(), json!(speeds)))
            .collect();
        set("speedHistory", history.into());
    }
    match &info.status {
        DownloadStatus::Queued { place, since } => {
            set("status", "queued".into());
            set("queuedAt", (*place).into());
            set("pausedAt", (*since).into());
        }
        DownloadStatus::Downloading => set("status", "downloading".into()),
        DownloadStatus::Paused { since } => {
            set("status", "paused".into());
            set("pausedAt", (*since).into());
        }
        DownloadStatus::Completed { at } => {
            set("status", "completed".into());
            set("completedAt", (*at).into());
        }
        DownloadStatus::Failed { error, resumable } => {
            set("status", "error".into());
            set("error", write_error(error));
            set("resumable", (*resumable).into());
            if let Some(at) = info.failed_at {
                set("failedAt", at.into());
            }
        }
        DownloadStatus::Cancelled => set("status", "cancelled".into()),
    }
    write_details(&mut state, details)?;
    Ok(state)
}

fn write_network(network: &DownloadNetwork) -> Value {
    let (status, error) = match &network.status {
        NetworkStatus::On => ("on", None),
        NetworkStatus::Off => ("off", None),
        NetworkStatus::Offline => ("offline", None),
        NetworkStatus::Unreachable => ("unreachable", None),
        NetworkStatus::Failed(error) => ("failed", Some(write_error(error))),
        NetworkStatus::LimitReached => ("limit", None),
    };
    let mut object = Object::new();
    put(&mut object, "id", Some(network.id.as_str()));
    put(&mut object, "label", Some(network.label.as_str()));
    put(&mut object, "kind", Some(network_kind_name(network.kind)));
    put(&mut object, "enabled", Some(network.is_enabled()));
    put(&mut object, "status", Some(status));
    put(&mut object, "error", error);
    put(
        &mut object,
        "bytesDownloaded",
        Some(network.bytes_downloaded),
    );
    put(&mut object, "retries", Some(network.retries));
    let uploaded = (network.bytes_uploaded > 0).then_some(network.bytes_uploaded);
    put(&mut object, "bytesUploaded", uploaded);
    Value::Object(object)
}

fn write_details(state: &mut Object, details: &Details) -> Result<(), Error> {
    match details {
        Details::Http(http) => {
            put(state, "requestedUrl", http.requested_url.as_deref());
            put(state, "peakStreams", Some(http.peak_streams));
            put(state, "blockSizeBytes", Some(http.block_size));
            let streams = http.streams_per_network.map(write_streams);
            put(state, "streamsPerNetwork", streams);
            put(state, "fromBrowser", http.from_browser.as_deref());
        }
        Details::Torrent(torrent) => {
            put(state, "peakPeers", Some(torrent.peak_peers));
            put(state, "pieceLength", Some(torrent.piece_length));
            let mut files = Object::new();
            put(&mut files, "total", Some(torrent.files.total()));
            put(&mut files, "chosen", Some(torrent.files.chosen()));
            put(&mut files, "selected", torrent.files.selected());
            put(state, "files", Some(files));
            put(state, "folder", Some(torrent.folder));
            put(state, "skippedBytes", Some(torrent.skipped_bytes));
            put(state, "bytesUploaded", Some(torrent.bytes_uploaded));
        }
        Details::Telegram(telegram) => {
            put(state, "peakReaders", Some(telegram.peak_readers));
            put(state, "blockSizeBytes", Some(telegram.block_size));
        }
        Details::Nzb(nzb) => {
            put(state, "peakStreams", Some(nzb.peak_streams));
            let files = nzb.files.iter().map(|file| {
                let mut object = Object::new();
                put(&mut object, "name", Some(file.name.as_str()));
                put(&mut object, "bytes", Some(file.bytes));
                put(&mut object, "size", file.size);
                put(&mut object, "segments", Some(file.articles));
                put(&mut object, "missing", Some(file.missing));
                Value::Object(object)
            });
            put(state, "nzbFiles", Some(files.collect::<Value>()));
            put(state, "missingBytes", Some(nzb.missing_bytes));
            put(state, "fromBackup", Some(nzb.from_backup));
            put(
                state,
                "backupError",
                nzb.backup_error.as_ref().map(write_error),
            );
            put(state, "server", Some(nzb.server.as_str()));
            put(
                state,
                "postProcess",
                nzb.post_process.as_ref().map(write_post),
            );
        }
        Details::Upload(upload) => put(state, "upload", Some(upload_record::write(upload)?)),
    }
    Ok(())
}

fn write_post(post: &PostProcess) -> Value {
    let mut object = Object::new();
    put(&mut object, "stage", post.stage.map(stage_name));
    put(&mut object, "percent", post.percent);
    put(&mut object, "repaired", Some(post.repaired));
    put(&mut object, "unpacked", Some(post.unpacked));
    put(
        &mut object,
        "unpackedNames",
        Some(post.unpacked_names.clone()),
    );
    put(
        &mut object,
        "unpackedFiles",
        Some(post.unpacked_files.clone()),
    );
    put(&mut object, "note", post.note.as_deref());
    Value::Object(object)
}

pub(crate) fn write_streams(streams: Streams) -> Value {
    streams.picked().map_or("auto".into(), Value::from)
}

// --- reading ------------------------------------------------------------------------------------

/// Fails, saying why, without what a download can't do without. Anything else that is damaged
/// falls back to a default. Times that are missing are `saved_at`.
pub(crate) fn read_info(
    state: &Object,
    saved_at: UnixMillis,
) -> Result<DownloadInfo, &'static str> {
    let direction = match state.get("direction") {
        None => Direction::Download,
        Some(Value::String(way)) if way == "download" => Direction::Download,
        Some(Value::String(way)) if way == "upload" => Direction::Upload,
        Some(_) => return Err("it goes neither up nor down"),
    };
    let started_at = state.millis("startedAt").unwrap_or(saved_at);
    let paused_at = state.millis("pausedAt").unwrap_or(saved_at);
    let status = match state.text("status") {
        Some("queued") => DownloadStatus::Queued {
            place: state.millis("queuedAt").unwrap_or(started_at),
            since: paused_at,
        },
        Some("downloading") => DownloadStatus::Downloading,
        Some("paused") => DownloadStatus::Paused { since: paused_at },
        Some("completed") => DownloadStatus::Completed {
            at: state.millis("completedAt").unwrap_or(saved_at),
        },
        Some("error") => DownloadStatus::Failed {
            error: read_error(state.get("error")).unwrap_or_else(|| Error::other("")),
            // Only a plain `false` forbids it.
            resumable: state.flag("resumable") != Some(false),
        },
        Some("cancelled") => DownloadStatus::Cancelled,
        _ => return Err("its status is not one there is"),
    };
    // It was saved when it failed, or later.
    let failed_at = matches!(status, DownloadStatus::Failed { .. })
        .then(|| state.millis("failedAt").unwrap_or(saved_at));
    let mut networks: Vec<DownloadNetwork> = Vec::new();
    for network in state.list("networks").unwrap_or_default() {
        if let Some(network) = read_network(network)
            && !networks.iter().any(|other| other.id == network.id)
        {
            networks.push(network);
        }
    }
    Ok(DownloadInfo {
        id: state
            .text("id")
            .and_then(|id| id.parse().ok())
            .ok_or("it has no id")?,
        direction,
        url: state.owned("url").ok_or("it has no link")?,
        file_name: state.owned("fileName").ok_or("it has no file name")?,
        destination_path: match (direction, state.text("destinationPath")) {
            (Direction::Download, Some(path)) => Some(path.into()),
            (Direction::Download, None) => return Err("it has no destination"),
            (Direction::Upload, None) => None,
            // Taken for a download's, it could be the user's own file.
            (Direction::Upload, Some(_)) => return Err("it is an upload with a destination"),
        },
        total_bytes: state
            .count("totalBytes")
            .ok_or("its size is not a number")?,
        bytes_downloaded: state.count("bytesDownloaded").unwrap_or(0),
        bytes_sent: 0,
        speed: 0.0,
        time_left_seconds: None,
        status,
        started_at,
        total_paused_ms: state.count("totalPausedMs").unwrap_or(0),
        failed_at,
        scheduled: state.flag("scheduled") == Some(true),
        networks,
        speed_history: read_speeds(state).unwrap_or_default(),
        peak_speed: state.speed("peakSpeedBytesPerSec"),
    })
}

/// Its lists line up in time, so one that is damaged takes the rest with it.
fn read_speeds(state: &Object) -> Option<BTreeMap<NetworkId, Vec<f64>>> {
    let speeds = |value: &Value| {
        let speeds: Vec<f64> = serde_json::from_value(value.clone()).ok()?;
        let sound = speeds.len() <= SPEED_HISTORY_SECONDS
            && speeds
                .iter()
                .all(|speed| speed.is_finite() && *speed >= 0.0);
        sound.then_some(speeds)
    };
    let history: BTreeMap<NetworkId, Vec<f64>> = state
        .object("speedHistory")?
        .iter()
        .map(|(id, value)| Some((NetworkId::from(id.as_str()), speeds(value)?)))
        .collect::<Option<_>>()?;
    let mut lengths = history.values().map(Vec::len);
    let first = lengths.next();
    lengths
        .all(|length| Some(length) == first)
        .then_some(history)
}

fn read_network(value: &Value) -> Option<DownloadNetwork> {
    let network = value.as_object()?;
    let id = network.text("id")?;
    // Only a plain "true" switches a network on: using one can cost money.
    let status = if network.flag("enabled") == Some(true) {
        match network.text("status") {
            Some("offline") => NetworkStatus::Offline,
            Some("unreachable") => NetworkStatus::Unreachable,
            Some("failed") => NetworkStatus::Failed(
                read_error(network.get("error")).unwrap_or_else(|| Error::other("")),
            ),
            Some("limit") => NetworkStatus::LimitReached,
            _ => NetworkStatus::On,
        }
    } else {
        NetworkStatus::Off
    };
    Some(DownloadNetwork {
        id: NetworkId::from(id),
        label: network.owned("label").unwrap_or_else(|| id.to_owned()),
        kind: network
            .text("kind")
            .and_then(network_kind_from)
            .unwrap_or_default(),
        status,
        bytes_downloaded: network.count("bytesDownloaded").unwrap_or(0),
        bytes_sent: 0,
        speed: 0.0,
        retries: network.small_count("retries").unwrap_or(0),
        bytes_uploaded: network.count("bytesUploaded").unwrap_or(0),
        upload_speed: 0.0,
    })
}

/// What its kind adds; `None` for a torrent whose choice of files makes no sense, and for an upload
/// if anything of it does. Other damaged fields fall back to a default, so a manifest checks the ones that make its plan first.
pub(crate) fn read_details(state: &Object, kind: DownloadKind) -> Option<Details> {
    let small = |key| state.small_count(key).unwrap_or(0);
    let large = |key| state.count(key).unwrap_or(0);
    Some(match kind {
        DownloadKind::Http => Details::Http(HttpDetails {
            requested_url: state.owned("requestedUrl"),
            peak_streams: small("peakStreams"),
            block_size: large("blockSizeBytes"),
            streams_per_network: state.get("streamsPerNetwork").map(read_streams),
            disk_limited: false,
            from_browser: state.owned("fromBrowser"),
        }),
        DownloadKind::Torrent => Details::Torrent(TorrentDetails {
            peak_peers: small("peakPeers"),
            piece_length: small("pieceLength"),
            files: read_files(state)?,
            folder: state.flag("folder") == Some(true),
            skipped_bytes: large("skippedBytes"),
            bytes_uploaded: large("bytesUploaded"),
            upload_speed: 0.0,
        }),
        DownloadKind::Telegram => Details::Telegram(TelegramDetails {
            peak_readers: small("peakReaders"),
            block_size: large("blockSizeBytes"),
        }),
        // Of these there are only uploads yet.
        DownloadKind::Ftp => {
            Details::Upload(Box::new(upload_record::read(state.object("upload")?)?))
        }
        DownloadKind::Nzb => {
            let files = state.list("nzbFiles").unwrap_or_default().iter();
            Details::Nzb(NzbDetails {
                peak_streams: small("peakStreams"),
                files: files.filter_map(read_nzb_file).collect(),
                missing_bytes: large("missingBytes"),
                from_backup: small("fromBackup"),
                backup_error: read_error(state.get("backupError")),
                server: state.owned("server").unwrap_or_default(),
                post_process: state.object("postProcess").map(|post| PostProcess {
                    stage: post.text("stage").and_then(stage_from),
                    percent: post
                        .count("percent")
                        .and_then(|percent| u8::try_from(percent).ok())
                        .filter(|percent| *percent <= 100),
                    repaired: post.flag("repaired") == Some(true),
                    unpacked: post.flag("unpacked") == Some(true),
                    unpacked_names: post.texts("unpackedNames"),
                    unpacked_files: post.texts("unpackedFiles"),
                    note: post.owned("note"),
                }),
            })
        }
    })
}

fn read_nzb_file(value: &Value) -> Option<NzbFile> {
    let file = value.as_object()?;
    Some(NzbFile {
        name: file.owned("name")?,
        bytes: file.count("bytes").unwrap_or(0),
        size: file.count("size"),
        articles: file.small_count("segments").unwrap_or(0),
        missing: file.small_count("missing").unwrap_or(0),
    })
}

/// Which of a torrent's files are chosen. `None` if it doesn't say, or names one that isn't there.
fn read_files(state: &Object) -> Option<FileChoice> {
    let files = state.object("files")?;
    choose_files(files.small_count("total")?, files.get("selected"))
}

/// The files at the indexes in `selected`, out of `total`; without it, every one.
pub(crate) fn choose_files(total: u32, selected: Option<&Value>) -> Option<FileChoice> {
    let Some(selected) = selected else {
        return FileChoice::all(total);
    };
    let indexes = selected.as_array()?.iter();
    let indexes: Vec<u32> = indexes
        .map(|index| count(index)?.try_into().ok())
        .collect::<Option<_>>()?;
    FileChoice::some(total, indexes)
}

/// A count out of range is as good as none: Auto.
pub(crate) fn read_streams(value: &Value) -> Streams {
    count(value)
        .and_then(|count| StreamCount::new(u32::try_from(count).ok()?))
        .map_or(Streams::Auto, Streams::Fixed)
}

/// Refuses numbers that would not read back, so that what is saved can always be restored.
pub(crate) fn check_sizes(info: &DownloadInfo) -> Result<(), Error> {
    if info.total_bytes > LARGEST_SAVED {
        return Err(Error::new(
            ErrorKind::InvalidRequest,
            "This file is too large to download",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_error_reads_back_as_itself() {
        for (name, kind) in ERROR_KINDS {
            let saved = write_error(&Error::new(kind, "why"));
            assert_eq!(saved["kind"], name);
            let read = read_error(Some(&saved)).unwrap();
            assert_eq!((read.kind(), read.detail()), (kind, "why"));
            let same = ERROR_KINDS.iter().filter(|(n, k)| *n == name || *k == kind);
            assert_eq!(same.count(), 1, "{name}");
        }
    }
}
