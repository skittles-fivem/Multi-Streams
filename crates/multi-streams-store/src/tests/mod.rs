//! Tests of whole files in a folder of their own.

mod crash;
mod history;
mod hostile;
mod manifests;
mod old_manifests;
mod servers;
mod settings;
mod uploads;
mod usage;
mod waiting;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use multi_streams_testkit::folder::TestFolder;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::{FileIdentity, SavedFile};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::progress::{SavedBlocks, SavedColumn};
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{
    BrowserContext, BrowserCookie, Details, DownloadInfo, DownloadNetwork, DownloadStatus,
    FileChoice, FileValidators, HttpDetails, HttpSource, NetworkKind, NetworkStatus, NzbDetails,
    NzbFile, PostProcess, PostProcessStage, Secret, StartRequest, StartSource, Streams,
    TelegramDetails, TelegramMediaType, TorrentDetails,
};
use serde_json::Value;

use crate::secret::tests::FakeSecrets;
use crate::{Manifest, Publication, SavedIdentity, Store};

/// A new folder for one test, and the store in it.
pub struct Folder(TestFolder);

impl Folder {
    pub fn new() -> Self {
        Self(TestFolder::new())
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// As a launch opens it.
    pub fn store(&self) -> Store {
        self.store_with(&Arc::default())
    }

    pub fn store_with(&self, secrets: &Arc<FakeSecrets>) -> Store {
        let disk = Arc::new(crate::disk::SystemDisk);
        // Without the lock, as many tests have one open while they look at what the next finds.
        Store::on_disk(self.path(), secrets.clone(), disk).unwrap()
    }

    pub fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
        let path = self.at(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub fn text(&self, name: &str) -> String {
        fs::read_to_string(self.at(name)).unwrap()
    }

    pub fn json(&self, name: &str) -> Value {
        serde_json::from_str(&self.text(name)).unwrap()
    }

    /// Every file under it, by its path from here, with its contents.
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, folder: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, files);
                } else {
                    let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                    // The one a store holds locked can't be read, and is empty.
                    let bytes = if path.ends_with(crate::LOCK) {
                        Vec::new()
                    } else {
                        fs::read(&path).unwrap()
                    };
                    files.insert(name.replace('\\', "/"), bytes);
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(self.path(), self.path(), &mut files);
        files
    }

    pub fn names(&self) -> Vec<String> {
        self.files().into_keys().collect()
    }
}

pub fn net(id: &str) -> NetworkId {
    NetworkId::from(id)
}

pub fn id(n: u8) -> DownloadId {
    DownloadId::from_random_bytes([n; 16])
}

pub const MIB: u64 = 1024 * 1024;

fn network(id: &str, status: NetworkStatus) -> DownloadNetwork {
    DownloadNetwork {
        id: net(id),
        label: format!("Label of {id}"),
        kind: NetworkKind::Ethernet,
        status,
        bytes_downloaded: 1234,
        bytes_sent: 0,
        speed: 0.0,
        retries: 3,
        bytes_uploaded: 5,
        upload_speed: 0.0,
    }
}

pub fn info(id: DownloadId, status: DownloadStatus) -> DownloadInfo {
    DownloadInfo {
        id,
        direction: Direction::Download,
        url: "https://example.test/file.zip?key=1".into(),
        file_name: "file ☃.zip".into(),
        destination_path: Some(r"C:\Downloads\file ☃.zip".into()),
        total_bytes: 10 * MIB,
        bytes_downloaded: 4 * MIB + 1000,
        bytes_sent: 0,
        speed: 0.0,
        time_left_seconds: None,
        status,
        started_at: 1_766_800_000_000,
        total_paused_ms: 77,
        failed_at: None,
        scheduled: true,
        networks: vec![
            network("Wi-Fi", NetworkStatus::On),
            network("b", NetworkStatus::Off),
            network("c", NetworkStatus::Offline),
            network("d", NetworkStatus::Unreachable),
            network(
                "e",
                NetworkStatus::Failed(Error::new(ErrorKind::NoRoute, "No IPv6 here")),
            ),
            network("f", NetworkStatus::LimitReached),
        ],
        speed_history: [(net("Wi-Fi"), vec![1.5, 2.0]), (net("b"), vec![0.0, 7.0])].into(),
        peak_speed: Some(1e6),
    }
}

pub fn browser() -> BrowserContext {
    BrowserContext {
        cookies: vec![BrowserCookie {
            name: "session".into(),
            value: Secret::new("cookie-secret"),
            domain: "example.test".into(),
            host_only: true,
            path: "/".into(),
            secure: true,
        }],
        referer: Some("https://example.test/".into()),
        user_agent: Some("UA".into()),
        name: Some("Firefox".into()),
    }
}

fn manifest(id: DownloadId, details: Details, source: StartSource) -> Manifest {
    let info = info(id, DownloadStatus::Paused { since: 5 });
    Manifest {
        saved_at: 1_766_800_005_000,
        details,
        units: 3,
        progress: SavedBlocks {
            // Not in the alphabet's order, which must stay.
            columns: vec![
                SavedColumn {
                    network: net("Wi-Fi"),
                    bytes: Some(vec![3 * MIB, 1000, 0]),
                },
                SavedColumn {
                    network: net("Ethernet"),
                    bytes: Some(vec![MIB, 0, 0]),
                },
            ],
            complete: false,
        },
        missing: Vec::new(),
        partial_path: r"C:\Downloads\file ☃.zip.multi".into(),
        partial: Some(FileIdentity::new(5, u128::MAX - 4)),
        files: vec![
            SavedFile::Known(FileIdentity::new(5, u128::MAX - 2)),
            SavedFile::Written,
            SavedFile::NotWritten,
        ],
        publication: Some(Publication {
            path: r"C:\Downloads\file ☃.zip".into(),
            identity: Some(SavedIdentity::Exact(FileIdentity::new(
                u64::MAX,
                u128::MAX - 1,
            ))),
        }),
        request: StartRequest {
            url: info.url.clone(),
            destination_dir: r"C:\Downloads".into(),
            suggested_file_name: "file ☃.zip".into(),
            total_bytes: info.total_bytes,
            networks: vec![net("Wi-Fi"), net("Ethernet")],
            source,
        },
        custom_trackers: Vec::new(),
        info,
    }
}

pub fn http_manifest(id: DownloadId) -> Manifest {
    manifest(
        id,
        Details::Http(HttpDetails {
            requested_url: Some("https://example.test/get".into()),
            peak_streams: 9,
            block_size: 4 * MIB,
            streams_per_network: Some(Streams::fixed(64).unwrap()),
            disk_limited: false,
            from_browser: Some("Firefox".into()),
        }),
        StartSource::Http(HttpSource {
            requested_url: Some("https://example.test/get".into()),
            supports_ranges: true,
            validators: FileValidators {
                etag: Some("\"abc\"".into()),
                last_modified: Some("Sat, 27 Dec 2026 00:00:00 GMT".into()),
            },
            streams: Streams::fixed(64).unwrap(),
            browser: Some(browser()),
        }),
    )
}

pub fn torrent_manifest(id: DownloadId) -> Manifest {
    let files = FileChoice::some(5, [1, 3]).unwrap();
    let mut manifest = manifest(
        id,
        Details::Torrent(TorrentDetails {
            peak_peers: 4,
            piece_length: 4 * MIB as u32,
            files: files.clone(),
            folder: true,
            skipped_bytes: 12,
            bytes_uploaded: 34,
            upload_speed: 0.0,
        }),
        StartSource::Torrent {
            info_hash: "abcdef".into(),
            files,
        },
    );
    manifest.custom_trackers = vec!["udp://tracker.test:1".into()];
    manifest
}

pub fn telegram_manifest(id: DownloadId) -> Manifest {
    manifest(
        id,
        Details::Telegram(TelegramDetails {
            peak_readers: 2,
            block_size: 4 * MIB,
        }),
        StartSource::Telegram {
            message_id: -7,
            media: TelegramMediaType::Video,
        },
    )
}

pub fn nzb_manifest(id: DownloadId) -> Manifest {
    let mut manifest = manifest(
        id,
        Details::Nzb(NzbDetails {
            peak_streams: 8,
            files: vec![NzbFile {
                name: "a.rar".into(),
                bytes: 10 * MIB,
                size: Some(9 * MIB),
                articles: 3,
                missing: 1,
            }],
            missing_bytes: 2 * MIB,
            from_backup: 1,
            backup_error: Some(Error::new(ErrorKind::ConnectionRefused, "refused")),
            server: "news.example.test".into(),
            post_process: Some(PostProcess {
                stage: Some(PostProcessStage::Unpacking),
                percent: Some(40),
                repaired: true,
                unpacked: false,
                unpacked_names: vec!["movie".into()],
                unpacked_files: vec!["movie/movie.mkv".into()],
                note: Some("needs a password".into()),
            }),
        }),
        StartSource::Nzb {
            hash: "123abc".into(),
        },
    );
    manifest.missing = vec![2];
    manifest
}

/// One of each kind.
pub fn every_kind() -> [Manifest; 4] {
    [
        http_manifest(id(1)),
        torrent_manifest(id(2)),
        telegram_manifest(id(3)),
        nzb_manifest(id(4)),
    ]
}

/// Values no field takes, or that mean something odd.
pub fn odd_values() -> Vec<Value> {
    use serde_json::json;
    vec![
        json!(null),
        json!(true),
        json!(-1),
        json!(1.5),
        json!(f64::NAN),
        json!(1e300),
        json!(u64::MAX),
        json!(""),
        json!("text"),
        json!([]),
        json!([[-1], null, "x"]),
        json!({}),
        json!({ "a": -1, "b": { "c": [] } }),
    ]
}

#[test]
fn a_data_folder_needs_a_full_path_and_is_made() {
    use crate::Dpapi;
    for refused in ["Multi Streams", ""] {
        assert!(
            Store::new(Path::new(refused), Arc::new(Dpapi)).is_err(),
            "{refused}"
        );
    }
    // A new one is made, with nothing in it.
    let folder = Folder::new();
    let inner = folder.at(crate::DEFAULT_FOLDER_NAME);
    let store = Store::new(&inner, Arc::new(Dpapi)).unwrap();
    assert!(store.settings.load().notice.is_none());
    assert!(store.downloads.load().unwrap().manifests.is_empty());
    assert_eq!(
        folder.names(),
        [format!("{}/lock", crate::DEFAULT_FOLDER_NAME)]
    );
}
