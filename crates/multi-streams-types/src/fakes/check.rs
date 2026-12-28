//! What must hold for every state the engine shows, and between one and the next (02, 3; 99, G19).

use std::collections::BTreeSet;

use crate::engine::Snapshot;
use crate::protocol::Direction;
use crate::state::{
    BlockStatus, Details, Download, DownloadInfo, DownloadStatus, FinishedDownload, Transfer,
};
use crate::upload::{UploadDetails, UploadStep, UploadTransfer};

/// What is wrong with `now`, and with how it came from `before`. Nothing, if all is well.
pub fn problems(before: Option<&Snapshot>, now: &Snapshot) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for download in &now.downloads {
        let id = download.id();
        if !seen.insert(id) {
            problems.push(format!("{id} is there twice"));
        }
        for problem in in_download(download) {
            problems.push(format!("{id}: {problem}"));
        }
        let was = before.and_then(|before| before.download(id));
        if let Some(was) = was {
            let (from, to) = (&was.info.status, &download.info.status);
            if from != to && !from.can_become(to) {
                problems.push(format!("{id} went from {from:?} to {to:?}"));
            }
            if download.info.total_paused_ms < was.info.total_paused_ms {
                problems.push(format!("{id} was paused for less than before"));
            }
        }
    }
    for entry in &now.history {
        let id = entry.info.id;
        if !seen.insert(id) {
            problems.push(format!("{id} is there twice"));
        }
        if !matches!(entry.info.status, DownloadStatus::Completed { .. }) {
            problems.push(format!("{id} is in the history as {:?}", entry.info.status));
        }
        if let Details::Upload(upload) = &entry.details {
            let found = of_the_users(&entry.info).into_iter();
            for problem in found.chain(in_finished_upload(entry, upload)) {
                problems.push(format!("{id}: {problem}"));
            }
        }
    }
    problems
}

fn in_download(download: &Download) -> Vec<String> {
    let mut problems = Vec::new();
    let mut say = |problem: String| problems.push(problem);
    let info = &download.info;
    let http = match &download.transfer {
        Transfer::Http(http) => http,
        Transfer::Upload(upload) => return in_upload(info, upload),
        _ => return vec!["neither a web download nor an upload".into()],
    };
    if info.direction != Direction::Download || info.destination_path.is_none() {
        say("a download that goes nowhere".into());
    }
    if info.bytes_sent != 0 || info.networks.iter().any(|n| n.bytes_sent != 0) {
        say("a download that sent something".into());
    }
    let is_downloading = matches!(info.status, DownloadStatus::Downloading);
    if info.total_bytes > 0 && info.bytes_downloaded > info.total_bytes {
        say(format!(
            "{} bytes of {}",
            info.bytes_downloaded, info.total_bytes
        ));
    }
    let in_blocks: u64 = http.blocks.iter().map(|block| block.downloaded()).sum();
    if in_blocks != info.bytes_downloaded {
        say(format!(
            "{} bytes, but {in_blocks} in blocks",
            info.bytes_downloaded
        ));
    }
    let by_networks: u64 = info.networks.iter().map(|n| n.bytes_downloaded).sum();
    if by_networks != info.bytes_downloaded {
        say(format!(
            "{} bytes, but {by_networks} by network",
            info.bytes_downloaded
        ));
    }
    let mut next = 0;
    for (at, block) in http.blocks.iter().enumerate() {
        if block.index != at || block.range.first() != next {
            say(format!("block {at} is out of place"));
        }
        next = block.range.first() + block.size().unwrap_or(0);
        if block.size().is_some_and(|size| block.downloaded() > size) {
            say(format!("block {at} is overfull"));
        }
        if block.is_completed() && block.size().is_some_and(|size| block.downloaded() != size) {
            say(format!("block {at} is complete, but not full"));
        }
        if block.status == BlockStatus::Downloading && !is_downloading {
            say(format!("block {at} is being fetched"));
        }
    }
    if info.total_bytes > 0 && next != info.total_bytes {
        say(format!("the blocks end at {next}"));
    }
    if !is_downloading {
        if http.streams.iter().any(|stream| stream.claim().is_some()) {
            say("a stream holds a block".into());
        }
        if info.speed != 0.0 || info.networks.iter().any(|n| n.speed != 0.0) {
            say(format!("a speed while {:?}", info.status));
        }
    }
    if matches!(info.status, DownloadStatus::Completed { .. })
        && info.bytes_downloaded != info.total_bytes
    {
        say("complete, but not whole".into());
    }
    problems
}

/// An upload offers no path to delete, recycle or publish.
fn of_the_users(info: &DownloadInfo) -> Option<String> {
    let is_safe = info.direction == Direction::Upload && info.destination_path.is_none();
    (!is_safe).then(|| "an upload with a file of its own on this computer".into())
}

fn in_finished_upload(entry: &FinishedDownload, upload: &UploadDetails) -> Vec<String> {
    let mut problems = in_files(upload);
    let mut say = |problem: &str| problems.push(problem.into());
    if entry.file.is_some() || !entry.downloaded_files.is_empty() || entry.file_missing {
        say("a finished upload with files of its own");
    }
    if upload.confirmed() != entry.info.total_bytes {
        say("complete, but the server hasn't all of it");
    }
    if upload.question.is_some() || upload.waiting.is_some() {
        say("complete, but it waits for something");
    }
    if upload
        .files
        .iter()
        .any(|file| file.step != UploadStep::Done)
    {
        say("complete, but a file isn't");
    }
    problems
}

/// What must hold for its files at any time.
fn in_files(upload: &UploadDetails) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    let mut partials = BTreeSet::new();
    for file in &upload.files {
        let at = file.index;
        let mut say = |problem: &str| problems.push(format!("file {at}: {problem}"));
        if !seen.insert(at) {
            say("it is sent twice");
        }
        if let Some(partial) = file.partial_path() {
            if partial == file.final_path() && !file.in_place {
                say("it is written under its final name");
            }
            if !partials.insert(partial) {
                say("two write to one unfinished file");
            }
        } else if file.sent_mark > 0 {
            say("it was sent before it had a name");
        }
        if file.confirmed > file.sent_mark || file.sent_mark > file.source.size {
            say("more is there than was sent, or than there is");
        }
        if file.compared_to > file.confirmed {
            say("more was compared than is there");
        }
        let is_done = file.step == UploadStep::Done;
        if is_done != file.result.is_some() {
            say("done and its result don't agree");
        }
        if file.step >= UploadStep::Renaming && file.confirmed != file.source.size {
            say("it gets its name, but isn't whole");
        }
    }
    if upload.progress.is_none() && upload.files.len() != 1 {
        problems.push("a single file, but not exactly one".into());
    }
    problems
}

fn in_upload(info: &DownloadInfo, transfer: &UploadTransfer) -> Vec<String> {
    let upload = &transfer.details;
    let mut problems = in_files(upload);
    problems.extend(of_the_users(info));
    let mut say = |problem: String| problems.push(problem);
    let is_running = matches!(info.status, DownloadStatus::Downloading);
    if upload.confirmed() != info.bytes_downloaded {
        let by_file = upload.confirmed();
        say(format!(
            "{} confirmed, but {by_file} by file",
            info.bytes_downloaded
        ));
    }
    let by_network: u64 = info.networks.iter().map(|n| n.bytes_downloaded).sum();
    if by_network != info.bytes_downloaded {
        say(format!(
            "{} confirmed, but {by_network} by network",
            info.bytes_downloaded
        ));
    }
    let sent: u64 = info.networks.iter().map(|n| n.bytes_sent).sum();
    if sent != info.bytes_sent {
        say(format!("{} sent, but {sent} by network", info.bytes_sent));
    }
    if info.bytes_downloaded.saturating_add(info.bytes_sent) > info.total_bytes {
        say("more sent than there is".into());
    }
    if !is_running {
        if info.bytes_sent != 0 {
            say(format!("bytes on their way while {:?}", info.status));
        }
        if transfer
            .streams
            .iter()
            .any(|stream| stream.claim().is_some())
        {
            say("a stream holds a file".into());
        }
        if info.speed != 0.0 || info.networks.iter().any(|n| n.speed != 0.0) {
            say(format!("a speed while {:?}", info.status));
        }
    }
    let mut writing = BTreeSet::new();
    for claim in transfer.streams.iter().filter_map(|stream| stream.claim()) {
        if !writing.insert(claim.block) {
            say(format!("two streams write file {}", claim.block));
        }
    }
    if upload.question.is_some() && is_running {
        say("it runs, and asks something".into());
    }
    if upload.waiting.is_some() && !matches!(info.status, DownloadStatus::Queued { .. }) {
        say(format!("it waits while {:?}", info.status));
    }
    if matches!(info.status, DownloadStatus::Completed { .. })
        && info.bytes_downloaded != info.total_bytes
    {
        say("complete, but not whole".into());
    }
    problems
}

/// A checker that finds nothing wrong with anything would be of no use.
#[cfg(test)]
#[test]
fn a_broken_state_is_caught() {
    use crate::error::Error;
    use crate::fakes::{download, finished};
    use crate::state::AttemptKind::Primary;
    use crate::state::{Claim, Stream, StreamStatus};

    let good = Snapshot {
        downloads: vec![download(1, 0), download(2, 1)],
        history: vec![finished(&download(3, 0))],
        ..Snapshot::default()
    };
    assert_eq!(problems(None, &good), [""; 0]);
    let catches = |what: &str, spoil: &dyn Fn(&mut Snapshot)| {
        let mut bad = good.clone();
        spoil(&mut bad);
        assert_eq!(problems(Some(&good), &bad).len(), 1, "{what}");
    };
    fn http(state: &mut Snapshot) -> &mut crate::state::HttpTransfer {
        match &mut state.downloads[0].transfer {
            Transfer::Http(http) => http,
            _ => panic!("not HTTP"),
        }
    }
    catches("twice", &|s| s.downloads[1] = s.downloads[0].clone());
    catches("in both", &|s| s.history[0].info.id = s.downloads[0].id());
    catches("unfinished in history", &|s| {
        s.history[0].info.status = DownloadStatus::Downloading;
    });
    catches("order of blocks", &|s| http(s).blocks[3].index = 4);
    catches("a missing block", &|s| drop(http(s).blocks.pop()));
    catches("fetched while paused", &|s| {
        s.downloads[0].info.status = DownloadStatus::Paused { since: 0 };
        http(s).blocks[0].status = BlockStatus::Downloading;
    });
    catches("a claim while paused", &|s| {
        s.downloads[0].info.status = DownloadStatus::Paused { since: 0 };
        let mut stream = Stream::new(crate::ids::StreamId(0), "a".into());
        stream.status = StreamStatus::Downloading(Claim {
            block: 0,
            kind: Primary,
        });
        http(s).streams = vec![stream];
    });
    catches("a speed while paused", &|s| {
        s.downloads[0].info.status = DownloadStatus::Paused { since: 0 };
        s.downloads[0].info.speed = 1.0;
    });
    // Bytes that no block and no network has: two counts are wrong.
    let mut bad = good.clone();
    bad.downloads[0].info.bytes_downloaded = 1;
    assert_eq!(problems(None, &bad).len(), 2);

    let mut failed = good.clone();
    failed.downloads[0].info.status = DownloadStatus::Failed {
        error: Error::other("x"),
        resumable: true,
    };
    let mut paused = good.clone();
    paused.downloads[0].info.status = DownloadStatus::Paused { since: 0 };
    assert_eq!(problems(Some(&failed), &paused).len(), 1);
    assert_eq!(problems(Some(&paused), &good).len(), 0);
}

#[cfg(test)]
#[test]
fn a_broken_upload_is_caught() {
    use crate::error::Error;
    use crate::fakes::{finished, upload};
    use crate::ids::StreamId;
    use crate::remote::RemoteName;
    use crate::state::{AttemptKind, Claim, DownloadNetwork, Stream, StreamStatus};
    use crate::upload::{Question, QuestionId, QuestionKind, WaitReason, Waiting};

    let network = DownloadNetwork {
        bytes_downloaded: 6,
        bytes_sent: 3,
        ..DownloadNetwork::new(
            &crate::state::NetworkInterface {
                id: "a".into(),
                device: String::new(),
                display_name: String::new(),
                addresses: Vec::new(),
                kind: Default::default(),
                mac: None,
            },
            true,
        )
    };
    let mut running = upload(1, 0);
    running.info.bytes_downloaded = 6;
    running.info.bytes_sent = 3;
    running.info.networks = vec![network];
    fn details(state: &mut Snapshot) -> &mut UploadDetails {
        match &mut state.downloads[0].transfer {
            Transfer::Upload(upload) => &mut upload.details,
            _ => panic!("not an upload"),
        }
    }
    fn past(state: &mut Snapshot) -> &mut UploadDetails {
        match &mut state.history[0].details {
            Details::Upload(upload) => upload,
            _ => panic!("not an upload"),
        }
    }
    let mut good = Snapshot {
        downloads: vec![running],
        history: vec![finished(&upload(2, 0))],
        ..Snapshot::default()
    };
    let file = &mut details(&mut good).files[0];
    file.partial_name = file.final_name.partial("abcd1234");
    (file.confirmed, file.sent_mark) = (6, 100);
    assert_eq!(problems(None, &good), [""; 0]);

    let catches = |what: &str, count: usize, spoil: &dyn Fn(&mut Snapshot)| {
        let mut bad = good.clone();
        spoil(&mut bad);
        let found = problems(Some(&good), &bad);
        assert_eq!(found.len(), count, "{what}: {found:?}");
    };
    let own = || Some(r"C:\Mine\file.bin".into());
    catches("a path to delete", 1, &|s| {
        s.downloads[0].info.destination_path = own();
    });
    catches("one in the history", 1, &|s| {
        s.history[0].info.destination_path = own();
    });
    catches("called a download", 1, &|s| {
        s.downloads[0].info.direction = Direction::Download;
    });
    catches("a file to recycle", 1, &|s| {
        s.history[0].file = Some(crate::identity::FileIdentity::new(1, 1));
    });
    catches("past the mark", 1, &|s| details(s).files[0].sent_mark = 5);
    catches("compared what isn't there", 1, &|s| {
        details(s).files[0].compared_to = 7;
    });
    catches("sent under the final name", 1, &|s| {
        let file = &mut details(s).files[0];
        file.partial_name = Some(file.final_name.clone());
    });
    catches("sent without a name", 1, &|s| {
        details(s).files[0].partial_name = None;
    });
    catches("renamed with a gap", 1, &|s| {
        details(s).files[0].step = UploadStep::Renaming;
    });
    catches("confirmed that adds up nowhere", 2, &|s| {
        s.downloads[0].info.bytes_downloaded = 5;
    });
    catches("sent that adds up nowhere", 1, &|s| {
        s.downloads[0].info.bytes_sent = 2;
    });
    catches("asks while it runs", 1, &|s| {
        details(s).question = Some(Question {
            id: QuestionId(1),
            file: None,
            kind: QuestionKind::PartMissing,
        });
    });
    catches("waits while it runs", 1, &|s| {
        details(s).waiting = Some(Waiting {
            reason: WaitReason::Server(Error::other("x")),
            since: 0,
        });
    });
    catches("on its way while paused", 1, &|s| {
        s.downloads[0].info.status = DownloadStatus::Paused { since: 0 };
    });
    catches("two writers", 1, &|s| {
        let Transfer::Upload(upload) = &mut s.downloads[0].transfer else {
            return;
        };
        upload.streams = [0, 1]
            .map(|id| {
                let mut stream = Stream::new(StreamId(id), "a".into());
                stream.status = StreamStatus::Downloading(Claim {
                    block: 0,
                    kind: AttemptKind::Primary,
                });
                stream
            })
            .into();
    });
    catches("two files, one partial", 2, &|s| {
        // As a folder would have them; for a single file the second is wrong too.
        let mut second = details(s).files[0].clone();
        second.index = 1;
        second.confirmed = 0;
        second.final_name = RemoteName::new("other").unwrap();
        details(s).files.push(second);
    });
    catches("done without a result", 1, &|s| {
        past(s).files[0].result = None
    });
    catches("finished with a gap", 3, &|s| {
        past(s).files[0].confirmed -= 1
    });
}
