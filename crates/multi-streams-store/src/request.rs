//! The request a download was started with, as a manifest keeps it. Its sign-in isn't here: it is
//! sealed apart.

use multi_streams_types::error::Error;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{
    DownloadKind, FileChoice, FileValidators, HttpSource, StartRequest, StartSource, Streams,
    TelegramMediaType,
};
use serde_json::Value;

use crate::json::{Fields, Object, names, path_text, put};
use crate::record::{choose_files, read_streams};

names!(media_name, media_from, TelegramMediaType,
    TelegramMediaType::Photo => "photo",
    TelegramMediaType::Video => "video",
    TelegramMediaType::Audio => "audio",
    TelegramMediaType::Voice => "voice",
    TelegramMediaType::Document => "document",
    TelegramMediaType::Animation => "animation",
    TelegramMediaType::Sticker => "sticker",
);

pub(crate) fn kind(source: &StartSource) -> DownloadKind {
    match source {
        StartSource::Http(_) => DownloadKind::Http,
        StartSource::Torrent { .. } => DownloadKind::Torrent,
        StartSource::Telegram { .. } => DownloadKind::Telegram,
        StartSource::Nzb { .. } => DownloadKind::Nzb,
    }
}

pub(crate) fn write(request: &StartRequest) -> Result<Object, Error> {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "url", Some(request.url.as_str()));
    put(
        out,
        "destinationDir",
        Some(path_text(&request.destination_dir)?),
    );
    put(
        out,
        "suggestedFileName",
        Some(request.suggested_file_name.as_str()),
    );
    put(out, "totalBytes", Some(request.total_bytes));
    let networks = request.networks.iter().map(NetworkId::as_str);
    put(out, "interfaceIds", Some(networks.collect::<Value>()));
    put(
        out,
        "kind",
        Some(crate::record::kind_name(kind(&request.source))),
    );
    match &request.source {
        StartSource::Http(http) => {
            put(out, "requestedUrl", http.requested_url.as_deref());
            put(out, "supportsRanges", Some(http.supports_ranges));
            put(out, "etag", http.validators.etag.as_deref());
            put(
                out,
                "lastModified",
                http.validators.last_modified.as_deref(),
            );
            put(out, "streamsPerNetwork", http.streams.picked());
        }
        StartSource::Torrent { info_hash, files } => {
            put(out, "infoHash", Some(info_hash.as_str()));
            put(out, "selectedFiles", files.selected());
        }
        StartSource::Telegram { message_id, media } => {
            put(out, "messageId", Some(*message_id));
            put(out, "mediaType", Some(media_name(*media)));
        }
        StartSource::Nzb { hash } => put(out, "nzbHash", Some(hash.as_str())),
    }
    Ok(object)
}

/// `files` is a torrent's choice as its state has it, which says how many files there are.
pub(crate) fn read(
    request: &Object,
    kind: DownloadKind,
    files: Option<&FileChoice>,
) -> Result<StartRequest, &'static str> {
    if request.text("kind").and_then(crate::record::kind_from) != Some(kind) {
        return Err("its request is for another kind of download");
    }
    let source = match kind {
        DownloadKind::Http => StartSource::Http(HttpSource {
            requested_url: request.owned("requestedUrl"),
            supports_ranges: request.flag("supportsRanges") == Some(true),
            validators: FileValidators {
                etag: request.owned("etag"),
                last_modified: request.owned("lastModified"),
            },
            streams: request
                .get("streamsPerNetwork")
                .map_or(Streams::Auto, read_streams),
            browser: None,
        }),
        DownloadKind::Torrent => StartSource::Torrent {
            info_hash: request.owned("infoHash").ok_or("it names no torrent")?,
            files: files
                .and_then(|files| choose_files(files.total(), request.get("selectedFiles")))
                .ok_or("its choice of files makes no sense")?,
        },
        DownloadKind::Telegram => StartSource::Telegram {
            message_id: request
                .get("messageId")
                .and_then(Value::as_i64)
                .and_then(|id| id.try_into().ok())
                .ok_or("it names no message")?,
            media: request
                .text("mediaType")
                .and_then(media_from)
                .ok_or("it names no kind of media")?,
        },
        DownloadKind::Nzb => StartSource::Nzb {
            hash: request.owned("nzbHash").ok_or("it names no NZB")?,
        },
        DownloadKind::Ftp => return Err("uploads can’t be read by this version yet"),
    };
    let networks = request.texts("interfaceIds").into_iter();
    Ok(StartRequest {
        url: request.owned("url").ok_or("its request has no link")?,
        destination_dir: request
            .full_path("destinationDir")
            .ok_or("its request has no folder")?,
        suggested_file_name: request.owned("suggestedFileName").unwrap_or_default(),
        total_bytes: request.count("totalBytes").unwrap_or(0),
        networks: networks.map(NetworkId::from).collect(),
        source,
    })
}
