//! One entry of the list, and the words for it. Every text that comes from a server goes through
//! [`plain`] on its way to the window.

use multi_streams_types::format::{
    format_bytes, format_eta, format_percent, format_when, source_of,
};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::protocol::Direction;
use multi_streams_types::schedule::{TimeStyle, TimeZone};
use multi_streams_types::state::{
    Details, Download, DownloadInfo, DownloadKind, DownloadStatus, FinishedDownload, HttpDetails,
    NetworkStatus, Stream, StreamStatus, Transfer, UnixMillis,
};
use multi_streams_types::upload::{Question, UploadDetails, UploadStep};

use crate::uploads::{
    count_text, files_text, folder_result, is_settled, question_title, step_text,
};

/// A download, unfinished or from the history.
#[derive(Clone, Copy, Debug)]
pub enum Item<'a> {
    Live(&'a Download),
    Past(&'a FinishedDownload),
}

/// The local clock, for texts with a time in them.
#[derive(Clone, Copy)]
pub struct Now<'a> {
    pub wall: UnixMillis,
    pub zone: &'a dyn TimeZone,
    pub style: TimeStyle,
}

/// The word for a transfer that is running. The only place that knows its direction, so that an
/// upload can't be called a download anywhere.
pub fn running_word(direction: Direction) -> &'static str {
    match direction {
        Direction::Download => "Downloading",
        Direction::Upload => "Uploading",
    }
}

/// The longest text from outside that is shown.
const LONGEST: usize = 400;

/// Text from outside as harmless text: one line, no control characters, and none that turn the
/// direction of what follows, which can make `exe.gpj` look like a picture.
pub fn plain(text: &str) -> String {
    let harmful = |c: char| {
        c.is_control()
            || matches!(
                c,
                '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}'
            )
            || matches!(
                c,
                '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}' | '\u{feff}'
            )
    };
    let mut letters = text.chars();
    let mut shown: String = letters
        .by_ref()
        .take(LONGEST)
        .map(|c| if harmful(c) { '\u{fffd}' } else { c })
        .collect();
    if letters.next().is_some() {
        shown.push('…');
    }
    shown
}

impl<'a> Item<'a> {
    pub fn info(self) -> &'a DownloadInfo {
        match self {
            Self::Live(download) => &download.info,
            Self::Past(finished) => &finished.info,
        }
    }

    pub fn id(self) -> DownloadId {
        self.info().id
    }

    pub fn status(self) -> &'a DownloadStatus {
        &self.info().status
    }

    pub fn kind(self) -> DownloadKind {
        match self {
            Self::Live(download) => download.kind(),
            Self::Past(finished) => finished.details.kind(),
        }
    }

    pub fn live(self) -> Option<&'a Download> {
        match self {
            Self::Live(download) => Some(download),
            Self::Past(_) => None,
        }
    }

    pub fn http(self) -> Option<&'a HttpDetails> {
        match self {
            Self::Live(download) => match &download.transfer {
                Transfer::Http(http) => Some(&http.details),
                _ => None,
            },
            Self::Past(finished) => match &finished.details {
                Details::Http(http) => Some(http),
                _ => None,
            },
        }
    }

    pub fn is_upload(self) -> bool {
        self.info().direction == Direction::Upload
    }

    pub fn upload(self) -> Option<&'a UploadDetails> {
        match self {
            Self::Live(download) => match &download.transfer {
                Transfer::Upload(upload) => Some(&upload.details),
                _ => None,
            },
            Self::Past(finished) => match &finished.details {
                Details::Upload(upload) => Some(upload),
                _ => None,
            },
        }
    }

    /// The server an upload goes to, as it is named on screen.
    pub fn host(self) -> String {
        self.upload()
            .map(|upload| plain(&upload.address.host))
            .unwrap_or_default()
    }

    /// What it waits to be told by the user.
    pub fn question(self) -> Option<&'a Question> {
        self.upload()?.question.as_ref().filter(|_| !self.is_done())
    }

    /// An upload that has ended, but of which something may be missing on the server.
    pub fn is_unsure(self) -> bool {
        self.is_done() && self.upload().is_some_and(|upload| !is_settled(upload))
    }

    pub fn is_done(self) -> bool {
        matches!(self, Self::Past(_)) || matches!(self.status(), DownloadStatus::Completed { .. })
    }

    pub fn is_failed(self) -> bool {
        !self.is_done() && matches!(self.status(), DownloadStatus::Failed { .. })
    }

    /// Where a failed or stopped upload has left something unfinished on the server.
    pub fn left_there(self) -> Vec<String> {
        let files = self
            .upload()
            .filter(|_| self.live().is_some() && !self.is_done());
        let files = files
            .map(|upload| upload.files.iter())
            .into_iter()
            .flatten();
        let begun = files
            .filter(|file| file.sent_mark > 0 && !file.in_place && file.step != UploadStep::Done);
        begun
            .filter_map(|file| Some(plain(&file.partial_path()?.to_string())))
            .collect()
    }

    /// Why nothing goes up although an upload is running, if that is so. It has no connection then.
    pub fn stalled(self) -> Option<String> {
        let Self::Live(download) = self else {
            return None;
        };
        let Transfer::Upload(upload) = &download.transfer else {
            return None;
        };
        let is_sending = |stream: &Stream| stream.status != StreamStatus::Retrying;
        if download.info.status != DownloadStatus::Downloading
            || upload.streams.iter().any(is_sending)
        {
            return None;
        }
        let used = || {
            let networks = download.info.networks.iter();
            networks
                .filter(|network| network.is_enabled())
                .map(|network| &network.status)
        };
        let is_away = |status: &NetworkStatus| *status == NetworkStatus::Unreachable;
        let has_other = used().any(|status| *status == NetworkStatus::On);
        if !has_other && !used().any(is_away) {
            // No network at all, which the server can't help.
            return None;
        }
        let host = self.host();
        Some(if !has_other {
            format!("Can’t reach {host}. Trying again")
        } else if used().any(is_away) {
            format!("Trying to reach {host}")
        } else if upload.streams.is_empty() {
            format!("Connecting to {host}")
        } else {
            "Interrupted. Trying again".into()
        })
    }

    /// Going, waiting or paused: stopping it deletes what it has so far.
    pub fn is_unfinished(self) -> bool {
        use DownloadStatus::{Downloading, Paused, Queued};
        self.live().is_some()
            && matches!(self.status(), Downloading | Queued { .. } | Paused { .. })
    }

    /// Finished, but its file is no longer where it was saved.
    pub fn is_missing(self) -> bool {
        matches!(self, Self::Past(finished) if finished.file_missing)
    }

    pub fn wanted_bytes(self) -> u64 {
        match self {
            Self::Live(download) => download.wanted_bytes(),
            Self::Past(finished) => finished.wanted_bytes(),
        }
    }

    pub fn name(self) -> String {
        plain(&self.info().file_name)
    }

    /// `None` while its size isn't known.
    pub fn percent(self) -> Option<u8> {
        if self.is_done() {
            return Some(100);
        }
        let wanted = self.wanted_bytes();
        (wanted > 0).then(|| format_percent(self.info().bytes_downloaded, wanted))
    }

    /// "2.9 GB of 6.2 GB".
    pub fn amounts(self) -> String {
        let (done, wanted) = (self.info().bytes_downloaded, self.wanted_bytes());
        match (self.is_done(), wanted) {
            (true, 0) => format_bytes(done as f64),
            (true, wanted) => format_bytes(wanted as f64),
            (false, 0) => format!("{} so far", format_bytes(done as f64)),
            (false, wanted) => {
                format!(
                    "{} of {}",
                    format_bytes(done as f64),
                    format_bytes(wanted as f64)
                )
            }
        }
    }

    pub fn time_left(self) -> Option<String> {
        let running = *self.status() == DownloadStatus::Downloading;
        let left = self.info().time_left_seconds.filter(|_| running)?;
        (left.is_finite() && left > 0.0).then(|| format_eta(left))
    }

    /// Its state in one word or two.
    pub fn state_word(self) -> &'static str {
        match self.status() {
            _ if self.question().is_some() => "Needs an answer",
            _ if self.is_unsure() => "Needs a check",
            _ if self.is_done() => {
                if self.is_upload() {
                    "Uploaded"
                } else if self.is_missing() {
                    "File moved"
                } else {
                    "Finished"
                }
            }
            DownloadStatus::Downloading if self.stalled().is_some() => "Connecting",
            DownloadStatus::Downloading => running_word(self.info().direction),
            DownloadStatus::Queued { .. } => "Queued",
            DownloadStatus::Paused { .. } => "Paused",
            DownloadStatus::Failed { .. } => "Failed",
            DownloadStatus::Completed { .. } => "Finished",
            DownloadStatus::Cancelled => "Cancelled",
        }
    }

    /// Why it failed, for people.
    pub fn failure(self) -> Option<String> {
        let DownloadStatus::Failed { error, .. } = self.status() else {
            return None;
        };
        let text = plain(error.user_text());
        Some(if text.trim().is_empty() {
            "Something went wrong".to_owned()
        } else {
            text
        })
    }

    /// The line under an upload's name, where it differs from a download's.
    fn upload_detail(self, upload: &UploadDetails, now: Now<'_>) -> Option<String> {
        if let Some(question) = self.question() {
            return Some(format!(
                "{} · {}",
                question_title(&question.kind),
                self.amounts()
            ));
        }
        let progress = upload.progress.as_ref();
        if self.is_done() {
            let mut parts = vec![self.amounts()];
            if let Some(progress) = progress {
                parts.push(files_text(progress.done));
            }
            parts.push(format!("to {}", self.host()));
            if self.is_unsure() {
                parts.push("something may be missing".into());
            }
            if let DownloadStatus::Completed { at } = self.status() {
                parts.push(format_when(*at, now.wall, now.zone, now.style));
            }
            return Some(parts.join(" · "));
        }
        if let Some(why) = self.stalled() {
            return Some(format!("{why} · {}", self.amounts()));
        }
        match (self.status(), progress) {
            (DownloadStatus::Downloading, Some(progress)) => {
                let over = progress.done + progress.skipped + progress.failed;
                let mut parts = vec![format!(
                    "{} of {}",
                    count_text(over),
                    files_text(progress.total)
                )];
                parts.push(self.amounts());
                parts.extend(self.time_left().map(|left| format!("{left} left")));
                Some(parts.join(" · "))
            }
            (DownloadStatus::Downloading, None) => {
                let step = step_text(upload.files.first()?.step)?;
                Some(format!("{step} · {}", self.amounts()))
            }
            (DownloadStatus::Queued { .. }, _) => {
                let waiting = upload.waiting.as_ref()?;
                let why = plain(&waiting.reason.text(&self.host()));
                Some(format!("{why} · {}", self.amounts()))
            }
            (DownloadStatus::Failed { .. }, Some(progress)) if progress.failed > 0 => {
                Some(folder_result(progress))
            }
            _ => None,
        }
    }

    /// The line under its name. `waiting` is what the schedule says, while it holds downloads.
    pub fn detail(self, now: Now<'_>, waiting: Option<&str>) -> String {
        let with_percent = |word: &str| match self.percent() {
            Some(percent) => format!("{word}{percent}% · {}", self.amounts()),
            None => format!("{word}{}", self.amounts()),
        };
        let upload = self.upload();
        if let Some(text) = upload.and_then(|upload| self.upload_detail(upload, now)) {
            return text;
        }
        if self.is_done() {
            let ended = match self.status() {
                DownloadStatus::Completed { at } => *at,
                _ => self.info().started_at,
            };
            let mut parts = vec![self.amounts()];
            if self.is_missing() {
                parts.push("moved or deleted".into());
                return parts.join(" · ");
            }
            if self.kind() == DownloadKind::Http {
                parts.push(plain(&source_of(&self.info().url)));
            }
            parts.push(format_when(ended, now.wall, now.zone, now.style));
            parts.retain(|part| !part.is_empty());
            return parts.join(" · ");
        }
        match self.status() {
            DownloadStatus::Downloading => {
                let mut text = with_percent("");
                if let Some(left) = self.time_left() {
                    text.push_str(&format!(" · {left} left"));
                }
                text
            }
            DownloadStatus::Queued { .. } => {
                let why = waiting.unwrap_or("Waiting for a turn");
                format!("{why} · {}", self.amounts())
            }
            DownloadStatus::Paused { .. } => match self.percent() {
                Some(percent) => format!("Paused at {percent}% · {}", self.amounts()),
                None => format!("Paused · {}", self.amounts()),
            },
            DownloadStatus::Failed { .. } => self.failure().unwrap_or_default(),
            _ => self.state_word().into(),
        }
    }
}

/// How long it has been going, its pauses and its waits left out. `None` for one that failed or was
/// cancelled: nobody noted when.
pub fn elapsed_seconds(info: &DownloadInfo, wall: UnixMillis) -> Option<f64> {
    let end = match info.status {
        DownloadStatus::Paused { since } | DownloadStatus::Queued { since, .. } => since,
        DownloadStatus::Completed { at } => at,
        DownloadStatus::Downloading => wall,
        DownloadStatus::Failed { .. } | DownloadStatus::Cancelled => return None,
    };
    let time = end.saturating_sub(info.started_at).max(0) as u64;
    Some(time.saturating_sub(info.total_paused_ms) as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::error::{Error, ErrorKind};
    use multi_streams_types::fakes::{download, finished};

    fn utc(_: UnixMillis) -> i32 {
        0
    }

    fn now(wall: UnixMillis) -> Now<'static> {
        Now {
            wall,
            zone: &utc,
            style: TimeStyle::International,
        }
    }

    #[test]
    fn an_upload_without_a_connection_says_why() {
        use multi_streams_types::ids::StreamId;
        use multi_streams_types::state::{DownloadNetwork, NetworkInterface, NetworkKind};
        let away = [NetworkStatus::Unreachable, NetworkStatus::Unreachable];
        let cases = [
            (
                [NetworkStatus::On, NetworkStatus::On],
                "Connecting to 127.0.0.1",
            ),
            (
                [NetworkStatus::On, NetworkStatus::Unreachable],
                "Trying to reach 127.0.0.1",
            ),
            (away.clone(), "Can’t reach 127.0.0.1. Trying again"),
        ];
        let mut held = multi_streams_types::fakes::upload(1, 0);
        held.info.status = DownloadStatus::Downloading;
        let network = DownloadNetwork::new(
            &NetworkInterface {
                id: "eth".into(),
                mac: None,
                device: "eth".into(),
                display_name: "Ethernet".into(),
                addresses: Vec::new(),
                kind: NetworkKind::Ethernet,
            },
            true,
        );
        let set = |held: &mut Download, status: &[NetworkStatus]| {
            let networks = status.iter().map(|status| DownloadNetwork {
                status: status.clone(),
                ..network.clone()
            });
            held.info.networks = networks.collect();
        };
        for (status, words) in cases {
            set(&mut held, &status);
            let item = Item::Live(&held);
            assert_eq!(item.stalled().as_deref(), Some(words));
            assert!(item.detail(now(0), None).starts_with(words));
            assert_eq!(item.state_word(), "Connecting");
        }
        // Without any network it isn't the server's fault.
        set(&mut held, &[NetworkStatus::Offline]);
        assert_eq!(Item::Live(&held).stalled(), None);
        // One connection that sends is enough.
        set(&mut held, &away);
        let mut stream = Stream::new(StreamId(1), network.id.clone());
        stream.status = StreamStatus::Pending;
        let Transfer::Upload(upload) = &mut held.transfer else {
            panic!("made as an upload")
        };
        upload.streams = vec![stream];
        assert_eq!(Item::Live(&held).stalled(), None);
        assert_eq!(Item::Live(&held).state_word(), "Uploading");
    }

    #[test]
    fn text_from_outside_is_made_plain() {
        assert_eq!(plain("Ubuntu 26.iso"), "Ubuntu 26.iso");
        assert_eq!(
            plain("a\r\nb\u{202e}gpj.exe"),
            "a\u{fffd}\u{fffd}b\u{fffd}gpj.exe"
        );
        assert_eq!(plain(&"é".repeat(400)), "é".repeat(400));
        let long = plain(&"é".repeat(401));
        assert_eq!(long.chars().count(), 401);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn a_running_one_is_never_called_done() {
        let mut held = download(1, 0);
        held.info.bytes_downloaded = held.info.total_bytes - 1;
        held.info.time_left_seconds = Some(59.5);
        let item = Item::Live(&held);
        assert_eq!(item.percent(), Some(99));
        assert_eq!(
            item.detail(now(0), None),
            "99% · 9.5 MB of 9.5 MB · 1m 0s left"
        );
        held.info.total_bytes = 0;
        assert_eq!(
            Item::Live(&held).detail(now(0), None),
            "9.5 MB so far · 1m 0s left"
        );
        assert_eq!(Item::Live(&held).percent(), None);
    }

    #[test]
    fn each_state_has_its_line() {
        let mut held = download(1, 0);
        held.info.bytes_downloaded = 5_000_000;
        held.info.status = DownloadStatus::Paused { since: 5 };
        assert_eq!(
            Item::Live(&held).detail(now(0), None),
            "Paused at 50% · 4.8 MB of 9.5 MB"
        );
        held.info.status = DownloadStatus::Queued { place: 1, since: 5 };
        let item = Item::Live(&held);
        assert_eq!(
            item.detail(now(0), None),
            "Waiting for a turn · 4.8 MB of 9.5 MB"
        );
        let held_back = item.detail(now(0), Some("Waiting until 22:00 today"));
        assert_eq!(held_back, "Waiting until 22:00 today · 4.8 MB of 9.5 MB");
        held.info.status = DownloadStatus::Failed {
            error: Error::new(ErrorKind::DiskFull, "os error 112"),
            resumable: true,
        };
        let item = Item::Live(&held);
        assert!(
            item.detail(now(0), None)
                .starts_with("There isn’t enough space")
        );
        held.info.status = DownloadStatus::Failed {
            error: Error::other(" "),
            resumable: true,
        };
        assert_eq!(
            Item::Live(&held).detail(now(0), None),
            "Something went wrong"
        );
    }

    #[test]
    fn a_finished_one_says_where_from_and_when() {
        let mut held = finished(&download(1, 0));
        let hour = 3_600_000;
        let item = Item::Past(&held);
        assert_eq!(
            item.detail(now(60_000), None),
            "9.5 MB · 127.0.0.1 · Just now"
        );
        assert_eq!(
            item.detail(now(2 * hour), None),
            "9.5 MB · 127.0.0.1 · Today 00:01"
        );
        held.file_missing = true;
        assert_eq!(
            Item::Past(&held).detail(now(0), None),
            "9.5 MB · moved or deleted"
        );
    }

    #[test]
    fn time_in_pauses_is_not_counted() {
        let mut info = download(1, 10_000).info;
        info.total_paused_ms = 4_000;
        assert_eq!(elapsed_seconds(&info, 20_000), Some(6.0));
        info.status = DownloadStatus::Paused { since: 16_000 };
        assert_eq!(elapsed_seconds(&info, 99_000), Some(2.0));
        // Waiting for a turn is no work either.
        info.status = DownloadStatus::Queued {
            place: 1,
            since: 17_000,
        };
        assert_eq!(elapsed_seconds(&info, 99_000), Some(3.0));
        // A clock that was set back.
        info.status = DownloadStatus::Downloading;
        assert_eq!(elapsed_seconds(&info, 0), Some(0.0));
        // Not timed for ever after.
        info.status = DownloadStatus::Failed {
            error: Error::other("x"),
            resumable: true,
        };
        assert_eq!(elapsed_seconds(&info, 99_000), None);
    }

    #[test]
    fn an_upload_says_where_it_goes_and_what_it_waits_for() {
        use multi_streams_types::fakes::upload;
        use multi_streams_types::upload::{
            Checked, QuestionId, QuestionKind, UploadResult, UploadStep, WaitReason, Waiting,
        };
        fn change(held: &mut Download, act: impl FnOnce(&mut UploadDetails)) {
            let Transfer::Upload(upload) = &mut held.transfer else {
                panic!("made as an upload")
            };
            act(&mut upload.details);
        }
        let mut held = upload(1, 0);
        assert_eq!(Item::Live(&held).host(), "127.0.0.1");
        change(&mut held, |upload| {
            upload.files[0].step = UploadStep::Checking
        });
        let text = Item::Live(&held).detail(now(0), None);
        assert!(text.starts_with("Checking what arrived"), "{text}");

        held.info.status = DownloadStatus::Queued { place: 1, since: 0 };
        change(&mut held, |upload| {
            upload.waiting = Some(Waiting {
                reason: WaitReason::Server(Error::other("refused")),
                since: 0,
            });
        });
        let text = Item::Live(&held).detail(now(0), None);
        assert!(
            text.starts_with("Waiting for 127.0.0.1. Is it on"),
            "{text}"
        );
        change(&mut held, |upload| {
            upload.question = Some(Question {
                id: QuestionId(1),
                file: None,
                kind: QuestionKind::PartMissing,
            });
        });
        assert_eq!(Item::Live(&held).state_word(), "Needs an answer");

        // Never simply done while something may be missing.
        change(&mut held, |upload| {
            upload.files[0].suspect_from = Some(5_000)
        });
        let mut past = finished(&held);
        assert_eq!(Item::Past(&past).state_word(), "Needs a check");
        let text = Item::Past(&past).detail(now(0), None);
        assert!(text.contains("something may be missing"), "{text}");
        let Details::Upload(upload) = &mut past.details else {
            panic!("made as an upload")
        };
        upload.files[0].result = Some(UploadResult {
            checked: Checked::WholeFile,
            interrupted: false,
            restart_seen: false,
            suspect: false,
            old_writer: false,
        });
        // That the user's own file has gone since says nothing about the one on the server.
        past.file_missing = true;
        assert_eq!(Item::Past(&past).state_word(), "Uploaded");
        let text = Item::Past(&past).detail(now(0), None);
        assert!(text.starts_with("9.5 MB · to 127.0.0.1"), "{text}");
    }

    #[test]
    fn an_upload_is_not_called_a_download() {
        let mut held = download(1, 0);
        assert_eq!(Item::Live(&held).state_word(), "Downloading");
        held.info.direction = Direction::Upload;
        assert_eq!(Item::Live(&held).state_word(), "Uploading");
    }
}
