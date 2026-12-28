//! One JSON file, read and saved whole.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use multi_streams_types::error::Error;
use serde_json::Value;

use crate::Notice;
use crate::disk::{Disk, TRIES, is_temporary, move_to_free, replace_file, retry, write_to_free};

/// What a whole file is.
#[derive(Clone, Copy)]
pub(crate) enum Shape {
    Object,
    List,
}

/// How much one kind of file can honestly hold. More is damage, and reading it could take the
/// memory of the whole computer.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    /// As it is on the disk.
    pub bytes: u64,
    /// About what it takes when read (see [`cost`]).
    pub memory: u64,
}

const MIB: u64 = 1024 * 1024;

impl Limits {
    pub const SETTINGS: Self = Self {
        bytes: 4 * MIB,
        memory: 64 * MIB,
    };
    pub const USAGE: Self = Self::SETTINGS;
    pub const HISTORY: Self = Self {
        bytes: 128 * MIB,
        memory: 512 * MIB,
    };
    /// For the progress of millions of blocks over several networks.
    pub const MANIFEST: Self = Self {
        bytes: 256 * MIB,
        memory: 1024 * MIB,
    };

    pub fn allow(self, json: &[u8]) -> bool {
        json.len() as u64 <= self.bytes && cost(json) <= self.memory
    }
}

/// About the most bytes that reading `json` takes, found without reading it.
pub(crate) fn cost(json: &[u8]) -> u64 {
    // For each value in a list or object, which grow by doubling; for a node of an object; and for
    // the first few values of a list.
    const VALUE: u64 = 128;
    const OBJECT: u64 = 704;
    const LIST: u64 = 128;
    let mut cost = json.len() as u64;
    let mut in_text = false;
    let mut bytes = json.iter();
    while let Some(byte) = bytes.next() {
        cost += match byte {
            b'"' => {
                in_text = !in_text;
                0
            }
            b'\\' if in_text => {
                bytes.next();
                0
            }
            b',' if !in_text => VALUE,
            b'{' if !in_text => OBJECT,
            b'[' if !in_text => LIST,
            _ => 0,
        };
    }
    cost
}

pub(crate) enum Contents {
    Missing,
    Json(Value),
    /// As the original read it: some of its values are ones JSON or Unicode has no room for, and
    /// were replaced by U+FFFD or null. Saving it would lose what they were.
    Repaired(Value),
    /// Why it can't be what was saved. Quotes none of it.
    Damaged(String),
}

/// The JSON in a file; an error only if it can't be read, which may pass.
pub(crate) fn read_json(disk: &dyn Disk, path: &Path, limits: Limits) -> io::Result<Contents> {
    let bytes = match retry(disk, TRIES, || disk.read(path, limits.bytes)) {
        Ok(bytes) => bytes,
        Err(error) => {
            return match error.kind() {
                io::ErrorKind::NotFound => Ok(Contents::Missing),
                io::ErrorKind::FileTooLarge => Ok(too_large()),
                _ => Err(error),
            };
        }
    };
    Ok(if limits.allow(&bytes) {
        parse(&bytes)
    } else {
        too_large()
    })
}

fn too_large() -> Contents {
    Contents::Damaged("it is far too large".into())
}

fn parse(bytes: &[u8]) -> Contents {
    // Notepad may have put a byte order mark there.
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match serde_json::from_slice(text) {
        Ok(value) => Contents::Json(value),
        Err(error) => match serde_json::from_str(&repair(text)) {
            Ok(value) => Contents::Repaired(value),
            Err(_) => Contents::Damaged(format!(
                "it is not JSON from line {}, column {} on",
                error.line(),
                error.column()
            )),
        },
    }
}

/// Replaces what JavaScript reads and `serde_json` doesn't: bytes that aren't UTF-8, halves of a
/// surrogate pair, and numbers beyond an `f64`. One of those then costs no more than its own value.
fn repair(json: &[u8]) -> String {
    let json = String::from_utf8_lossy(json);
    let mut repaired = String::with_capacity(json.len());
    let mut rest = &*json;
    let mut in_text = false;
    while let Some(next) = rest.chars().next() {
        let length = if in_text {
            match next {
                '\\' => match surrogate(rest) {
                    Some(half) => {
                        let pair = rest.get(6..).and_then(surrogate);
                        if half < 0xdc00 && pair.is_some_and(|low| low >= 0xdc00) {
                            12
                        } else {
                            repaired.push('\u{fffd}');
                            rest = &rest[6..];
                            continue;
                        }
                    }
                    // The escaped character is no quote that ends the text.
                    None => 1 + rest[1..].chars().next().map_or(0, char::len_utf8),
                },
                _ => {
                    in_text = next != '"';
                    next.len_utf8()
                }
            }
        } else if next == '-' || next.is_ascii_digit() {
            let is_part = |c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E');
            let length = rest.find(|c| !is_part(c)).unwrap_or(rest.len());
            if rest[..length].parse().is_ok_and(f64::is_infinite) {
                repaired.push_str("null");
                rest = &rest[length..];
                continue;
            }
            length
        } else {
            in_text = next == '"';
            next.len_utf8()
        };
        let (kept, after) = rest.split_at(length);
        repaired.push_str(kept);
        rest = after;
    }
    repaired
}

/// The half of a pair that an escape at the start of `text` stands for.
fn surrogate(text: &str) -> Option<u16> {
    let digits = text.strip_prefix("\\u")?.get(..4)?;
    let is_hex = digits.bytes().all(|byte| byte.is_ascii_hexdigit());
    let unit = u16::from_str_radix(digits, 16).ok().filter(|_| is_hex)?;
    (0xd800..=0xdfff).contains(&unit).then_some(unit)
}

/// What a save writes.
pub(crate) struct Next {
    pub value: Value,
    /// It leaves out something the file held that isn't this app's to drop.
    pub copy: KeepCopy,
}

pub(crate) enum KeepCopy {
    No,
    /// Of the file as it is.
    AsItIs,
    /// Of this instead, where the file has a password in the clear.
    Of(Value),
}

impl From<Value> for Next {
    fn from(value: Value) -> Self {
        Self {
            value,
            copy: KeepCopy::No,
        }
    }
}

/// There must be only one for each path, as its lock is what keeps two saves from dropping each
/// other's change.
pub(crate) struct JsonFile {
    path: PathBuf,
    shape: Shape,
    limits: Limits,
    disk: Arc<dyn Disk>,
    /// Held while the file is used. In it, what the next `load` still has to tell: a change found
    /// the file damaged.
    turn: Mutex<Option<Notice>>,
}

impl JsonFile {
    pub fn new(path: PathBuf, shape: Shape, limits: Limits, disk: Arc<dyn Disk>) -> Self {
        Self {
            path,
            shape,
            limits,
            disk,
            turn: Mutex::new(None),
        }
    }

    fn read(&self) -> io::Result<Contents> {
        let contents = read_json(&*self.disk, &self.path, self.limits)?;
        let fits = match &contents {
            Contents::Json(value) | Contents::Repaired(value) => match self.shape {
                Shape::Object => value.is_object(),
                Shape::List => value.is_array(),
            },
            _ => true,
        };
        Ok(if fits {
            contents
        } else {
            Contents::Damaged("it holds something else".into())
        })
    }

    /// What is saved now, and what went wrong with it since the last call. Without a notice, `None`
    /// means nothing was saved.
    pub fn load(&self) -> (Option<Value>, Option<Notice>) {
        let mut turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let untold = turn.take();
        let file = self.path.clone();
        match self.read() {
            Ok(Contents::Missing) => (None, untold),
            Ok(Contents::Json(value) | Contents::Repaired(value)) => (Some(value), untold),
            Ok(Contents::Damaged(reason)) => {
                let notice = match self.set_aside() {
                    Ok(to) => Notice::SetAside { file, to, reason },
                    Err(error) => Notice::Stuck {
                        file,
                        reason,
                        error: Error::from_disk(&error),
                    },
                };
                (None, Some(notice))
            }
            Err(error) => {
                let error = Error::from_disk(&error);
                (None, Some(Notice::Unreadable { file, error }))
            }
        }
    }

    /// Replaces what is saved with what `change` makes of it; `None` from it leaves the file as it
    /// is. Fails, changing nothing, if the file is there but can't be read.
    pub fn update(
        &self,
        change: impl FnOnce(Option<Value>) -> Result<Option<Next>, Error>,
    ) -> Result<(), Error> {
        let mut turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let disk = |error: io::Error| Error::from_disk(&error);
        let mut was_repaired = false;
        let current = match self.read().map_err(disk)? {
            Contents::Missing => None,
            Contents::Json(value) => Some(value),
            Contents::Repaired(value) => {
                was_repaired = true;
                Some(value)
            }
            Contents::Damaged(reason) => {
                let to = self.set_aside().map_err(disk)?;
                let file = self.path.clone();
                *turn = Some(Notice::SetAside { file, to, reason });
                None
            }
        };
        let Some(next) = change(current)? else {
            return Ok(());
        };
        let bytes = format!("{:#}", next.value);
        if !self.limits.allow(bytes.as_bytes()) {
            // It would be set aside as damaged at the next launch.
            return Err(Error::other("There is too much to save"));
        }
        match next.copy {
            KeepCopy::No if !was_repaired => {}
            KeepCopy::Of(value) => self
                .write_aside(format!("{value:#}").as_bytes())
                .map_err(disk)?,
            KeepCopy::No | KeepCopy::AsItIs => self.copy_aside().map_err(disk)?,
        }
        replace_file(&*self.disk, &self.path, bytes.as_bytes(), TRIES).map_err(disk)
    }

    fn set_aside(&self) -> io::Result<PathBuf> {
        move_to_free(&*self.disk, &self.path, damaged_names(&self.path))
    }

    fn copy_aside(&self) -> io::Result<()> {
        let read = || self.disk.read(&self.path, self.limits.bytes);
        self.write_aside(&retry(&*self.disk, TRIES, read)?)
    }

    fn write_aside(&self, bytes: &[u8]) -> io::Result<()> {
        write_to_free(&*self.disk, &self.path, damaged_names(&self.path), bytes)
    }
}

/// `history.damaged-1.json`, and so on.
fn damaged_names(path: &Path) -> impl Iterator<Item = PathBuf> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    (1..10_000).map(move |n| path.with_file_name(format!("{stem}.damaged-{n}.json")))
}

/// Removes what saves cut short by a crash have left. Best effort.
pub(crate) fn clear_temporaries(disk: &dyn Disk, folder: &Path) {
    let is_ours = |name: &str| {
        name.find(".json").is_some_and(|end| {
            let file = &name[..end + ".json".len()];
            is_temporary(name, file)
        })
    };
    for entry in disk.list(folder).unwrap_or_default() {
        if !entry.is_folder && entry.name.to_str().is_some_and(is_ours) {
            let _ = disk.remove_file(&folder.join(&entry.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use serde_json::json;

    #[test]
    fn what_javascript_reads_is_read_and_loses_only_the_odd_value() {
        for (text, expected) in [
            (
                &br#"["\ud83d","\ud83d\ude00","\ude00\ud83d","\\ud83d"]"#[..],
                json!(["\u{fffd}", "😀", "\u{fffd}\u{fffd}", "\\ud83d"]),
            ),
            (
                b"[1e999,-1E+999,1e9,\"1e999\"]",
                json!([null, null, 1e9, "1e999"]),
            ),
            (b"{\"a\\\"\xE9\":2}", json!({ "a\"\u{fffd}": 2 })),
            (br#"["\ud83dx","\uD83D"]"#, json!(["\u{fffd}x", "\u{fffd}"])),
        ] {
            let Contents::Repaired(value) = parse(text) else {
                panic!("{}", String::from_utf8_lossy(text));
            };
            assert_eq!(value, expected);
        }
        assert!(matches!(
            parse(b"[\"\\ud83d\\ude00\", 1e5]"),
            Contents::Json(_)
        ));
        for damaged in [
            &b"[1e999"[..],
            b"[NaN]",
            b"\xFF\xFE{}",
            b"[\"\\ud8\"]",
            b"\0\0",
            b"[1e]",
            b"\"\\",
        ] {
            assert!(matches!(parse(damaged), Contents::Damaged(_)));
        }
    }

    #[test]
    fn no_text_makes_it_panic() {
        let parts = [
            "\\", "\"", "u", "d83d", "\\ud83d", "\\ude00", "1e999", "-", "[", "]", "{", "}", ",",
            ":", "é", "☃", "\\u", "0", " ", "null",
        ];
        let mut random = Random(11);
        for _ in 0..50_000 {
            let count = random.below(12);
            let text: String = (0..count)
                .map(|_| parts[random.below(parts.len() as u64) as usize])
                .collect();
            let mut bytes = text.into_bytes();
            if !bytes.is_empty() && random.below(4) == 0 {
                let at = random.below(bytes.len() as u64) as usize;
                bytes[at] = random.next_u64() as u8;
            }
            let _ = (parse(&bytes), cost(&bytes));
        }
    }

    #[test]
    fn what_a_file_would_take_is_known_before_it_is_read() {
        let many = |part: &str| format!("[{}0]", part.repeat(2 << 20));
        // Each is a few MiB of text, and would be far more once read.
        for costly in ["0,", "{},", "[],"] {
            assert!(!Limits::SETTINGS.allow(many(costly).as_bytes()), "{costly}");
        }
        // Commas in a text cost nothing.
        assert!(Limits::SETTINGS.allow(format!("[\"\\\"{}\"]", ",".repeat(1 << 20)).as_bytes()));
        // Three networks' bytes in a million blocks.
        let numbers = "4194304,".repeat(3_000_000);
        assert!(Limits::MANIFEST.allow(numbers.as_bytes()));
    }
}
