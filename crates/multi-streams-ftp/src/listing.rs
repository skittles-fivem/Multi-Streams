//! Taking listings apart. What a server says is there is not to be trusted: names that lead
//! elsewhere are left out, and no listing takes more memory than it may.

use multi_streams_types::remote::{
    EntryKind, Listing, MOST_ENTRIES, RemoteEntry, RemoteName, RemotePath,
};
use multi_streams_types::state::UnixMillis;

/// The longest line that is looked at. A name has 255 bytes at the most.
const LONGEST_LINE: usize = 8 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    /// `type=file;size=1;modify=20260102030405; name`
    Mlsd,
    /// Made for people: as `ls` has it, or DOS. Its times often lack the year or the zone, so they
    /// are not read at all.
    List,
}

/// A listing on its way in.
pub(crate) struct Lines {
    format: Format,
    buffer: Vec<u8>,
    /// The rest of a line that is too long.
    skips: bool,
    listing: Listing,
    unread: bool,
}

/// All of a listing.
pub(crate) struct Listed {
    pub listing: Listing,
    /// There were lines that made no sense, or too many. Something that isn't in it may be there.
    pub is_unclear: bool,
}

impl Lines {
    pub fn new(folder: &RemotePath, format: Format) -> Self {
        Self {
            format,
            buffer: Vec::new(),
            skips: false,
            listing: Listing {
                folder: folder.clone(),
                ..Listing::default()
            },
            unread: false,
        }
    }

    /// `false` once it is full: the rest is of no use.
    pub fn feed(&mut self, mut bytes: &[u8]) -> bool {
        while let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            self.keep(&bytes[..end]);
            bytes = &bytes[end + 1..];
            if !self.end_line() {
                return false;
            }
        }
        self.keep(bytes);
        true
    }

    pub fn finish(mut self) -> Listed {
        self.end_line();
        Listed {
            is_unclear: self.unread || self.listing.is_cut,
            listing: self.listing,
        }
    }

    fn keep(&mut self, part: &[u8]) {
        self.skips |= self.buffer.len() + part.len() > LONGEST_LINE;
        if !self.skips {
            self.buffer.extend_from_slice(part);
        }
    }

    fn end_line(&mut self) -> bool {
        let line = std::mem::take(&mut self.buffer);
        let line = line.strip_suffix(b"\r").unwrap_or(&line);
        let read = match std::mem::take(&mut self.skips) {
            true => Line::Nonsense,
            false if line.is_empty() => Line::Nothing,
            false => match self.format {
                Format::Mlsd => facts_line(line),
                Format::List => list_line(line),
            },
        };
        match read {
            Line::Nothing => {}
            Line::BadName => self.listing.skipped = self.listing.skipped.saturating_add(1),
            Line::Nonsense => {
                self.unread = true;
                self.listing.skipped = self.listing.skipped.saturating_add(1);
            }
            Line::Entry(_) if self.listing.entries.len() >= MOST_ENTRIES => {
                self.listing.is_cut = true;
                return false;
            }
            Line::Entry(entry) => self.listing.entries.push(entry),
        }
        true
    }
}

enum Line {
    Entry(RemoteEntry),
    /// Nothing to show: the folder itself, the one above, a heading.
    Nothing,
    /// A name that could do harm. It can't be any that Multi Streams would ask for.
    BadName,
    Nonsense,
}

fn entry(name: &[u8], kind: EntryKind, size: Option<u64>, modified: Option<UnixMillis>) -> Line {
    if matches!(name, b"." | b"..") {
        return Line::Nothing;
    }
    match RemoteName::new(name) {
        Some(name) => Line::Entry(RemoteEntry {
            name,
            kind,
            size: size.filter(|_| kind == EntryKind::File),
            modified,
        }),
        None => Line::BadName,
    }
}

/// What `MLSD` and `MLST` say of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// `None` if it doesn't say, or if it is a link or a device.
    pub kind: Option<EntryKind>,
    pub size: Option<u64>,
    pub modified: Option<UnixMillis>,
    /// It is the folder that was listed, or the one above it.
    is_itself: bool,
}

/// The facts and the name in one line. `None` if it isn't one.
fn facts(line: &[u8]) -> Option<(Facts, &[u8])> {
    let space = line.iter().position(|byte| *byte == b' ')?;
    let (given, name) = (&line[..space], &line[space + 1..]);
    let mut facts = Facts::default();
    for fact in given.split(|byte| *byte == b';') {
        if fact.is_empty() {
            continue;
        }
        let (key, value) = std::str::from_utf8(fact).ok()?.split_once('=')?;
        match key.to_ascii_lowercase().as_str() {
            "type" => match value.to_ascii_lowercase().as_str() {
                "file" => facts.kind = Some(EntryKind::File),
                "dir" => facts.kind = Some(EntryKind::Folder),
                "cdir" | "pdir" => {
                    facts.kind = Some(EntryKind::Folder);
                    facts.is_itself = true;
                }
                _ => {}
            },
            "size" => facts.size = number(value.as_bytes()),
            "modify" => facts.modified = time(value.as_bytes()),
            _ => {}
        }
    }
    Some((facts, name))
}

fn facts_line(line: &[u8]) -> Line {
    match facts(line) {
        Some((facts, _)) if facts.is_itself => Line::Nothing,
        Some((facts, name)) => {
            let kind = facts.kind.unwrap_or(EntryKind::Other);
            entry(name, kind, facts.size, facts.modified)
        }
        None => Line::Nonsense,
    }
}

/// The answer to `MLST`: ` type=file;size=1; /a b`, between two other lines.
pub(crate) fn facts_of_reply(text: &str) -> Option<Facts> {
    let mut lines = text.lines().skip(1);
    let line = lines.find(|line| line.starts_with(' '))?;
    let (facts, _) = facts(&line.as_bytes()[1..])?;
    (facts != Facts::default()).then_some(facts)
}

fn list_line(line: &[u8]) -> Line {
    if line.starts_with(b"total ") && number(&line[6..]).is_some() {
        return Line::Nothing;
    }
    unix_line(line)
        .or_else(|| dos_line(line))
        .unwrap_or(Line::Nonsense)
}

/// Its next word, and what comes after it.
fn word(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let line = line.trim_ascii_start();
    let end = line.iter().position(|byte| *byte == b' ');
    let (word, rest) = line.split_at(end.unwrap_or(line.len()));
    (!word.is_empty()).then_some((word, rest))
}

/// `-rw-r--r-- 1 owner group 1234 Jan  2 03:04 name`
fn unix_line(line: &[u8]) -> Option<Line> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let (mode, mut rest) = word(line)?;
    let kind = match mode.first()? {
        b'-' => EntryKind::File,
        b'd' => EntryKind::Folder,
        b'l' | b'b' | b'c' | b'p' | b's' => EntryKind::Other,
        _ => return None,
    };
    if mode.len() < 10 {
        return None;
    }
    // How many words come before the size differs: some leave out the group. The month tells.
    let mut size = None;
    for _ in 0..8 {
        let (now, after) = word(rest)?;
        let is_month = std::str::from_utf8(now)
            .is_ok_and(|now| MONTHS.contains(&now.to_ascii_lowercase().as_str()));
        // Someone may be called May.
        if is_month
            && size.is_some()
            && let Some(mut name) = after_date(after)
        {
            if mode[0] == b'l'
                && let Some(end) = name.windows(4).position(|four| four == b" -> ")
            {
                name = &name[..end];
            }
            return Some(entry(name, kind, size, None));
        }
        size = number(now);
        rest = after;
    }
    None
}

/// What follows ` 2 03:04 ` or ` 2 2025 `. One space ends it, and the name may begin with another.
fn after_date(line: &[u8]) -> Option<&[u8]> {
    let (day, line) = word(line)?;
    number(day).filter(|day| (1..=31).contains(day))?;
    let (when, line) = word(line)?;
    let is_time = when.iter().all(|b| b.is_ascii_digit() || *b == b':');
    line.strip_prefix(b" ").filter(|_| is_time)
}

/// `01-02-26  03:04AM       <DIR>          name`, or its size in place of `<DIR>`
fn dos_line(line: &[u8]) -> Option<Line> {
    let (date, rest) = word(line)?;
    let parts: Vec<&[u8]> = date.split(|byte| *byte == b'-').collect();
    if parts.len() != 3 || parts.iter().any(|part| number(part).is_none()) {
        return None;
    }
    let (time, rest) = word(rest)?;
    if !time.contains(&b':') {
        return None;
    }
    let (what, rest) = word(rest)?;
    let (kind, size) = match what {
        b"<DIR>" => (EntryKind::Folder, None),
        _ if what.starts_with(b"<") => (EntryKind::Other, None),
        _ => (EntryKind::File, Some(number(what)?)),
    };
    Some(entry(rest.trim_ascii_start(), kind, size, None))
}

fn number(digits: &[u8]) -> Option<u64> {
    let is_plain = !digits.is_empty() && digits.iter().all(u8::is_ascii_digit);
    std::str::from_utf8(digits)
        .ok()
        .filter(|_| is_plain)?
        .parse()
        .ok()
}

/// `20260102030405`, with or without parts of a second, in UTC.
fn time(text: &[u8]) -> Option<UnixMillis> {
    let whole = text.split(|byte| *byte == b'.').next()?;
    if whole.len() != 14 {
        return None;
    }
    let part = |from: usize, to: usize| number(&whole[from..to]).map(|n| n as i64);
    let (year, month, day) = (part(0, 4)?, part(4, 6)?, part(6, 8)?);
    let (hour, minute, second) = (part(8, 10)?, part(10, 12)?, part(12, 14)?);
    let fits = (1..=12).contains(&month) && (1..=31).contains(&day);
    if !fits || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970, with the year beginning in March so that a leap day is its last.
    let year = if month <= 2 { year - 1 } else { year };
    let (era, of_era) = (year.div_euclid(400), year.rem_euclid(400));
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    fn read(format: Format, text: &[u8]) -> Listed {
        let mut lines = Lines::new(&RemotePath::ROOT, format);
        assert!(lines.feed(text));
        lines.finish()
    }

    /// "F name size" or "D name" or "O name"
    fn shown(listed: &Listed) -> Vec<String> {
        let entries = listed.listing.entries.iter();
        entries
            .map(|entry| match entry.kind {
                EntryKind::File => format!("F {} {}", entry.name, entry.size.unwrap()),
                EntryKind::Folder => format!("D {}", entry.name),
                EntryKind::Other => format!("O {}", entry.name),
            })
            .collect()
    }

    #[test]
    fn facts_as_both_servers_of_a_ps5_give_them() {
        let text = b"type=cdir;size=0; .\r\n\
            type=dir;size=0;modify=20260102030405; ..\r\n\
            type=file;size=5000000000;modify=20260102030405; a b; c=d.pkg\r\n\
            type=dir;size=0;modify=1; x\r\n\
            Type=OS.unix=slink:/etc;Size=3; link\r\n\
            type=file;size=2;  y\r\n";
        let listed = read(Format::Mlsd, text);
        let expected = ["F a b; c=d.pkg 5000000000", "D x", "O link", "F  y 2"];
        assert_eq!(shown(&listed), expected);
        assert_eq!(listed.listing.entries[0].modified, Some(1_767_323_045_000));
        assert_eq!(listed.listing.entries[1].modified, None);
        assert_eq!(listed.listing.skipped, 0);
        assert!(!listed.is_unclear);
    }

    #[test]
    fn names_that_lead_elsewhere_are_left_out_and_counted() {
        let listed = read(
            Format::Mlsd,
            b"type=file;size=1; ../x\r\ntype=file;size=1; a\\b\r\ntype=file;size=1; a\0\r\n\
              type=file;size=1; ok\r\n",
        );
        assert_eq!(shown(&listed), ["F ok 1"]);
        // None of them can be a name that was looked for.
        assert_eq!((listed.listing.skipped, listed.is_unclear), (3, false));
        let listed = read(Format::Mlsd, b"nonsense\r\ntype=file;size=1; ok");
        assert_eq!(shown(&listed), ["F ok 1"]);
        assert_eq!((listed.listing.skipped, listed.is_unclear), (1, true));
        let long = [&b"type=file; ".repeat(1000)[..], b"\ntype=dir; z\n"].concat();
        let listed = read(Format::Mlsd, &long);
        assert_eq!(shown(&listed), ["D z"]);
        assert!(listed.is_unclear);
    }

    #[test]
    fn lists_made_for_people() {
        let listed = read(
            Format::List,
            b"total 12\r\n\
              drwxrwxrwx 1 0 0 0 Jan 02 03:04 .\r\n\
              -rwxrwxrwx 1 0 0 5000000000 Dec 27 03:04 a  b.pkg\r\n\
              drwxr-xr-x   2 me   my group  4096 Jan  2  2025 dir\n\
              -rw-r--r-- 1 may 12 Feb  1 2025  two\r\n\
              lrwxrwxrwx 1 0 0 4 Jan 02 03:04 link -> /etc\r\n\
              01-02-26  03:04AM       <DIR>          My Folder\r\n\
              01-02-2026  03:04PM             1234 f.txt\r\n",
        );
        let expected = [
            "F a  b.pkg 5000000000",
            "D dir",
            "F  two 12",
            "O link",
            "D My Folder",
            "F f.txt 1234",
        ];
        assert_eq!(shown(&listed), expected);
        assert!(!listed.is_unclear);
        let odd = read(
            Format::List,
            b"-rw 1 0 0 1 Jan 1 00:00 x\r\n+i8388621.48594,r,s280,\tx\n",
        );
        assert!(odd.listing.entries.is_empty() && odd.is_unclear);
    }

    #[test]
    fn an_answer_about_one_file() {
        let facts = |text| facts_of_reply(text).map(|facts| (facts.kind, facts.size));
        let file = "Listing /a b\n type=file;size=5000000000;modify=2;unix.mode=0777; /a b\nOK";
        assert_eq!(
            facts(file),
            Some((Some(EntryKind::File), Some(5_000_000_000)))
        );
        let folder = "Listing /a\n type=dir;size=1; /a\nOK";
        assert_eq!(facts(folder), Some((Some(EntryKind::Folder), Some(1))));
        // The first line has the path in it, which can be anything.
        assert_eq!(facts("Listing type=dir;size=1; x\nOK"), None);
        for bad in ["", "OK", "x\n nothing here\nOK", "x\n  \nOK"] {
            assert_eq!(facts(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn times_in_utc() {
        let of = |text: &str| time(text.as_bytes()).map(|time| time / 1000);
        assert_eq!(of("19700101000000"), Some(0));
        assert_eq!(of("20000229000000.123"), Some(951_782_400));
        assert_eq!(of("20240229235959"), Some(1_709_251_199));
        assert_eq!(of("21000101000000"), Some(4_102_444_800));
        for bad in [
            "",
            "2024",
            "20241301000000",
            "2024010100000x",
            "20240100000000",
        ] {
            assert_eq!(of(bad), None, "{bad}");
        }
    }

    #[test]
    fn no_more_entries_than_may_be() {
        let line = b"type=file;size=1; a\r\n";
        let mut lines = Lines::new(&RemotePath::ROOT, Format::Mlsd);
        assert!(lines.feed(&line.repeat(MOST_ENTRIES)));
        assert!(!lines.feed(line));
        let listed = lines.finish();
        assert_eq!(listed.listing.entries.len(), MOST_ENTRIES);
        assert!(listed.listing.is_cut && listed.is_unclear);
    }

    #[test]
    fn random_listings_come_out_the_same_however_they_are_split() {
        let mut random = Random(3);
        let parts: [&[u8]; 14] = [
            b"type=file;",
            b"type=dir;",
            b"size=12;",
            b"size=99999999999999999999;",
            b"modify=20260102030405;",
            b" ",
            b"\r\n",
            b"\n",
            b"-rwxrwxrwx 1 0 0 7 Jan 02 03:04 a",
            b"01-02-26  03:04AM  <DIR>  b",
            b"..",
            b"/",
            b"\xff\0",
            b"x",
        ];
        for round in 0..20_000 {
            let format = random.one_of(&[Format::Mlsd, Format::List]);
            let count = random.below(12);
            let text: Vec<u8> = (0..count)
                .flat_map(|_| random.one_of(&parts))
                .copied()
                .collect();
            let whole = read(format, &text);
            let mut lines = Lines::new(&RemotePath::ROOT, format);
            let mut rest = &text[..];
            while !rest.is_empty() {
                let size = random.within(1, 7) as usize;
                let (now, later) = rest.split_at(size.min(rest.len()));
                assert!(lines.feed(now));
                rest = later;
            }
            let split = lines.finish();
            assert_eq!(whole.listing, split.listing, "round {round}: {text:?}");
            assert_eq!(whole.is_unclear, split.is_unclear);
            let count = whole.listing.entries.len() + whole.listing.skipped as usize;
            assert!(count <= text.iter().filter(|b| **b == b'\n').count() + 1);
            for entry in &whole.listing.entries {
                // Whatever a server says, it can be asked for in one command and leads nowhere else.
                assert!(RemoteName::new(entry.name.as_bytes()).is_some());
            }
            let _ = facts_of_reply(&String::from_utf8_lossy(&text));
        }
    }
}
