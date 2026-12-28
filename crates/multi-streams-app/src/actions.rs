//! Everything that can be done to a download, decided in one place: the button of a row, its
//! menu, the bar of a selection and the details all read this, so that they can't disagree.

use multi_streams_types::ids::DownloadId;
use multi_streams_types::state::{DownloadKind, DownloadStatus};

use crate::item::Item;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Action {
    /// Tell an upload what it asks.
    Answer,
    Pause,
    Resume,
    StartNext,
    MoveUp,
    MoveDown,
    Retry,
    FixLink,
    RefreshLink,
    DownloadAgain,
    UploadAgain,
    CheckAgain,
    ShowFiles,
    Open,
    Reveal,
    CopyLink,
    Cancel,
    StopUpload,
    Remove,
    Recycle,
}

use Action::*;

/// In the order they are shown, in groups: what to do with it, its link, getting rid of it.
const GROUPS: [&[Action]; 3] = [
    &[
        Answer,
        Pause,
        Resume,
        StartNext,
        MoveUp,
        MoveDown,
        Retry,
        FixLink,
        RefreshLink,
        DownloadAgain,
        UploadAgain,
        CheckAgain,
        ShowFiles,
        Open,
        Reveal,
    ],
    &[CopyLink],
    &[Cancel, StopUpload, Remove, Recycle],
];

/// Which ones get a button of their own first.
const PRIORITY: [Action; 20] = [
    Answer,
    Pause,
    Resume,
    Retry,
    FixLink,
    DownloadAgain,
    UploadAgain,
    CheckAgain,
    Open,
    Cancel,
    StopUpload,
    ShowFiles,
    StartNext,
    MoveUp,
    MoveDown,
    Reveal,
    Remove,
    Recycle,
    CopyLink,
    RefreshLink,
];

/// An action and the downloads it is for: of a mixed selection, only those it fits.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Offer {
    pub action: Action,
    pub targets: Vec<DownloadId>,
    /// What several of them are called together.
    pub noun: &'static str,
}

fn noun(targets: &[Item<'_>]) -> &'static str {
    let uploads = targets.iter().filter(|item| item.is_upload()).count();
    match uploads {
        0 => "downloads",
        all if all == targets.len() => "uploads",
        _ => "transfers",
    }
}

impl Action {
    /// For one download at a time.
    pub fn is_single(self) -> bool {
        matches!(
            self,
            Answer
                | MoveUp
                | MoveDown
                | FixLink
                | RefreshLink
                | DownloadAgain
                | UploadAgain
                | CheckAgain
                | ShowFiles
                | Open
                | Reveal
        )
    }

    pub fn is_destructive(self) -> bool {
        matches!(self, Cancel | StopUpload)
    }

    pub fn applies_to(self, item: Item<'_>) -> bool {
        if item.is_upload() {
            self.applies_to_upload(item)
        } else {
            self.applies_to_download(item)
        }
    }

    /// Nothing here may lead to the user's own file being moved, renamed or deleted.
    fn applies_to_upload(self, item: Item<'_>) -> bool {
        use DownloadStatus::{Downloading, Failed, Paused, Queued};
        let status = item.status();
        let live = item.live().is_some();
        let asks = item.question().is_some();
        let resumable = matches!(status, Failed { resumable, .. } if *resumable);
        match self {
            Answer => asks,
            Pause => live && !asks && matches!(status, Downloading | Queued { .. }),
            Resume => live && !asks && matches!(status, Paused { .. }),
            StartNext | MoveUp | MoveDown => live && !asks && matches!(status, Queued { .. }),
            Retry => item.is_failed() && !asks && resumable,
            UploadAgain => item.is_failed() && !asks && !resumable,
            CheckAgain => item.is_done(),
            ShowFiles => item.upload().is_some_and(|upload| upload.is_folder()),
            Open => !item.is_missing(),
            Reveal => !item.is_missing(),
            CopyLink => true,
            // A failed one too, while it has something on the server that can be deleted there.
            StopUpload => item.is_unfinished() || item.is_failed() && !item.left_there().is_empty(),
            Remove => item.is_done() || item.is_failed(),
            FixLink | RefreshLink | DownloadAgain | Cancel | Recycle => false,
        }
    }

    fn applies_to_download(self, item: Item<'_>) -> bool {
        use DownloadStatus::{Downloading, Failed, Paused, Queued};
        let status = item.status();
        let live = item.live().is_some();
        // With something saved that a new try can carry on from.
        let keeps = item.info().bytes_downloaded > 0
            && !matches!(status, Failed { resumable, .. } if !resumable);
        let refused = item.live().is_some_and(|download| download.link_expired());
        match self {
            Pause => live && matches!(status, Downloading | Queued { .. }),
            Resume => live && matches!(status, Paused { .. }),
            StartNext | MoveUp | MoveDown => live && matches!(status, Queued { .. }),
            Retry => item.is_failed() && !refused && keeps,
            FixLink => item.is_failed() && refused,
            RefreshLink => {
                item.kind() == DownloadKind::Http
                    && (item.is_unfinished() || item.is_failed() && keeps)
            }
            DownloadAgain => item.is_failed() && !refused && !keeps,
            Open => item.is_done() && !item.is_missing(),
            Reveal => item.is_done() && !item.is_missing() || item.is_unfinished(),
            CopyLink => {
                let url = item.info().url.to_ascii_lowercase();
                url.starts_with("http:") || url.starts_with("https:")
            }
            Cancel => item.is_unfinished(),
            Remove => item.is_done() || item.is_failed(),
            Recycle => item.is_done() && !item.is_missing(),
            Answer | UploadAgain | CheckAgain | ShowFiles | StopUpload => false,
        }
    }

    /// Its name for one download.
    pub fn label(self) -> &'static str {
        match self {
            Answer => "Answer",
            Pause => "Pause",
            Resume => "Resume",
            StartNext => "Start next",
            MoveUp => "Move up",
            MoveDown => "Move down",
            Retry => "Retry",
            FixLink => "Fix link",
            RefreshLink => "Refresh link (forced)",
            DownloadAgain => "Download again",
            UploadAgain => "Upload again",
            CheckAgain => "Check again",
            ShowFiles => "Show files",
            Open => "Open",
            Reveal => "Show in folder",
            CopyLink => "Copy link",
            Cancel => "Cancel download",
            StopUpload => "Stop upload",
            Remove => "Remove from list",
            Recycle => "Move file to Recycle Bin",
        }
    }

    /// Its name in a menu, for so many of these.
    pub fn menu_label(self, count: usize, noun: &str) -> String {
        if count == 1 {
            return self.label().into();
        }
        match self {
            StartNext => format!("Start {count} {noun} next"),
            CopyLink => format!("Copy {count} links"),
            Remove => format!("Remove {count} from list"),
            Recycle => format!("Move {count} files to Recycle Bin"),
            Cancel => format!("Cancel {count} downloads"),
            StopUpload => format!("Stop {count} uploads"),
            _ => format!("{} {count} {noun}", self.label()),
        }
    }

    /// Its name on the bar of a selection.
    pub fn bar_label(self, count: usize) -> String {
        let name = match self {
            Cancel => "Cancel downloads",
            StopUpload => "Stop uploads",
            Recycle => "Move to Recycle Bin",
            _ => self.label(),
        };
        if self.is_single() {
            name.into()
        } else {
            format!("{name} ({count})")
        }
    }

    /// What its button says while it works.
    pub fn working(self) -> &'static str {
        match self {
            Pause => "Pausing",
            Resume => "Resuming",
            Retry => "Retrying",
            _ => "Working",
        }
    }

    /// The title of the dialog that says it didn't work.
    pub fn failure(self) -> &'static str {
        match self {
            Pause => "Couldn’t pause",
            Resume => "Couldn’t resume",
            Retry => "Couldn’t retry",
            DownloadAgain => "Couldn’t start again",
            Open => "Couldn’t open file",
            Reveal => "Couldn’t show file",
            CopyLink => "Couldn’t copy link",
            _ => "Something went wrong",
        }
    }
}

/// What can be done to these, in groups and in the order to show it.
pub fn offers(items: &[Item<'_>]) -> Vec<Vec<Offer>> {
    let offer = |action: Action| {
        if action.is_single() && items.len() != 1 {
            return None;
        }
        let fits = items.iter().filter(|item| action.applies_to(**item));
        let fits: Vec<Item<'_>> = fits.copied().collect();
        let targets: Vec<DownloadId> = fits.iter().map(|item| item.id()).collect();
        (!targets.is_empty()).then_some(Offer {
            action,
            targets,
            noun: noun(&fits),
        })
    };
    GROUPS
        .iter()
        .map(|group| group.iter().copied().filter_map(offer).collect())
        .filter(|group: &Vec<Offer>| !group.is_empty())
        .collect()
}

/// The two that get a button on the bar, and the rest for its menu.
pub fn split_for_bar(groups: Vec<Vec<Offer>>) -> (Vec<Offer>, Vec<Vec<Offer>>) {
    let mut all: Vec<Offer> = groups.iter().flatten().cloned().collect();
    all.sort_by_key(|offer| PRIORITY.iter().position(|action| *action == offer.action));
    all.truncate(2);
    let rest = groups
        .into_iter()
        .map(|mut group| {
            group.retain(|offer| !all.contains(offer));
            group
        })
        .filter(|group| !group.is_empty())
        .collect();
    (all, rest)
}

/// The next step of a download, which its row has a button for.
pub fn next_step(item: Item<'_>) -> Option<Action> {
    // One that is done has none, unless something may be missing.
    if item.is_unsure() {
        return Some(CheckAgain);
    }
    [
        Answer,
        Pause,
        Resume,
        Retry,
        FixLink,
        DownloadAgain,
        UploadAgain,
    ]
    .into_iter()
    .find(|action| action.applies_to(item))
}

/// The buttons of the details: its next step, or what to do with a finished file.
pub fn main_actions(item: Item<'_>) -> Vec<Action> {
    let failed_files = item
        .upload()
        .and_then(|upload| upload.progress.as_ref())
        .is_some_and(|progress| progress.failed > 0);
    let steps = next_step(item)
        .into_iter()
        .chain(failed_files.then_some(ShowFiles))
        .chain([Open, Reveal]);
    let mut steps: Vec<Action> = steps.collect();
    if !item.is_done() {
        // The user's own file is there from the start, but it isn't what an upload is about.
        steps.retain(|step| *step != Open);
    }
    let steps = steps.into_iter();
    let fits = steps.into_iter().filter(|action| action.applies_to(item));
    fits.take(2).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::error::Error;
    use multi_streams_types::fakes::{download, finished};
    use multi_streams_types::state::Download;

    fn with(status: DownloadStatus, bytes: u64) -> Download {
        let mut held = download(1, 0);
        held.info.status = status;
        held.info.bytes_downloaded = bytes;
        held
    }

    fn all(item: Item<'_>) -> Vec<Action> {
        let groups = offers(&[item]);
        groups
            .into_iter()
            .flatten()
            .map(|offer| offer.action)
            .collect()
    }

    fn failed(error: Error, resumable: bool) -> DownloadStatus {
        DownloadStatus::Failed { error, resumable }
    }

    #[test]
    fn each_state_offers_exactly_its_own() {
        let queued = DownloadStatus::Queued { place: 0, since: 0 };
        let refused = || Error::range_status(403);
        for (held, expected) in [
            (
                with(DownloadStatus::Downloading, 5),
                vec![Pause, RefreshLink, Reveal, CopyLink, Cancel],
            ),
            (
                with(queued, 0),
                vec![
                    Pause,
                    StartNext,
                    MoveUp,
                    MoveDown,
                    RefreshLink,
                    Reveal,
                    CopyLink,
                    Cancel,
                ],
            ),
            (
                with(DownloadStatus::Paused { since: 0 }, 5),
                vec![Resume, RefreshLink, Reveal, CopyLink, Cancel],
            ),
            (
                with(failed(Error::other("x"), true), 5),
                vec![Retry, RefreshLink, CopyLink, Remove],
            ),
            (
                with(failed(Error::other("x"), true), 0),
                vec![DownloadAgain, CopyLink, Remove],
            ),
            (
                with(failed(Error::other("x"), false), 5),
                vec![DownloadAgain, CopyLink, Remove],
            ),
            (
                with(failed(refused(), true), 5),
                vec![FixLink, RefreshLink, CopyLink, Remove],
            ),
        ] {
            assert_eq!(all(Item::Live(&held)), expected, "{:?}", held.info.status);
        }
        let mut past = finished(&download(1, 0));
        assert_eq!(
            all(Item::Past(&past)),
            [Open, Reveal, CopyLink, Remove, Recycle]
        );
        past.file_missing = true;
        assert_eq!(all(Item::Past(&past)), [CopyLink, Remove]);
    }

    #[test]
    fn a_mixed_selection_acts_only_where_it_fits() {
        let running = download(1, 0);
        let mut paused = download(2, 0);
        paused.info.status = DownloadStatus::Paused { since: 0 };
        let past = finished(&download(3, 0));
        let items = [Item::Live(&running), Item::Live(&paused), Item::Past(&past)];
        let groups = offers(&items);
        let targets = |action: Action| {
            let mut offers = groups.iter().flatten();
            offers
                .find(|offer| offer.action == action)
                .map(|offer| offer.targets.clone())
        };
        assert_eq!(targets(Pause), Some(vec![running.id()]));
        assert_eq!(targets(Resume), Some(vec![paused.id()]));
        assert_eq!(targets(Cancel), Some(vec![running.id(), paused.id()]));
        assert_eq!(targets(Remove), Some(vec![past.info.id]));
        assert_eq!(targets(Open), None);

        let (buttons, rest) = split_for_bar(groups);
        let shown: Vec<Action> = buttons.iter().map(|offer| offer.action).collect();
        assert_eq!(shown, [Pause, Resume]);
        assert!(
            rest.iter()
                .flatten()
                .all(|offer| !shown.contains(&offer.action))
        );
        assert_eq!(rest.iter().flatten().count(), 4);
    }

    #[test]
    fn every_action_has_a_place_in_both_orders() {
        for action in GROUPS.into_iter().flatten() {
            assert!(PRIORITY.contains(action));
        }
        assert_eq!(GROUPS.into_iter().flatten().count(), PRIORITY.len());
    }

    #[test]
    fn labels_count_only_where_there_can_be_several() {
        assert_eq!(Pause.menu_label(1, "downloads"), "Pause");
        assert_eq!(Pause.menu_label(3, "downloads"), "Pause 3 downloads");
        assert_eq!(
            Recycle.menu_label(2, "downloads"),
            "Move 2 files to Recycle Bin"
        );
        assert_eq!(Cancel.bar_label(2), "Cancel downloads (2)");
        assert_eq!(Open.bar_label(1), "Open");
    }

    #[test]
    fn an_upload_is_offered_nothing_that_touches_the_users_file() {
        use multi_streams_types::fakes::upload;
        use multi_streams_types::state::Transfer;
        use multi_streams_types::upload::{Question, QuestionId, QuestionKind};
        let mut held = upload(1, 0);
        for status in [
            DownloadStatus::Downloading,
            DownloadStatus::Queued { place: 0, since: 0 },
            DownloadStatus::Paused { since: 0 },
            failed(Error::other("x"), true),
            failed(Error::other("x"), false),
        ] {
            held.info.status = status;
            let offered = all(Item::Live(&held));
            for never in [Cancel, Recycle, DownloadAgain, RefreshLink, FixLink] {
                assert!(!offered.contains(&never), "{never:?} for {offered:?}");
            }
        }
        // One that may be gone on with never begins a second one.
        held.info.status = failed(Error::other("x"), true);
        assert_eq!(next_step(Item::Live(&held)), Some(Retry));
        held.info.status = failed(Error::other("x"), false);
        assert_eq!(next_step(Item::Live(&held)), Some(UploadAgain));

        held.info.status = DownloadStatus::Paused { since: 0 };
        let Transfer::Upload(transfer) = &mut held.transfer else {
            panic!("made as an upload")
        };
        transfer.details.question = Some(Question {
            id: QuestionId(1),
            file: None,
            kind: QuestionKind::PartMissing,
        });
        assert_eq!(
            all(Item::Live(&held)),
            [Answer, Open, Reveal, CopyLink, StopUpload]
        );
        // What a failed one left on a server that is full can be deleted there.
        held.info.status = failed(Error::other("x"), true);
        assert!(!all(Item::Live(&held)).contains(&StopUpload));
        let Transfer::Upload(transfer) = &mut held.transfer else {
            panic!("made as an upload")
        };
        let file = &mut transfer.details.files[0];
        file.partial_name = file.final_name.partial("abcd1234");
        file.sent_mark = 5;
        let offered = all(Item::Live(&held));
        assert!(offered.contains(&StopUpload) && offered.contains(&Remove));

        let past = finished(&held);
        assert_eq!(
            all(Item::Past(&past)),
            [CheckAgain, Open, Reveal, CopyLink, Remove]
        );
    }

    #[test]
    fn a_mixed_selection_names_what_is_in_it() {
        let (one, two) = (download(1, 0), multi_streams_types::fakes::upload(2, 0));
        let groups = offers(&[Item::Live(&one), Item::Live(&two)]);
        let find = |action: Action| {
            let mut offers = groups.iter().flatten();
            offers.find(|offer| offer.action == action).unwrap()
        };
        let pause = find(Pause);
        assert_eq!(
            pause.action.menu_label(pause.targets.len(), pause.noun),
            "Pause 2 transfers"
        );
        assert_eq!(find(Cancel).targets, [one.id()]);
        assert_eq!(find(StopUpload).targets, [two.id()]);
    }

    #[test]
    fn the_details_lead_with_the_next_step() {
        let running = download(1, 0);
        assert_eq!(main_actions(Item::Live(&running)), [Pause, Reveal]);
        let past = finished(&running);
        assert_eq!(main_actions(Item::Past(&past)), [Open, Reveal]);
        assert_eq!(next_step(Item::Past(&past)), None);
    }
}
