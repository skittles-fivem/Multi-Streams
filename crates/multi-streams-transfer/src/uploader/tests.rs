//! The loop against the pretend server, with the rig in the manager's place: it saves what it is
//! told to, and only that is left after a kill. Everything is a thousandth of its real size, so that
//! small files go through marks, blocks and tails too.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use bytes::Bytes;
use multi_streams_net::fakes::{FakeLimits, network};
use multi_streams_testkit::Random;
use multi_streams_testkit::folder::TestFolder;
use multi_streams_types::engine::Snapshot;
use multi_streams_types::fakes::{FakeHashes, check};
use multi_streams_types::future::BoxFuture;
use multi_streams_types::remote::{ServerAddress, ServerSoftware};
use multi_streams_types::state::{Download, DownloadNetwork, DownloadStatus};
use multi_streams_types::transfer::{EventSink, Outbox, RunId};
use multi_streams_types::upload::{Checked, FolderProgress, PlannedFile, UploadResult};
use tokio::runtime::Runtime;

use super::*;
use crate::fakes::{FakeServer, Fault};
use crate::remote::{
    RemoteFile, RemoteFolder, RemoteInfo, RemoteSession, Remotes, Removable, Renamed, Source,
    WriteMode, WriterState, Written,
};
use crate::session::{SessionError, Sink};
use crate::upload::{UploadJob, UploadTimings};

mod cuts;
mod files;
mod kills;
mod rig;
mod runs;
mod tricks;

use rig::*;
use tricks::*;
