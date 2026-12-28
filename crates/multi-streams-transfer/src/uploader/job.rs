//! One file on its way: where it stands there, going on, the checks, and its name (08, 11).
//!
//! The server's word decides where it goes on, never our own count, and what is there is compared
//! with the user's file before anything is added to it. Every path that could begin from nothing
//! again, though something had been sent, ends in a question.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{RemoteName, RemotePath, ServerSoftware};
use multi_streams_types::upload::{
    BlockHash, CheckAgain, Checked, DataPorts, FileUpload, IfExists, QuestionKind, ResumePoint,
    SameSource, SourceFile, UploadResult, UploadStep,
};
use sha2::{Digest, Sha256};
use tokio::time::{sleep, timeout};

use super::feed::{Comparer, Feed, FeedParts, Local, save, sync};
use super::lane::{Got, Lane, Open, silent};
use super::shared::{Break, CheckOrder, Ending, Halt, Proven, Said, SendOrder, lock};
use crate::remote::{Checksum, RemoteInfo, Removable, Renamed, WriteMode, WriterState};
use crate::session::SessionError;

/// So many repairs of one file, and so many ends that weren't, before the user is asked.
const MOST_ROUNDS: u32 = 3;
/// So many sizes that all differ, and somebody else is writing.
const MOST_LOOKS: u32 = 30;
/// The highest number tried for "keep both".
const MOST_NAMES: u32 = 10_000;
/// Of an old writer nobody has seen the end of, nor its ports.
const UNKNOWN_PORTS: DataPorts = DataPorts {
    local: 0,
    remote: 0,
};
/// Kept in place of the hash of a block that has none any more.
const NO_HASH: BlockHash = [0; 32];

pub struct Job<'a> {
    lane: &'a mut Lane,
    /// Shared with what writes, which moves the mark, and what looks how far it is.
    file: Arc<Mutex<FileUpload>>,
    name: RemoteName,
    has_twin: bool,
    check_whole: bool,
    by_size: bool,
    start_again: bool,
    local: Option<Local>,
    /// The file as it is now, to go into the record once the server has the same.
    adopt: Option<SourceFile>,
    /// The session of a write that broke. It is kept until the server can be reached again, for proof
    /// that it is over. With it, whether the record says that its writer may be open.
    old: Option<(Open, bool)>,
    /// The server's run it was last sent to.
    run: u64,
    /// How the last writer ended is in the record: this process was there.
    was_there: bool,
    /// The server has surely run ever since we last looked.
    is_steady: bool,
    /// When the last session went, on purpose or with a writer still to be asked after.
    let_go: Option<Instant>,
    /// The first offset that this run of the server was sent.
    run_from: u64,
    /// The next write is the first to this run of the server.
    is_new_run: bool,
    /// It may have been, so that more is to be compared than its last part.
    may_have_restarted: bool,
    /// Of a finished file: no old connection is left.
    is_settled: bool,
    /// The furthest any byte of it was ever handed out.
    high: u64,
    /// The hashes vouch for our file up to here only; the rest is to be compared with the server.
    hashed_to: Option<u64>,
    /// A write ended elsewhere than it should have: compare all of it.
    in_doubt: bool,
    /// The partial's name was just seen to be free.
    is_free: bool,
    is_readable: bool,
    /// Of a finished file: the first byte there that isn't right.
    damaged_from: Option<u64>,
    /// The user has said that a finished file may be repaired.
    may_repair: bool,
    refused_to_go_on: bool,
    proven: Proven,
    rounds: u32,
    best: u64,
    /// What was compared at one time or another. Comparing the same again is no progress.
    compared: Option<Range<u64>>,
    /// How often its unfinished file's name was called taken.
    names_taken: u32,
    waits_for_source: bool,
    sent_over: Option<NetworkId>,
}

/// 8 letters or digits that no other upload has.
fn tag() -> String {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    // Each of these is seeded by the system's own random numbers.
    let mut number = RandomState::new().build_hasher().finish();
    let mut tag = String::new();
    for _ in 0..8 {
        tag.push(char::from(LETTERS[(number % 36) as usize]));
        number /= 36;
    }
    tag
}

impl<'a> Job<'a> {
    fn new(lane: &'a mut Lane, file: FileUpload, run: Option<u64>) -> Self {
        let now = lock(&lane.tools.runs).now();
        Self {
            lane,
            name: file.final_name.clone(),
            has_twin: false,
            check_whole: false,
            by_size: false,
            start_again: false,
            local: None,
            adopt: None,
            old: None,
            run: run.unwrap_or(now),
            was_there: run.is_some(),
            is_steady: false,
            let_go: None,
            run_from: 0,
            is_new_run: true,
            may_have_restarted: false,
            is_settled: false,
            high: file.sent_mark,
            hashed_to: None,
            in_doubt: false,
            is_free: false,
            is_readable: true,
            damaged_from: None,
            may_repair: !file.in_place || file.step == UploadStep::Sending,
            refused_to_go_on: false,
            proven: Proven::default(),
            rounds: 0,
            best: file.confirmed,
            compared: None,
            names_taken: 0,
            waits_for_source: false,
            sent_over: None,
            file: Arc::new(Mutex::new(file)),
        }
    }

    pub fn to_send(lane: &'a mut Lane, order: SendOrder) -> Self {
        let mut file = order.file;
        // As it is written at a pause: nothing was handed out that the server doesn't have.
        let is_clean = file.sent_mark == file.confirmed && file.confirmed < file.source.size;
        let is_known = order.run.is_some() || is_clean || file.step > UploadStep::Sending;
        if file.sent_mark > 0 && !is_known {
            // Nobody saw how the last connection ended.
            file.old_writer.get_or_insert(UNKNOWN_PORTS);
        }
        Self {
            name: base_name(&order.name, &file.final_name),
            has_twin: order.has_twin,
            check_whole: order.check_whole,
            by_size: order.by_size,
            start_again: order.start_again,
            ..Self::new(lane, file, order.run)
        }
    }

    pub fn to_check(lane: &'a mut Lane, order: CheckOrder) -> Self {
        Self {
            check_whole: order.how.whole,
            ..Self::new(lane, order.file, Some(order.run))
        }
    }

    pub fn run(&self) -> u64 {
        self.run
    }

    fn record(&self) -> MutexGuard<'_, FileUpload> {
        lock(&self.file)
    }

    fn size(&self) -> u64 {
        self.record().source.size
    }

    /// What is written to.
    fn there(&self) -> Result<RemotePath, Halt> {
        self.record().partial_path().ok_or(Halt::Again)
    }

    /// Shows the record as it is.
    fn show(&self) {
        self.lane.say(Said::File {
            file: Box::new(self.record().clone()),
            by: self.sent_over.clone(),
            saved: None,
        });
    }

    /// Has it on the disk before anything else.
    async fn save(&mut self) -> Result<(), Halt> {
        save(&self.lane.worker, self.lane.attempt, &self.file).await
    }

    pub async fn send_file(&mut self) -> Ending {
        loop {
            let halt = match self.attempt().await {
                Ok(()) => return Ending::Done,
                Err(halt) => halt,
            };
            if let Some(ending) = self.deal_with(halt).await {
                return ending;
            }
        }
    }

    async fn deal_with(&mut self, halt: Halt) -> Option<Ending> {
        match &halt {
            // One such answer can be passing. Nothing was sent to it.
            Halt::Lost(SessionError::Final(error)) if error.kind() == ErrorKind::CannotResume => {
                if self.refused_to_go_on {
                    return Some(Ending::Ask(QuestionKind::CannotResume));
                }
                self.refused_to_go_on = true;
                self.let_go = Some(Instant::now());
                let again = SessionError::Busy {
                    error: error.clone(),
                    retry_after: None,
                };
                let path = self.record().source.path.clone();
                return self.lane.after(Halt::Lost(again), &path).await;
            }
            Halt::Source(_) => (self.local, self.waits_for_source) = (None, true),
            Halt::Lost(SessionError::Final(_)) => {}
            // The server may be going down with it.
            Halt::Lost(_) | Halt::Off(_) if self.old.is_none() && self.let_go.is_none() => {
                self.is_steady = false;
            }
            _ => {}
        }
        let path = self.record().source.path.clone();
        self.lane.after(halt, &path).await
    }

    async fn attempt(&mut self) -> Result<(), Halt> {
        self.open_source().await?;
        self.connect().await?;
        if self.record().partial_path().is_none() {
            self.choose_name().await?;
        }
        let there = match self.is_free {
            true => None,
            false => self.size_there().await?,
        };
        let step = self.record().step;
        let (size, mark) = (self.size(), self.record().sent_mark);
        match there {
            None if step == UploadStep::Renaming => self.find_renamed().await?,
            None if (mark == 0 || !self.had_some()) && !self.record().in_place => {
                self.send(0, 0, WriteMode::Create).await?;
            }
            None => return Err(Halt::Ask(QuestionKind::PartMissing)),
            Some(there) => {
                let from = self.judge(there).await?;
                if let Some(now) = self.adopt.take() {
                    self.record().source = now;
                    self.hashed_to = None;
                }
                if from < size {
                    let how = match from {
                        0 => WriteMode::StartAgain,
                        from => WriteMode::GoOn { from },
                    };
                    self.send(from, there, how).await?;
                }
            }
        }
        let checked = self.check().await?;
        self.rename().await?;
        {
            let mut file = self.record();
            file.result = Some(file.result_with(checked));
            file.step = UploadStep::Done;
        }
        self.show();
        Ok(())
    }

    // --- the user's file ------------------------------------------------------------------------

    async fn open_source(&mut self) -> Result<(), Halt> {
        if self.local.is_some() {
            return Ok(());
        }
        let was = self.record().source.clone();
        let opened = Local::open(was.path.clone(), self.lane.worker.clone());
        let opened = self.lane.watch.unless(opened).await?;
        let local = opened.map_err(|error| match error.kind() {
            ErrorKind::SourceMissing | ErrorKind::SourceInUse => Halt::Source(error),
            _ => Halt::Fail(error),
        })?;
        if std::mem::take(&mut self.waits_for_source) {
            self.lane.say(Said::HasSource);
        }
        let now = local.info().clone();
        if self.start_again {
            self.begin_again(now).await?;
            self.local = Some(local);
            return Ok(());
        }
        let is_sent = self.record().sent_mark > 0;
        match was.compare(&now) {
            SameSource::Yes => {}
            // Nothing of the old one is anywhere, so what is there now is what is meant.
            _ if !is_sent && !self.record().in_place => self.record().source = now,
            SameSource::No => return Err(Halt::Ask(QuestionKind::SourceChanged)),
            SameSource::CompareHashes => {
                let same_to = self.compare_hashes(&local).await?;
                self.hashed_to = Some(same_to);
                self.adopt = Some(now);
            }
        }
        self.local = Some(local);
        Ok(())
    }

    /// Compares what was hashed as it was sent with the file as it is now. Up to where that goes, as
    /// the last blocks before a crash can have no hash.
    async fn compare_hashes(&mut self, local: &Local) -> Result<u64, Halt> {
        let index = self.record().index;
        let size = self.size();
        let block = self.lane.tools.sizes.block;
        let hashes = self.lane.tools.hashes.clone();
        let hashes = self
            .lane
            .watch
            .unless(local.run(move |_| hashes.read(index)));
        let hashes = hashes.await?.map_err(Halt::FailAll)?;
        let mut same_to = 0;
        for hash in hashes.into_iter().take_while(|hash| *hash != NO_HASH) {
            if same_to >= size {
                break;
            }
            let end = (same_to + block).min(size);
            let read = self.lane.tools.sizes.read;
            let now = local.run(move |source| {
                let mut hasher = Sha256::new();
                let mut data = vec![0; read as usize];
                let mut at = same_to;
                while at < end {
                    let part = &mut data[..read.min(end - at) as usize];
                    let size = source.read_at(at, part)?;
                    if size == 0 {
                        break;
                    }
                    hasher.update(&part[..size]);
                    at += size as u64;
                }
                Ok(BlockHash::from(hasher.finalize()))
            });
            let now = self.lane.watch.unless(now).await?.map_err(Halt::Source)?;
            if now != hash {
                return Err(Halt::Ask(QuestionKind::SourceChanged));
            }
            same_to = end;
        }
        Ok(same_to)
    }

    /// Everything from the start, in a new unfinished file: the user said so. The old one stays.
    async fn begin_again(&mut self, source: SourceFile) -> Result<(), Halt> {
        let index = self.record().index;
        let hashes = self.lane.tools.hashes.clone();
        let forgotten = tokio::task::spawn_blocking(move || {
            // They may be of another version of the file.
            for block in 0..hashes.read(index)?.len() {
                hashes.put(index, block as u64, &NO_HASH)?;
            }
            hashes.sync()
        });
        let forgotten = forgotten.await;
        let forgotten = forgotten.unwrap_or_else(|_| Err(Error::other("Saving the hashes failed")));
        forgotten.map_err(Halt::FailAll)?;
        let fresh = {
            let old = self.record();
            FileUpload::new(
                old.index,
                source,
                old.folder.clone(),
                old.final_name.clone(),
                old.if_exists,
            )
        };
        *self.record() = fresh;
        self.start_again = false;
        self.may_repair = true;
        (self.old, self.adopt, self.hashed_to) = (None, None, None);
        (self.high, self.best, self.run_from) = (0, 0, 0);
        (self.in_doubt, self.may_have_restarted) = (false, false);
        self.proven.clear();
        self.show();
        Ok(())
    }

    fn local(&self) -> Result<Local, Halt> {
        self.local.clone().ok_or(Halt::Again)
    }

    // --- the server -----------------------------------------------------------------------------

    /// Has a session, and knows afterwards what that says about an old writer. Whether the server has
    /// surely run all along: if not, what is there has to be judged again.
    async fn connect(&mut self) -> Result<bool, Halt> {
        let got = self.lane.connect().await?;
        let run = self.lane.open()?.run;
        let is_sent = self.record().sent_mark > 0;
        let mut is_steady = self.is_steady || !is_sent;
        if got == Got::TheSame && is_steady {
            (self.is_steady, self.run) = (true, run);
            return Ok(true);
        }
        let patience = self.lane.tools.timings.old_writer;
        // No console starts again in so short a time.
        is_steady &= self.let_go.is_none_or(|at| at.elapsed() < patience);
        if run != self.run {
            // That it was started again is certain, and so is the end of all old connections.
            let mut file = self.record();
            file.old_writer = None;
            file.restart_seen |= is_sent;
            drop(file);
            (self.run, self.old, is_steady) = (run, None, false);
        } else if let Some((mut old, is_marked)) = self.old.take() {
            let settling = old.session.settle(Instant::now() + patience);
            let settling = timeout(patience + Duration::from_secs(1), settling);
            let settled = self.lane.watch.unless(settling).await?;
            let settled = settled.unwrap_or(WriterState::MayBeOpen(UNKNOWN_PORTS));
            is_steady &= self.settled(settled, is_marked);
        }
        self.let_go = None;
        self.is_steady = true;
        if !is_steady && is_sent {
            // What is known only from having been sent there may be gone.
            let from = self.run_from;
            let mut file = self.record();
            file.suspect_from = Some(file.suspect_from.map_or(from, |was| was.min(from)));
            file.compared_to = file.compared_to.min(from);
            drop(file);
            self.proven.clear();
            (self.may_have_restarted, self.is_new_run) = (true, true);
        }
        self.show();
        Ok(is_steady || !is_sent)
    }

    /// Notes how a writer ended. Whether it is surely over. `is_marked`: the record says that it may
    /// not be.
    fn settled(&mut self, state: WriterState, is_marked: bool) -> bool {
        let mut file = self.record();
        match state {
            WriterState::Gone if is_marked => file.old_writer = None,
            WriterState::Gone => {}
            WriterState::MayBeOpen(ports) => file.old_writer = Some(ports),
        }
        state == WriterState::Gone
    }

    /// Finds a name that is free for as long as it isn't finished, and settles its last one.
    async fn choose_name(&mut self) -> Result<(), Halt> {
        loop {
            let (path, if_exists) = {
                let file = self.record();
                (file.final_path(), file.if_exists)
            };
            if self.lane.is_free(&path).await? {
                break;
            }
            let Some(taken) = self.lane.stat(&path).await? else {
                break;
            };
            match if_exists {
                IfExists::Replace if !taken.is_folder => break,
                IfExists::KeepBoth => self.next_name().await?,
                IfExists::Skip => return Err(Halt::Skip),
                IfExists::Ask | IfExists::Replace => return Err(self.name_taken(&taken)),
            }
        }
        for _ in 0..MOST_ROUNDS {
            let Some(name) = self.record().final_name.partial(&tag()) else {
                break;
            };
            let path = self.record().folder.join(name.clone());
            if self.lane.is_free(&path).await? {
                // Saved with the first mark, right before anything is made there.
                self.record().partial_name = Some(name);
                self.is_free = true;
                return Ok(());
            }
        }
        Err(Halt::Fail(Error::other(
            "No free name for the unfinished file",
        )))
    }

    fn name_taken(&self, taken: &RemoteInfo) -> Halt {
        Halt::Ask(QuestionKind::NameTaken {
            name: self.record().final_name.clone(),
            is_folder: taken.is_folder,
            size: (!taken.is_folder).then_some(taken.size),
            modified: taken.modified,
        })
    }

    /// Takes the next numbered name that is free.
    async fn next_name(&mut self) -> Result<(), Halt> {
        for number in 1..MOST_NAMES {
            let name = self.name.numbered(number);
            let path = self.record().folder.join(name.clone());
            if self.lane.is_free(&path).await? {
                self.record().final_name = name;
                return Ok(());
            }
        }
        Err(Halt::Fail(Error::remote_exists(&self.name)))
    }

    /// How much of it is there, once two looks agree.
    async fn size_there(&mut self) -> Result<Option<u64>, Halt> {
        let path = self.there()?;
        let timings = self.lane.tools.timings;
        let is_renaming = self.record().step == UploadStep::Renaming;
        let is_sent = self.record().sent_mark > 0;
        // Some servers hide it for a while. A console's don't, and one that surely had nothing yet was
        // most likely never made.
        let software = self.lane.open()?.session.greeting().software.clone();
        let waits = match software == ServerSoftware::Unknown || self.had_some() {
            true => &timings.missing[..],
            false => &[timings.settle][..],
        };
        let mut missing = waits.iter();
        let mut last = None;
        for _ in 0..MOST_LOOKS {
            match self.lane.stat(&path).await? {
                None if !is_sent || is_renaming => return Ok(None),
                None => match missing.next() {
                    Some(wait) => {
                        self.lane.watch.sleep(*wait).await?;
                        last = None;
                    }
                    None => return Ok(None),
                },
                Some(there) if there.is_folder => {
                    return Err(Halt::Ask(QuestionKind::PartChanged));
                }
                Some(there) if last == Some(there.size) => return Ok(last),
                Some(there) => {
                    last = Some(there.size);
                    self.lane.watch.sleep(timings.settle).await?;
                }
            }
        }
        let text = "Something else is still writing to the unfinished file";
        let error = Error::new(ErrorKind::ConnectionInterrupted, text);
        Err(Halt::Lost(SessionError::Connection(error)))
    }

    /// Whether the server surely had some of it once. The first mark is saved before the file is made
    /// there, so by itself it says nothing.
    fn had_some(&self) -> bool {
        let file = self.record();
        file.confirmed > 0 || file.sent_mark > self.lane.tools.sizes.mark
    }

    /// Where to go on, with so many bytes there. At the size of the file if it is all there.
    async fn judge(&mut self, there: u64) -> Result<u64, Halt> {
        let size = self.size();
        let file = self.record().clone();
        if there > file.sent_mark || there > size {
            return Err(Halt::Ask(QuestionKind::PartChanged));
        }
        if file.sent_mark == 0 && !self.was_there {
            // It was opened before the end, and nobody saw what became of that connection.
            self.record().old_writer.get_or_insert(UNKNOWN_PORTS);
        }
        if there < size && !self.may_repair {
            return Err(Halt::Ask(QuestionKind::DamagedLater));
        }
        if there == 0 && size > 0 {
            // Nothing is lost by beginning at 0, but for what the server once had.
            return match self.had_some() {
                true => Err(Halt::Ask(QuestionKind::PartMissing)),
                false => Ok(0),
            };
        }
        {
            let mut file = self.record();
            file.confirmed = match file.rewriting {
                true => file.confirmed.min(there),
                false => there,
            };
            file.compared_to = file.compared_to.min(file.confirmed);
            file.step = match there < size {
                true => UploadStep::Sending,
                false => file.step.min(UploadStep::Checking),
            };
        }
        if there > self.best {
            self.best = there;
            self.rounds = 0;
            self.lane.moved();
        }
        self.show();
        let from = match self.prove(there).await {
            Err(Halt::Unreadable) => self.by_size_only(there)?,
            from => from?,
        };
        if from < size {
            // Reading ended with its session, if there was a difference.
            self.session_again().await?;
            let can = self.lane.open()?.session.can_go_on_at(from, there);
            return match can.filter(|at| *at > 0) {
                Some(at) => Ok(at.min(from)),
                None => Err(Halt::Ask(QuestionKind::CannotResume)),
            };
        }
        Ok(size)
    }

    /// Nobody may read what is there.
    fn by_size_only(&mut self, there: u64) -> Result<u64, Halt> {
        self.is_readable = false;
        let file = self.record().clone();
        // As far as nothing speaks against it.
        let mut from = there;
        if file.rewriting {
            from = from.min(file.resume_points.last().map_or(0, |point| point.from));
        }
        if let Some(hashed_to) = self.hashed_to {
            from = from.min(hashed_to);
        }
        if from == file.source.size {
            return Ok(from);
        }
        if !self.by_size {
            return Err(Halt::Ask(QuestionKind::CannotReadBack));
        }
        if self.in_doubt {
            return Err(Halt::Ask(QuestionKind::KeepsChanging));
        }
        match from {
            0 => Err(Halt::Ask(QuestionKind::CannotResume)),
            from => Ok(from),
        }
    }

    /// Shows that what is there is ours, and gives where that ends.
    async fn prove(&mut self, there: u64) -> Result<u64, Halt> {
        if !self.is_readable {
            return Err(Halt::Unreadable);
        }
        let sizes = self.lane.tools.sizes;
        let file = self.record().clone();
        let tail = match self.may_have_restarted {
            true => sizes.tail_after_restart,
            false => sizes.tail,
        };
        let mut start = there;
        if file.rewriting {
            // From there on it may still be what was wrong before.
            let from = file.resume_points.last().map_or(0, |point| point.from);
            start = start.min(from);
        }
        start = start.saturating_sub(tail);
        if let Some(hashed_to) = self.hashed_to {
            start = start.min(hashed_to);
        }
        if self.in_doubt {
            start = 0;
        }
        let from = match self.compare(start, there).await? {
            None => there,
            Some(difference) => {
                if !self.may_repair {
                    return Err(Halt::Ask(QuestionKind::DamagedLater));
                }
                if self.may_have_restarted {
                    // Good data can follow a gap.
                    self.good_end(start, difference, file.suspect_from).await?
                } else {
                    self.count_round()?;
                    self.good_end(start, difference, None).await?
                }
            }
        };
        self.clear_suspect(there);
        (self.in_doubt, self.may_have_restarted) = (false, false);
        let mut file = self.record();
        if from == there {
            file.rewriting = false;
            file.confirmed = there;
            file.compared_to = there;
        } else {
            file.confirmed = from;
            file.compared_to = from;
            file.rewriting = true;
            file.step = UploadStep::Sending;
        }
        drop(file);
        self.show();
        Ok(from)
    }

    /// If all since the first doubtful byte was read back by now, there is no doubt left.
    fn clear_suspect(&mut self, there: u64) {
        let suspect = self.record().suspect_from;
        if let Some(from) = suspect
            && self.proven.end_of(from) >= there
        {
            self.record().suspect_from = None;
        }
    }

    fn count_round(&mut self) -> Result<(), Halt> {
        self.rounds += 1;
        match self.rounds > MOST_ROUNDS {
            true => Err(Halt::Ask(QuestionKind::KeepsChanging)),
            false => Ok(()),
        }
    }

    /// The end of what is surely good, with the first difference after `start` known.
    async fn good_end(
        &mut self,
        mut start: u64,
        mut difference: u64,
        suspect: Option<u64>,
    ) -> Result<u64, Halt> {
        if let Some(from) = suspect.filter(|from| *from < start) {
            if let Some(earlier) = self.compare(from, start).await? {
                difference = earlier;
            }
            start = from;
        }
        let sizes = self.lane.tools.sizes;
        while difference - start < sizes.enough {
            if start == 0 {
                return Err(Halt::Ask(QuestionKind::PartChanged));
            }
            let back = start.saturating_sub(sizes.block);
            if let Some(earlier) = self.compare(back, start).await? {
                difference = earlier;
            }
            start = back;
        }
        Ok(difference)
    }

    /// Compares a stretch there with the user's file, and gives the first difference.
    async fn compare(&mut self, from: u64, to: u64) -> Result<Option<u64>, Halt> {
        let from = self.proven.end_of(from);
        if from >= to {
            return Ok(None);
        }
        self.session_again().await?;
        let (path, local) = (self.there()?, self.local()?);
        let (tools, watch) = (self.lane.tools.clone(), self.lane.watch.clone());
        let open = self.lane.open()?;
        let network = open.network.clone();
        let mut comparer = Comparer {
            tools: &tools,
            watch: &watch,
            network: &network,
            local: &local,
            at: from,
            end: to,
            difference: None,
            why: None,
            ahead: Bytes::new(),
        };
        let read = open.session.read_back(&path, from..to, &mut comparer);
        let read = watch.unless(read).await;
        let (at, difference, why) = (comparer.at, comparer.difference, comparer.why);
        if at > from {
            self.proven.add(from, at);
            let was = self.compared.clone().unwrap_or(from..from);
            if from < was.start || at > was.end {
                self.compared = Some(from.min(was.start)..at.max(was.end));
                self.lane.moved();
            }
        }
        if let Some(why) = why {
            self.let_go_of_session();
            return Err(why);
        }
        if difference.is_some() {
            self.let_go_of_session();
            return Ok(difference);
        }
        match read? {
            Ok(()) if at == to => Ok(None),
            Ok(()) => {
                let text = "The server gave back less than it says there is";
                Err(Halt::Lost(SessionError::WrongAnswer(Error::other(text))))
            }
            Err(SessionError::Final(error)) if error.kind() == ErrorKind::RemoteDenied => {
                Err(Halt::Unreadable)
            }
            Err(error) => Err(Halt::Lost(error)),
        }
    }

    /// Our own choice: a read was broken off, and its session with it.
    fn let_go_of_session(&mut self) {
        if self.lane.drop_session().is_some() {
            self.let_go = Some(Instant::now());
        }
    }

    /// A session in place of one that was let go of. If the server may have changed meanwhile, all
    /// has to be judged again.
    async fn session_again(&mut self) -> Result<(), Halt> {
        if self.lane.session.is_some() {
            return Ok(());
        }
        match self.connect().await? {
            true => Ok(()),
            false => Err(Halt::Again),
        }
    }

    // --- sending --------------------------------------------------------------------------------

    /// Sends the rest, from there on. When it returns, the server has as many bytes as the file.
    async fn send(&mut self, from: u64, there: u64, how: WriteMode) -> Result<(), Halt> {
        self.session_again().await?;
        self.is_free = false;
        let tools = self.lane.tools.clone();
        let path = self.there()?;
        let old_mark = self.record().sent_mark;
        if how != WriteMode::Create {
            sync(&tools, &self.lane.worker).await?;
            let now = self.lane.stat(&path).await?.map(|now| now.size);
            if now != Some(there) {
                return Err(Halt::Again);
            }
            {
                let mut file = self.record();
                file.rewriting = from < there;
                let up_to = self.high.max(there);
                match file.resume_points.last_mut() {
                    Some(last) if last.from == from => {
                        last.old_writer_up_to = last.old_writer_up_to.max(up_to);
                    }
                    _ => file.resume_points.push(ResumePoint {
                        from,
                        old_writer_up_to: up_to,
                        checked: false,
                    }),
                }
                // What is written now can bring back what they had made sure of.
                let margin = tools.sizes.margin;
                let may_be_cut = file.old_writer.is_some();
                for point in &mut file.resume_points {
                    point.checked &= !may_be_cut && point.old_writer_up_to + margin <= from;
                }
                let mark = (from + tools.sizes.mark).min(file.source.size);
                file.sent_mark = file.sent_mark.max(mark);
                file.step = UploadStep::Sending;
                file.confirmed = from;
                file.compared_to = file.compared_to.min(from);
            }
            self.save().await?;
        } else {
            // The name and the first mark in one, as many small files wait for nothing so much as for
            // the disk.
            {
                let mut file = self.record();
                file.sent_mark = tools.sizes.mark.min(file.source.size);
            }
            self.save().await?;
        }
        let (local, network) = (self.local()?, self.lane.open()?.network.clone());
        self.sent_over = Some(network.clone());
        self.proven.clear();
        let mut feed = Feed::new(FeedParts {
            tools: tools.clone(),
            worker: self.lane.worker.clone(),
            attempt: self.lane.attempt,
            watch: self.lane.watch.clone(),
            network: network.clone(),
            local,
            file: self.file.clone(),
            counts: self.lane.counts.clone(),
            from,
        });
        if std::mem::take(&mut self.is_new_run) {
            self.run_from = from;
        }
        let written = {
            // Up to its old end, a size proves nothing.
            let looking = self.look_now_and_then(&path, &network, from, there);
            let open = self.lane.session.as_mut().ok_or(Halt::Again)?;
            let write = open.session.write(&path, how, &mut feed);
            let mut watch = self.lane.watch.clone();
            // It ends by itself when it is told to, but not if the network is gone.
            let given_up = async {
                let why = watch.broken_off().await;
                let patience = match why {
                    Break::Cut => Duration::ZERO,
                    Break::Stop | Break::Leave => tools.timings.pause,
                };
                sleep(patience).await;
            };
            tokio::select! {
                biased;
                written = write => Some(written),
                () = given_up => None,
                () = looking => None,
            }
        };
        feed.finish().await;
        let (at, why) = (feed.at(), feed.why.take());
        drop(feed);
        self.high = self.high.max(at);
        if how == WriteMode::Create && at == 0 {
            // Nothing was handed out.
            self.record().sent_mark = old_mark;
        }
        self.after_write(from, at, how, written, why).await
    }

    /// Looks over a second session how far it has come. A size is all it asks for, so no two write.
    fn look_now_and_then(
        &self,
        path: &RemotePath,
        network: &NetworkId,
        from: u64,
        old_size: u64,
    ) -> impl Future<Output = ()> + Send + use<> {
        let (tools, file) = (self.lane.tools.clone(), self.file.clone());
        let (counts, worker) = (self.lane.counts.clone(), self.lane.worker.clone());
        let (attempt, path, network) = (self.lane.attempt, path.clone(), network.clone());
        async move {
            let mut second = None;
            loop {
                sleep(tools.timings.progress).await;
                if second.is_none() {
                    let deadline = Instant::now() + tools.timings.connect;
                    second = match tools.remotes.open(&network, deadline).await {
                        Ok(session) => Some(session),
                        Err(error) => {
                            if let SessionError::Login(error) = error {
                                // Nor does anyone else try it again before the user was asked.
                                lock(&tools.runs).login_refused = Some(error);
                            }
                            None
                        }
                    };
                }
                let Some(session) = &mut second else {
                    // It may allow no second one. This is only for showing.
                    std::future::pending::<()>().await;
                    return;
                };
                let seen = match timeout(tools.timings.stall, session.stat(&path)).await {
                    Ok(Ok(Some(seen))) => seen.size,
                    _ => {
                        // Most likely the line is broken for the first one too. A login now, while that
                        // one still seems to be in, could be refused without telling why, and the
                        // password would be tried twice.
                        second = None;
                        sleep(tools.timings.connect).await;
                        continue;
                    }
                };
                {
                    let mut file = lock(&file);
                    let is_new = seen > old_size && seen <= counts.up_to();
                    if !is_new || seen < from || seen <= file.confirmed {
                        continue;
                    }
                    if seen == file.sent_mark && seen < file.source.size {
                        // It waits there for the next mark. Were this saved, it would read as if the
                        // connection had ended well: see [`Job::to_send`].
                        continue;
                    }
                    file.confirmed = seen;
                    file.rewriting = false;
                }
                let said = Said::File {
                    file: Box::new(lock(&file).clone()),
                    by: Some(network.clone()),
                    saved: None,
                };
                worker.send(attempt, said);
            }
        }
    }

    async fn after_write(
        &mut self,
        from: u64,
        at: u64,
        how: WriteMode,
        written: Option<Result<crate::remote::Written, SessionError>>,
        why: Option<Halt>,
    ) -> Result<(), Halt> {
        let timings = self.lane.tools.timings;
        let off = self.lane.watch.now();
        let is_good = matches!(written, Some(Ok(_) | Err(SessionError::Final(_))));
        if !is_good && off != Some(Break::Stop) {
            // Whether that connection is really over can only be found out once the network is back.
            // Until then it isn't known, and if we stop first, that is what is saved.
            let old = self.lane.drop_session();
            let is_marked = self.record().old_writer.is_none();
            self.record().old_writer.get_or_insert(UNKNOWN_PORTS);
            self.old = old.map(|old| (old, is_marked));
            self.let_go = Some(Instant::now());
            self.show();
            let error = match written {
                Some(Err(error)) => error,
                _ => silent(),
            };
            return Err(match (why, off) {
                (Some(why), _) => why,
                (None, Some(off)) => Halt::Off(off),
                (None, None) => Halt::Lost(error),
            });
        }
        let patience = match off {
            Some(_) => timings.pause,
            None => timings.reply,
        };
        let settled = {
            let open = self.lane.open()?;
            let settling = open.session.settle(Instant::now() + patience);
            timeout(patience + Duration::from_secs(1), settling).await
        };
        let settled = settled.unwrap_or(WriterState::MayBeOpen(UNKNOWN_PORTS));
        let is_over = self.settled(settled, false);
        if !is_over {
            self.lane.drop_session();
            self.is_steady = false;
            self.show();
            return Err(match (why, off) {
                (Some(why), _) => why,
                (None, Some(off)) => Halt::Off(off),
                (None, None) => Halt::Lost(silent()),
            });
        }
        if !is_good {
            self.show();
            return Err(Halt::Off(Break::Stop));
        }
        if off.is_some() {
            self.let_go = Some(Instant::now());
        }
        // The server's own word on what it has now.
        let path = self.there()?;
        let seen = {
            let open = self.lane.open()?;
            timeout(timings.pause, open.session.stat(&path)).await
        };
        let seen = match seen.unwrap_or_else(|_| Err(silent())) {
            Ok(seen) => seen.map(|seen| seen.size),
            Err(error) => {
                self.show();
                return Err(why.or(off.map(Halt::Off)).unwrap_or(Halt::Lost(error)));
            }
        };
        let size = self.size();
        if let Some(there) = seen.filter(|there| *there <= at && *there >= from) {
            let mut file = self.record();
            file.confirmed = there;
            file.rewriting = false;
            if file.compared_to == from {
                file.compared_to = there;
            }
            if there == at && self.high <= at {
                // Nothing past it was ever handed out: so a later start knows that this ended well.
                file.sent_mark = at;
            }
        }
        let is_whole = at == size && seen == Some(size);
        if is_whole {
            self.record().step = UploadStep::Checking;
        }
        if let Some(there) = seen.filter(|there| *there <= at)
            && there > self.best
        {
            self.best = there;
            self.rounds = 0;
            self.lane.moved();
        }
        self.show();
        if let Some(why) = why.or(off.map(Halt::Off)) {
            return Err(why);
        }
        if let Some(Err(error)) = written {
            let is_taken = matches!(&error, SessionError::Final(error)
                if error.kind() == ErrorKind::RemoteExists);
            if is_taken && how == WriteMode::Create && at == 0 {
                // Somebody took the name in between. Another one, then. But to be told so each time
                // is another matter.
                self.names_taken += 1;
                if self.names_taken < MOST_ROUNDS {
                    self.record().partial_name = None;
                    return Err(Halt::Again);
                }
            }
            return Err(Halt::Lost(error));
        }
        self.refused_to_go_on = false;
        if is_whole {
            // Before the checks, which take a while where there is much to look at. A small file is
            // looked at in a moment, and saved then, before it gets its name. Should the app end in
            // between, it is looked at again.
            return match size > self.lane.tools.sizes.mark {
                true => self.save().await,
                false => Ok(()),
            };
        }
        // It said that it has it all, and it hasn't.
        self.in_doubt = matches!(how, WriteMode::GoOn { .. });
        self.count_round()?;
        let wait = self.lane.tools.timings.retry_after(self.rounds - 1);
        self.lane.watch.sleep(wait).await?;
        Err(Halt::Again)
    }

    // --- checking -------------------------------------------------------------------------------

    /// Reads back what may have been damaged, and everything if that is wanted.
    async fn check(&mut self) -> Result<Checked, Halt> {
        if self.record().step == UploadStep::Sending {
            self.record().step = UploadStep::Checking;
            self.show();
        }
        let size = self.size();
        let checked = match self.check_ranges().await {
            Ok(checked) => checked,
            Err(Halt::Unreadable) => {
                self.is_readable = false;
                Checked::SizeOnly
            }
            Err(halt) => return Err(halt),
        };
        let mut file = self.record();
        if checked > Checked::SizeOnly {
            for point in &mut file.resume_points {
                point.checked = true;
            }
        }
        if checked == Checked::WholeFile {
            file.suspect_from = None;
            file.compared_to = size;
        }
        drop(file);
        self.show();
        Ok(checked)
    }

    async fn check_ranges(&mut self) -> Result<Checked, Halt> {
        let sizes = self.lane.tools.sizes;
        let size = self.size();
        if !self.is_readable {
            return Err(Halt::Unreadable);
        }
        let mut ranges = Vec::new();
        let points = self.record().resume_points.clone();
        for point in points {
            if point.checked {
                continue;
            }
            // A cut shows as zeros, and not where the file has them itself.
            let shows = self.next_that_is_not_zero(point.old_writer_up_to).await?;
            let to = shows.max(point.old_writer_up_to.saturating_add(sizes.margin));
            ranges.push(point.from..to.min(size));
        }
        ranges.push(size.saturating_sub(sizes.tail)..size);
        for range in ranges {
            self.check_range(range.start, range.end).await?;
        }
        if !self.check_whole {
            return Ok(Checked::ResumePoints);
        }
        if self.is_same_by_checksum().await? {
            return Ok(Checked::WholeFile);
        }
        self.check_range(0, size).await?;
        Ok(Checked::WholeFile)
    }

    async fn check_range(&mut self, from: u64, to: u64) -> Result<(), Halt> {
        let Some(difference) = self.compare(from, to).await? else {
            return Ok(());
        };
        if !self.may_repair {
            self.damaged_from = Some(difference);
            return Err(Halt::Ask(QuestionKind::DamagedLater));
        }
        self.count_round()?;
        let good = self.good_end(from, difference, None).await?;
        {
            let mut file = self.record();
            file.step = UploadStep::Sending;
            file.confirmed = good;
            file.compared_to = file.compared_to.min(good);
            file.rewriting = true;
        }
        self.show();
        self.session_again().await?;
        let size = self.size();
        let can = self.lane.open()?.session.can_go_on_at(good, size);
        let Some(at) = can.filter(|at| *at > 0) else {
            return Err(Halt::Ask(QuestionKind::CannotResume));
        };
        let from = at.min(good);
        self.send(from, size, WriteMode::GoOn { from }).await?;
        // All of it is there again, and is checked again.
        Err(Halt::Again)
    }

    /// The offset after the next byte of the user's file that isn't zero.
    async fn next_that_is_not_zero(&mut self, from: u64) -> Result<u64, Halt> {
        let (local, size) = (self.local()?, self.size());
        let mut at = from;
        while at < size {
            let part = local.read(at, self.lane.tools.sizes.read.min(size - at));
            let part = self.lane.watch.unless(part).await?.map_err(Halt::Source)?;
            if let Some(found) = part.iter().position(|byte| *byte != 0) {
                return Ok(at + found as u64 + 1);
            }
            at += part.len() as u64;
        }
        Ok(size)
    }

    /// Where the server makes a checksum that we can make too, that is as good as reading all of it.
    async fn is_same_by_checksum(&mut self) -> Result<bool, Halt> {
        self.session_again().await?;
        let (path, watch) = (self.there()?, self.lane.watch.clone());
        let theirs = self.lane.open()?.session.checksum(&path);
        let theirs = watch.unless(theirs).await?.map_err(Halt::Lost)?;
        let Some(Checksum::Sha256(theirs)) = theirs else {
            return Ok(false);
        };
        let (local, size) = (self.local()?, self.size());
        let mut hash = Sha256::new();
        let mut at = 0;
        while at < size {
            let part = local.read(at, self.lane.tools.sizes.read.min(size - at));
            let part = watch.unless(part).await?.map_err(Halt::Source)?;
            hash.update(&part);
            at += part.len() as u64;
        }
        Ok(theirs == <[u8; 32]>::from(hash.finalize()))
    }

    // --- its name -------------------------------------------------------------------------------

    async fn rename(&mut self) -> Result<(), Halt> {
        if self.record().in_place {
            return Ok(());
        }
        let partial = self.there()?;
        let mut may_remove = true;
        loop {
            self.session_again().await?;
            self.record().step = UploadStep::Renaming;
            self.save().await?;
            let (to, if_exists) = {
                let file = self.record();
                (file.final_path(), file.if_exists)
            };
            // Of two files of this upload, neither replaces the other.
            // And once the old one is deleted, what has the name is another that nobody said yes to.
            let replace = if_exists == IfExists::Replace && !self.has_twin && may_remove;
            let (watch, stall) = (self.lane.watch.clone(), self.lane.tools.timings.stall);
            let renamed = {
                let rename = self.lane.open()?.session.rename(&partial, &to, replace);
                watch.unless(timeout(stall, rename)).await?
            };
            let renamed = renamed.unwrap_or_else(|_| Err(silent()));
            let in_the_way = match renamed.map_err(Halt::Lost)? {
                Renamed::Done => break,
                Renamed::Taken(there) => there,
                Renamed::Refused(error) => {
                    // Perhaps only because the old one is there.
                    let there = match replace {
                        true => self.lane.stat(&to).await?,
                        false => None,
                    };
                    match there {
                        Some(there) if !there.is_folder => there,
                        _ => {
                            let partial = partial.name().cloned().unwrap_or(self.name.clone());
                            self.back_to_checking();
                            return Err(Halt::Ask(QuestionKind::RenameRefused { partial, error }));
                        }
                    }
                }
            };
            match if_exists {
                IfExists::KeepBoth => self.next_name().await?,
                IfExists::Skip => return Err(Halt::Skip),
                IfExists::Replace if self.has_twin && !in_the_way.is_folder => {
                    let error = Error::remote_exists(&self.record().final_name);
                    return Err(Halt::Fail(error));
                }
                // The user said yes to this, and the new one is whole.
                IfExists::Replace if may_remove && !in_the_way.is_folder => {
                    may_remove = false;
                    let old = Removable::Replaced(to);
                    let remove = self.lane.open()?.session.remove(&old);
                    let removed = watch.unless(timeout(stall, remove)).await?;
                    let removed = removed.unwrap_or_else(|_| Err(silent()));
                    if let Err(SessionError::Final(error)) = removed {
                        let partial = partial.name().cloned().unwrap_or(self.name.clone());
                        self.back_to_checking();
                        return Err(Halt::Ask(QuestionKind::RenameRefused { partial, error }));
                    }
                    removed.map_err(Halt::Lost)?;
                }
                IfExists::Ask | IfExists::Replace => {
                    self.back_to_checking();
                    return Err(self.name_taken(&in_the_way));
                }
            }
        }
        let to = self.record().final_path();
        let there = self.lane.stat(&to).await?;
        self.judge_final(there)
    }

    fn back_to_checking(&self) {
        self.record().step = UploadStep::Checking;
        self.show();
    }

    /// Whether what has the final name now can be what was sent.
    fn judge_final(&mut self, there: Option<RemoteInfo>) -> Result<(), Halt> {
        let size = self.size();
        match there {
            Some(there) if !there.is_folder && there.size == size => Ok(()),
            Some(there) if !there.is_folder => {
                // An old connection cut it just now.
                Err(Halt::Ask(QuestionKind::DamagedLater))
            }
            _ => Err(Halt::Ask(QuestionKind::PartMissing)),
        }
    }

    /// The unfinished file is gone, and the last thing asked for was its new name.
    async fn find_renamed(&mut self) -> Result<(), Halt> {
        let to = self.record().final_path();
        let there = self.lane.stat(&to).await?;
        self.judge_final(there)?;
        if self.record().if_exists == IfExists::Replace {
            self.tell_from_old_one().await?;
        }
        // It has the name and the size. The checks that come now look at that file.
        {
            let mut file = self.record();
            file.in_place = true;
            file.step = UploadStep::Checking;
            for point in &mut file.resume_points {
                point.checked = false;
            }
        }
        self.may_repair = false;
        self.save().await
    }

    /// The one that was to be replaced may have had the same size, so all of it is compared.
    async fn tell_from_old_one(&mut self) -> Result<(), Halt> {
        let size = self.size();
        // While it lasts, what has the final name is what is looked at.
        self.record().in_place = true;
        let compared = self.compare(0, size).await;
        self.record().in_place = false;
        match compared {
            Ok(None) => {
                let mut file = self.record();
                (file.suspect_from, file.compared_to) = (None, size);
                Ok(())
            }
            // It is the old one, or nobody can tell.
            Ok(Some(_)) | Err(Halt::Unreadable) => Err(Halt::Ask(QuestionKind::PartMissing)),
            Err(halt) => Err(halt),
        }
    }

    // --- a finished file ------------------------------------------------------------------------

    /// Looks at a finished file once more. Changes nothing, on either side.
    pub async fn look_again(&mut self, how: CheckAgain, was: UploadResult) -> Ending {
        self.may_repair = false;
        self.record().in_place = true;
        for point in &mut self.record().resume_points {
            point.checked = false;
        }
        loop {
            match self.look_once(how, was).await {
                Ok(ending) => return ending,
                Err(halt) => {
                    if let Some(ending) = self.deal_with(halt).await {
                        return ending;
                    }
                }
            }
        }
    }

    async fn look_once(&mut self, how: CheckAgain, was: UploadResult) -> Result<Ending, Halt> {
        let run = self.run;
        self.lane.connect().await?;
        self.run = self.lane.open()?.run;
        // Proof that no old connection is left, or the user's word for it.
        let is_gone = how.server_restarted || self.run != run;
        self.is_settled |= is_gone;
        let path = self.record().final_path();
        let size = self.size();
        match self.lane.stat(&path).await? {
            Some(there) if there.is_folder => {
                return Ok(Ending::Failed(Error::remote_exists(&self.name)));
            }
            Some(there) if there.size != size => return Ok(Ending::Damaged(there.size)),
            Some(_) => {}
            None => {
                let text = "The finished file isn’t on the server any more";
                let error = Error::new(ErrorKind::RemoteNotFound, text);
                return Ok(Ending::Failed(error));
            }
        }
        let checked = match self.open_source().await {
            Ok(()) => match self.check_ranges().await {
                Ok(checked) => checked.max(was.checked),
                // Nothing was compared since an old connection may have cut it.
                Err(Halt::Unreadable) if was.old_writer => Checked::SizeOnly,
                Err(Halt::Unreadable) => was.checked,
                Err(Halt::Ask(QuestionKind::DamagedLater)) => {
                    return Ok(Ending::Damaged(self.damaged_from.unwrap_or(0)));
                }
                Err(halt) => return self.without_source(halt),
            },
            Err(halt) => return self.without_source(halt),
        };
        Ok(Ending::Checked(UploadResult {
            checked,
            old_writer: was.old_writer && !self.is_settled,
            suspect: was.suspect && checked != Checked::WholeFile,
            ..was
        }))
    }

    /// There may be nothing to compare it with. Then its size is right, and that says nothing new: not
    /// even that no old connection is left, as one can have cut it before. A file that is in use is
    /// waited for.
    fn without_source(&self, halt: Halt) -> Result<Ending, Halt> {
        match halt {
            Halt::Source(error) if error.kind() == ErrorKind::SourceInUse => {
                Err(Halt::Source(error))
            }
            Halt::Source(error) | Halt::Fail(error) => Ok(Ending::NotCompared(error)),
            Halt::Ask(QuestionKind::SourceChanged) => {
                let text = "It isn’t the file that was sent any more";
                let error = Error::new(ErrorKind::SourceChanged, text);
                Ok(Ending::NotCompared(error))
            }
            halt => Err(halt),
        }
    }
}

/// The name that "keep both" numbers: the first one, unless the user has typed another since.
fn base_name(first: &RemoteName, now: &RemoteName) -> RemoteName {
    let is_numbered = (1..MOST_NAMES).any(|number| first.numbered(number) == *now);
    match is_numbered {
        true => first.clone(),
        false => now.clone(),
    }
}
