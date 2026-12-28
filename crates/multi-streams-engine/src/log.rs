//! The local log (99, G7). It is never sent anywhere.
//!
//! It holds what went wrong and when, by the ids of downloads. Never a sign-in, a password, or
//! more of a link than its host and path: [`scrub`] sees to that for texts that come from
//! elsewhere, such as an error's.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use multi_streams_types::schedule::LocalDateTime;
use multi_streams_types::state::UnixMillis;

const LARGEST: u64 = 5 * 1024 * 1024;
/// The one being written, and those before it.
const FILES: u32 = 3;
const LONGEST_LINE: usize = 2000;

/// Writes on a thread of its own, so that a slow disk holds nothing up.
pub(crate) struct Log {
    lines: Option<Sender<String>>,
    writer: Option<JoinHandle<()>>,
}

impl Log {
    pub fn new(folder: PathBuf) -> Self {
        Self::with_size(folder, LARGEST)
    }

    fn with_size(folder: PathBuf, largest: u64) -> Self {
        let (lines, received) = channel::<String>();
        let writer = std::thread::Builder::new()
            .name("multi-streams-log".into())
            .spawn(move || {
                let mut open = None;
                for line in received {
                    // A log that can't be written is no reason to stop anything.
                    if write(&folder, &mut open, largest, &line).is_err() {
                        open = None;
                    }
                }
            });
        let writer = writer.ok();
        Self {
            lines: writer.is_some().then_some(lines),
            writer,
        }
    }

    pub fn write(&self, at: UnixMillis, text: &str) {
        if let Some(lines) = &self.lines {
            let _ = lines.send(format!("{} {}\n", stamp(at), scrub(text)));
        }
    }
}

/// Waits for the lines written so far.
impl Drop for Log {
    fn drop(&mut self) {
        self.lines = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn name(number: u32) -> String {
    match number {
        0 => "multi-streams.log".to_owned(),
        n => format!("multi-streams.{n}.log"),
    }
}

fn write(
    folder: &Path,
    open: &mut Option<(File, u64)>,
    largest: u64,
    line: &str,
) -> std::io::Result<()> {
    if open.as_ref().is_some_and(|(_, size)| *size >= largest) {
        *open = None;
        let _ = fs::remove_file(folder.join(name(FILES - 1)));
        for number in (0..FILES - 1).rev() {
            let _ = fs::rename(folder.join(name(number)), folder.join(name(number + 1)));
        }
    }
    if open.is_none() {
        fs::create_dir_all(folder)?;
        let path = folder.join(name(0));
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata()?.len();
        *open = Some((file, size));
    }
    if let Some((file, size)) = open {
        file.write_all(line.as_bytes())?;
        *size += line.len() as u64;
    }
    Ok(())
}

/// In UTC, so that a log reads the same wherever it came from.
fn stamp(at: UnixMillis) -> String {
    let time = LocalDateTime::at(at, &|_: UnixMillis| 0);
    let date = time
        .date()
        .map_or_else(String::new, |date| date.to_string());
    let seconds = at.rem_euclid(60_000) / 1000;
    let minutes = time.minute_of_day();
    format!(
        "{date} {:02}:{:02}:{seconds:02}Z",
        minutes / 60,
        minutes % 60
    )
}

/// One line, with every link cut down to its host and path.
fn scrub(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let link_start = at + 3;
        out.push_str(&rest[..link_start]);
        rest = &rest[link_start..];
        let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`');
        let link = &rest[..rest.find(ends).unwrap_or(rest.len())];
        // These may be in a link, or close what it stands in: then they are the last of it.
        let count = |link: &str, sign: char| link.matches(sign).count();
        let link = match link.strip_suffix(')') {
            Some(inner) if count(link, ')') > count(link, '(') => inner,
            _ => link.strip_suffix('\'').unwrap_or(link),
        };
        rest = &rest[link.len()..];
        let shown = link.split(['?', '#']).next().unwrap_or_default();
        let host_end = shown.find(['/', '\\']).unwrap_or(shown.len());
        let (host, path) = shown.split_at(host_end);
        out.push_str(host.rsplit('@').next().unwrap_or_default());
        out.push_str(path);
    }
    out.push_str(rest);
    // A magnet link has no host, and all of it says what is downloaded.
    if let Some(at) = out.to_ascii_lowercase().find("magnet:") {
        out.truncate(at);
        out.push_str("magnet link");
    }
    let clean = out.chars().map(|c| if c.is_control() { ' ' } else { c });
    clean.take(LONGEST_LINE).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;

    #[test]
    fn links_lose_their_logins_and_queries() {
        for (text, clean) in [
            (
                "GET https://me:pw@host.example/a/b.zip?sig=SECRET#x failed",
                "GET https://host.example/a/b.zip failed",
            ),
            (
                "(http://h?token=1) and http://a:b@c",
                "(http://h) and http://c",
            ),
            ("two\r\nlines", "two  lines"),
            ("see magnet:?xt=urn:btih:SECRET", "see magnet link"),
            (
                "GET https://h/file(1).zip?sig=SECRET failed",
                "GET https://h/file(1).zip failed",
            ),
            ("(see https://h/file(1).zip)", "(see https://h/file(1).zip)"),
            ("https://me:p)SECRET@h/a", "https://h/a"),
            ("https://me:p'SECRET@h/it's?t=SECRET", "https://h/it's"),
            ("'http://h?token=1' and", "'http://h' and"),
            // An @ in a path is no login.
            ("http://h/a@b", "http://h/a@b"),
        ] {
            assert_eq!(scrub(text), clean);
        }
    }

    #[test]
    fn a_long_log_moves_on_and_only_three_files_are_kept() {
        let folder = TestFolder::new();
        {
            let log = Log::with_size(folder.join("logs"), 200);
            for n in 0..50 {
                log.write(1_798_329_600_000, &format!("line {n}"));
            }
        }
        let logs = folder.join("logs");
        assert_eq!(
            multi_streams_testkit::folder::names_in(&logs),
            [
                "multi-streams.1.log",
                "multi-streams.2.log",
                "multi-streams.log"
            ]
        );
        let last = fs::read_to_string(logs.join("multi-streams.log")).unwrap();
        assert!(last.contains("Z line 49\n"), "{last}");
        assert!(last.len() < 300);
    }

    #[test]
    fn times_are_written_in_utc() {
        assert_eq!(stamp(1_798_416_061_999), "2026-12-28 00:01:01Z");
    }
}
