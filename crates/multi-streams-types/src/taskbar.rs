//! The progress the taskbar button shows for every download together.

use crate::state::{Details, Download, DownloadStatus, FinishedDownload, Transfer};

/// What the taskbar needs to know of a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarDownload<'a> {
    pub status: &'a DownloadStatus,
    /// 0 when the size isn't known ahead of time.
    pub total_bytes: u64,
    /// Of `total_bytes`, what isn't fetched: see [`Download::wanted_bytes`].
    pub unwanted_bytes: u64,
    pub bytes_downloaded: u64,
}

impl TaskbarDownload<'_> {
    pub fn wanted_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.unwanted_bytes)
    }
}

impl<'a> From<&'a Download> for TaskbarDownload<'a> {
    fn from(download: &'a Download) -> Self {
        Self {
            status: &download.info.status,
            total_bytes: download.info.total_bytes,
            unwanted_bytes: match &download.transfer {
                Transfer::Torrent(torrent) => torrent.details.skipped_bytes,
                Transfer::Nzb(nzb) => nzb.details.missing_bytes,
                Transfer::Http(_) | Transfer::Telegram(_) | Transfer::Upload(_) => 0,
            },
            bytes_downloaded: download.info.bytes_downloaded,
        }
    }
}

impl Download {
    /// What it fetches: all of it, bar a torrent's pieces no chosen file needs and an NZB's
    /// articles the server doesn't have.
    pub fn wanted_bytes(&self) -> u64 {
        TaskbarDownload::from(self).wanted_bytes()
    }
}

impl FinishedDownload {
    /// What it fetched: see [`Download::wanted_bytes`].
    pub fn wanted_bytes(&self) -> u64 {
        let unwanted = match &self.details {
            Details::Torrent(torrent) => torrent.skipped_bytes,
            Details::Nzb(nzb) => nzb.missing_bytes,
            Details::Http(_) | Details::Telegram(_) | Details::Upload(_) => 0,
        };
        self.info.total_bytes.saturating_sub(unwanted)
    }
}

/// What the taskbar button shows. Progress runs from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TaskbarProgress {
    None,
    Normal(f64),
    /// Nothing is downloading, but something is paused partway.
    Paused(f64),
    /// Something is downloading, with no telling how far along it is.
    Indeterminate,
}

/// The progress of the downloads running, or of the paused ones when none is. Those whose size
/// isn't known don't count towards it.
pub fn taskbar_progress<'a>(
    downloads: impl IntoIterator<Item = TaskbarDownload<'a>>,
) -> TaskbarProgress {
    /// Sums wide enough for any number of downloads.
    #[derive(Default)]
    struct Sum {
        count: usize,
        wanted: u128,
        downloaded: u128,
    }

    impl Sum {
        fn add(&mut self, download: &TaskbarDownload<'_>) {
            self.count += 1;
            let wanted = download.wanted_bytes();
            if wanted > 0 {
                self.wanted += u128::from(wanted);
                self.downloaded += u128::from(download.bytes_downloaded);
            }
        }

        fn progress(&self) -> Option<f64> {
            (self.wanted > 0).then(|| (self.downloaded as f64 / self.wanted as f64).min(1.0))
        }
    }

    let (mut running, mut paused) = (Sum::default(), Sum::default());
    for download in downloads {
        match download.status {
            DownloadStatus::Downloading => running.add(&download),
            DownloadStatus::Paused { .. } => paused.add(&download),
            _ => {}
        }
    }
    if running.count > 0 {
        running
            .progress()
            .map_or(TaskbarProgress::Indeterminate, TaskbarProgress::Normal)
    } else {
        paused
            .progress()
            .map_or(TaskbarProgress::None, TaskbarProgress::Paused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Error, ErrorKind};
    use multi_streams_testkit::Random;

    const DOWNLOADING: &DownloadStatus = &DownloadStatus::Downloading;
    const PAUSED: &DownloadStatus = &DownloadStatus::Paused { since: 0 };
    const COMPLETED: &DownloadStatus = &DownloadStatus::Completed { at: 0 };
    const QUEUED: &DownloadStatus = &DownloadStatus::Queued { place: 0, since: 0 };

    fn download(status: &DownloadStatus, total: u64, downloaded: u64) -> TaskbarDownload<'_> {
        without(status, total, 0, downloaded)
    }

    fn without(
        status: &DownloadStatus,
        total: u64,
        unwanted: u64,
        downloaded: u64,
    ) -> TaskbarDownload<'_> {
        TaskbarDownload {
            status,
            total_bytes: total,
            unwanted_bytes: unwanted,
            bytes_downloaded: downloaded,
        }
    }

    // --- e2e/taskbarProgress.spec.ts ---

    #[test]
    fn nothing_active_clears_the_progress_bar() {
        assert_eq!(taskbar_progress([]), TaskbarProgress::None);
        let failed = DownloadStatus::Failed {
            error: Error::new(ErrorKind::Other, "x"),
            resumable: true,
        };
        let not_active = [
            download(COMPLETED, 1000, 1000),
            download(&failed, 1000, 200),
            download(QUEUED, 1000, 0),
        ];
        assert_eq!(taskbar_progress(not_active), TaskbarProgress::None);
    }

    #[test]
    fn downloading_calculates_combined_progress_in_normal_mode() {
        assert_eq!(
            taskbar_progress([download(DOWNLOADING, 1000, 500)]),
            TaskbarProgress::Normal(0.5)
        );
        // (300 + 900) / (1000 + 2000)
        let several = [
            download(DOWNLOADING, 1000, 300),
            download(DOWNLOADING, 2000, 900),
        ];
        assert_eq!(taskbar_progress(several), TaskbarProgress::Normal(0.4));
    }

    #[test]
    fn paused_only_shows_paused_progress_when_nothing_is_downloading() {
        assert_eq!(
            taskbar_progress([download(PAUSED, 1000, 250)]),
            TaskbarProgress::Paused(0.25)
        );
        // (500 + 1500) / (2000 + 2000)
        let several = [download(PAUSED, 2000, 500), download(PAUSED, 2000, 1500)];
        assert_eq!(taskbar_progress(several), TaskbarProgress::Paused(0.5));
        let mixed = [download(PAUSED, 2000, 500), download(DOWNLOADING, 100, 10)];
        assert_eq!(taskbar_progress(mixed), TaskbarProgress::Normal(0.1));
    }

    #[test]
    fn unknown_size_downloading_shows_indeterminate_mode() {
        assert_eq!(
            taskbar_progress([download(DOWNLOADING, 0, 500)]),
            TaskbarProgress::Indeterminate
        );
        // With one size known and one not, the known one decides.
        let mixed = [
            download(DOWNLOADING, 0, 500),
            download(DOWNLOADING, 1000, 750),
        ];
        assert_eq!(taskbar_progress(mixed), TaskbarProgress::Normal(0.75));
        // Paused, it would only look as if something was going on.
        assert_eq!(
            taskbar_progress([download(PAUSED, 0, 500)]),
            TaskbarProgress::None
        );
    }

    #[test]
    fn nzb_with_missing_articles_reaches_100_using_wanted_bytes() {
        let nzb = without(DOWNLOADING, 1000, 100, 900);
        assert_eq!(nzb.wanted_bytes(), 900);
        assert_eq!(taskbar_progress([nzb]), TaskbarProgress::Normal(1.0));
    }

    #[test]
    fn torrent_with_skipped_files_reaches_100_using_wanted_bytes() {
        let torrent = without(DOWNLOADING, 1000, 200, 400);
        assert_eq!(torrent.wanted_bytes(), 800);
        assert_eq!(taskbar_progress([torrent]), TaskbarProgress::Normal(0.5));
        assert_eq!(
            taskbar_progress([without(DOWNLOADING, 1000, 200, 800)]),
            TaskbarProgress::Normal(1.0)
        );
        assert_eq!(
            taskbar_progress([without(PAUSED, 1000, 200, 600)]),
            TaskbarProgress::Paused(0.75)
        );
    }

    // --- new ---

    #[test]
    fn progress_is_always_between_none_and_all() {
        let statuses = [DOWNLOADING, PAUSED, COMPLETED, QUEUED];
        for seed in 0..2000 {
            let mut random = Random(seed);
            let number = |random: &mut Random| match random.below(4) {
                0 => 0,
                1 => u64::MAX - random.below(3),
                _ => random.below(1000),
            };
            let count = random.below(5);
            let downloads: Vec<_> = (0..count)
                .map(|_| {
                    let status = statuses[random.below(4) as usize];
                    let total = number(&mut random);
                    let unwanted = number(&mut random);
                    without(status, total, unwanted, number(&mut random))
                })
                .collect();
            let has = |status| downloads.iter().any(|download| download.status == status);
            match taskbar_progress(downloads.iter().copied()) {
                TaskbarProgress::Normal(progress) => {
                    assert!(has(DOWNLOADING) && (0.0..=1.0).contains(&progress));
                }
                TaskbarProgress::Paused(progress) => {
                    assert!(!has(DOWNLOADING) && has(PAUSED));
                    assert!((0.0..=1.0).contains(&progress));
                }
                TaskbarProgress::Indeterminate => assert!(has(DOWNLOADING)),
                TaskbarProgress::None => assert!(!has(DOWNLOADING)),
            }
        }
    }
}
