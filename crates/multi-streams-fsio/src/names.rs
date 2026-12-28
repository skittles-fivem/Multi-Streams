//! Names for files and folders, made safe to save, and the numbered names to try when one is taken.
//!
//! These names come from servers and other strangers, so nothing here trusts them. A
//! [`SafeFileName`] can only be made by cleaning, and is always one ordinary Windows file name:
//! never a path, an NTFS stream or a device.

use std::fmt;
use std::path::Path;

use multi_streams_types::error::Error;

/// Used when a server's name leaves nothing to save under.
const FALLBACK_NAME: &str = "download";

/// The most names tried for one download. Somewhere to stop, rather than spin for ever if
/// something outside the app is taking them as fast as we try.
const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// The longest number a name can get.
const LONGEST_NUMBER: &str = " (9999)";

/// The longest name every file system we save to takes. NTFS counts 255 UTF-16 units, which are
/// never more than the UTF-8 bytes counted here.
const MAX_NAME_BYTES: usize = 255;

/// Longer than any real extension. Past this, what follows the last dot is part of a title
/// ("St. Louis Cardinals vs Chicago Cubs full game replay"), shortened along with the rest.
const MAX_EXTENSION_BYTES: usize = 32;

/// What a file still being downloaded has after its name.
pub const PARTIAL_SUFFIX: &str = ".multi";

/// One file or folder name that Windows saves exactly as written, inside the folder it is put in.
///
/// It may still be too long: [`CandidateNames`] shortens it, as only that knows what gets added.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SafeFileName(String);

impl SafeFileName {
    /// Cleans a name from a server, a browser or anywhere else.
    pub fn new(untrusted: &str) -> Self {
        let replaced: String = untrusted
            .chars()
            .map(|c| if is_forbidden(c) { '_' } else { c })
            .collect();
        Self(finish_name(&replaced))
    }

    /// Cleans a name that a server gave, which may be out to have Explorer act on the file: see
    /// [`is_acted_on`]. One that the user typed is theirs to choose.
    pub fn from_server(untrusted: &str) -> Self {
        let name = Self::new(untrusted);
        if name.0.eq_ignore_ascii_case("desktop.ini") {
            return Self(format!("_{name}"));
        }
        // A long name is cut short later, which can uncover such an ending.
        let short = CandidateNames::new(name.clone(), NameUse::PartialFile).get(0);
        let mut names = [Some(name.0.clone()), short].into_iter().flatten();
        match names.find(|name| is_acted_on(name)) {
            Some(name) => Self(format!("{name}{HARMLESS}")),
            None => name,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl AsRef<Path> for SafeFileName {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for SafeFileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Explorer does nothing with this ending. Browsers use it for the same.
const HARMLESS: &str = ".download";

/// Whether Explorer reads the file merely to show its folder: a shortcut's picture can be on a
/// stranger's share, and so can what a library or a folder with a class id leads to.
fn is_acted_on(name: &str) -> bool {
    let Some((_, ending)) = name.rsplit_once('.') else {
        return false;
    };
    let is_class_id = ending.starts_with('{') && ending.ends_with('}');
    let known = ["lnk", "url", "scf", "library-ms", "searchconnector-ms"];
    is_class_id || known.iter().any(|known| ending.eq_ignore_ascii_case(known))
}

/// Characters a name can't hold, or that would make it read as something it isn't.
fn is_forbidden(c: char) -> bool {
    match c {
        // Separators would make it a path, and a colon an NTFS stream.
        '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' => true,
        // These reorder the text around them: "annexe" + U+202E + "fdp.exe" reads as
        // "annexeexe.pdf". Browsers replace them too.
        '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => {
            true
        }
        // Line and paragraph separators, which could push the real ending out of sight.
        '\u{2028}' | '\u{2029}' => true,
        _ => c.is_control(),
    }
}

/// The last steps of cleaning, for a name with no forbidden characters left: also run on one that
/// was cut short, as the cut can uncover a dot, a space or a device name.
fn finish_name(name: &str) -> String {
    // Windows drops these from the end as it opens a file, so it would open another name.
    let trimmed = name.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        FALLBACK_NAME.to_owned()
    } else if is_device_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Whether Windows opens a device instead of a file for this name. An extension doesn't help
/// ("CON.txt"), nor do spaces before it ("CON .txt").
pub(crate) fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if ["con", "prn", "aux", "nul", "conin$", "conout$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return true;
    }
    // COM and LPT with one digit, which may be a superscript.
    let Some((port, digit)) = stem.split_at_checked(3) else {
        return false;
    };
    let mut digits = digit.chars();
    (port.eq_ignore_ascii_case("com") || port.eq_ignore_ascii_case("lpt"))
        && matches!(digits.next(), Some('0'..='9' | '¹' | '²' | '³'))
        && digits.next().is_none()
}

/// Whether Windows saves this name exactly as written, for one that must not be changed.
pub(crate) fn is_plain_name(name: &str) -> bool {
    is_plain_or_device(name) && !is_device_name(name)
}

/// As [`is_plain_name`], or one that some versions of Windows open a device for unless the path is
/// written verbatim.
pub(crate) fn is_plain_or_device(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with([' ', '.'])
        && !name.contains(|c: char| r#"/\:<>"|?*"#.contains(c) || c < ' ')
        && name.encode_utf16().count() <= MAX_NAME_BYTES
}

/// What will be created under a name, which decides how much room it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameUse {
    /// A file downloaded as `<name>.multi` and renamed when complete.
    PartialFile,
    /// A file written under its own name from the start.
    File,
    /// A folder. It has no extension to keep last: "Show.S01" goes to "Show.S01 (1)".
    Folder,
}

/// The names to try for one download, in order: `name.ext`, `name (1).ext`, `name (2).ext`…
///
/// Whoever creates the files goes through them until one is free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateNames {
    /// The name asked for, before any shortening.
    wanted: SafeFileName,
    stem: String,
    /// With its dot, or empty.
    extension: String,
}

impl CandidateNames {
    pub fn new(wanted: SafeFileName, name_use: NameUse) -> Self {
        let name = wanted.as_str();
        let (stem, extension) = match name_use {
            NameUse::Folder => (name, ""),
            NameUse::PartialFile | NameUse::File => split_extension(name),
        };
        let suffix = match name_use {
            NameUse::PartialFile => PARTIAL_SUFFIX,
            NameUse::File | NameUse::Folder => "",
        };
        let taken = LONGEST_NUMBER.len() + suffix.len() + extension.len();
        let kept = prefix_within(stem, MAX_NAME_BYTES.saturating_sub(taken));
        let (stem, extension) = if kept.len() == stem.len() {
            (stem.to_owned(), extension.to_owned())
        } else {
            (finish_name(kept), extension.to_owned())
        };
        Self {
            wanted,
            stem,
            extension,
        }
    }

    /// The name on the given try, counted from 0. `None` once it is time to give up.
    pub fn get(&self, attempt: u32) -> Option<String> {
        match attempt {
            0 => Some(format!("{}{}", self.stem, self.extension)),
            1..MAX_NAME_ATTEMPTS => Some(format!("{} ({attempt}){}", self.stem, self.extension)),
            _ => None,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = String> + '_ {
        (0..MAX_NAME_ATTEMPTS).filter_map(|attempt| self.get(attempt))
    }

    /// What to say when every one of them was taken.
    pub fn none_free(&self, directory: &Path) -> Error {
        Error::other(format!(
            "Could not find an unused file name for \"{}\" in {}",
            self.wanted,
            directory.display()
        ))
    }
}

/// Splits off the extension, dot included. A leading dot doesn't start one.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= MAX_EXTENSION_BYTES => name.split_at(dot),
        _ => (name, ""),
    }
}

/// The longest start of `text` that fits in `max` bytes without splitting a character.
fn prefix_within(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use std::collections::HashSet;
    use std::path::Component;

    fn safe(name: &str) -> String {
        SafeFileName::new(name).into_string()
    }

    fn names(name: &str, name_use: NameUse) -> CandidateNames {
        CandidateNames::new(SafeFileName::new(name), name_use)
    }

    fn first_two(name: &str, name_use: NameUse) -> (String, String) {
        let names = names(name, name_use);
        (names.get(0).unwrap(), names.get(1).unwrap())
    }

    // The naming parts of e2e/blockProgress.spec.ts

    #[test]
    fn a_taken_name_is_numbered_before_its_extension() {
        let (first, second) = first_two("result.bin", NameUse::PartialFile);
        assert_eq!(
            (first.as_str(), second.as_str()),
            ("result.bin", "result (1).bin")
        );
    }

    #[test]
    fn a_long_name_with_a_dot_early_in_it_is_shortened_not_refused() {
        for name in [
            format!(
                "St. Louis Cardinals vs Chicago Cubs full game replay {}",
                "x".repeat(200)
            ),
            format!("1. {}", "漢".repeat(85)),
        ] {
            let (first, second) = first_two(&name, NameUse::PartialFile);
            assert!(first.len() + PARTIAL_SUFFIX.len() <= 255);
            assert_eq!(second, format!("{first} (1)"));
            assert!(name.starts_with(&first));
        }
        // A real extension still stays last.
        let (video, _) = first_two(&format!("{}.mkv", "a".repeat(300)), NameUse::PartialFile);
        let stem = video.strip_suffix(".mkv").unwrap();
        assert!(!stem.is_empty() && stem.bytes().all(|b| b == b'a'));
    }

    // New

    #[test]
    fn a_name_is_never_a_path_or_a_stream() {
        for (name, expected) in [
            ("../../evil.exe", ".._.._evil.exe"),
            (r"..\..\evil.exe", r".._.._evil.exe"),
            (r"C:\Windows\evil.exe", "C__Windows_evil.exe"),
            (r"\\server\share", "__server_share"),
            (r"\\?\C:\x", "____C__x"),
            ("file.txt:hidden", "file.txt_hidden"),
            ("file.txt::$DATA", "file.txt__$DATA"),
            ("a<b>c\"d|e?f*g", "a_b_c_d_e_f_g"),
            ("a\0b\nc\u{7f}d\u{85}e", "a_b_c_d_e"),
            ("invoice\u{202e}fdp.exe", "invoice_fdp.exe"),
            ("name. . .", "name"),
            (" .hidden", " .hidden"),
            (".htaccess", ".htaccess"),
            ("...", "download"),
            ("   ", "download"),
            ("", "download"),
        ] {
            assert_eq!(safe(name), expected, "{name:?}");
        }
    }

    #[test]
    fn device_names_get_an_underscore() {
        for device in [
            "con",
            "PRN",
            "Aux",
            "nul",
            "com0",
            "COM1",
            "com9",
            "lpt5",
            "COM¹",
            "lpt²",
            "LPT³",
            "CONIN$",
            "conout$",
            "CON.txt",
            "nul.tar.gz",
            "con .txt",
            "COM1  .x",
        ] {
            assert_eq!(safe(device), format!("_{device}"));
        }
        // Windows would drop the ending, and open the device.
        assert_eq!(safe("con. ."), "_con");
        for ordinary in [
            "COM10",
            "COMPANY.txt",
            "com",
            "console",
            "xcon",
            "com⁴",
            "日本",
        ] {
            assert_eq!(safe(ordinary), ordinary);
        }
    }

    #[test]
    fn a_shortened_name_is_cleaned_again() {
        // The cut leaves "con" and spaces, which Windows opens as the console.
        let spaces = " ".repeat(300);
        let (bare, _) = first_two(&format!("con{spaces}x"), NameUse::File);
        assert_eq!(bare, "_con");
        let (with_extension, _) = first_two(&format!("con{spaces}x.txt"), NameUse::File);
        assert_eq!(with_extension, "_con.txt");
        let (blank, _) = first_two(&format!("{spaces}x"), NameUse::File);
        assert_eq!(blank, "download");
        let (dots, _) = first_two(&format!("a{}x", ".".repeat(300)), NameUse::Folder);
        assert_eq!(dots, "a");
    }

    #[test]
    fn a_folder_has_no_extension() {
        let (first, second) = first_two("Show.S01", NameUse::Folder);
        assert_eq!(
            (first.as_str(), second.as_str()),
            ("Show.S01", "Show.S01 (1)")
        );
        assert_eq!(first_two(".env", NameUse::File).1, ".env (1)");
    }

    #[test]
    fn the_names_run_out() {
        let names = names("a.b", NameUse::File);
        assert_eq!(names.iter().count(), 10_000);
        assert_eq!(names.iter().last().as_deref(), Some("a (9999).b"));
        assert_eq!(names.get(10_000), None);
        assert_eq!(names.get(u32::MAX), None);
        assert_eq!(
            names.none_free(Path::new("D:")).user_text(),
            "Could not find an unused file name for \"a.b\" in D:"
        );
    }

    fn assert_safe(name: &str) {
        let mut components = Path::new(name).components();
        assert!(
            matches!(components.next(), Some(Component::Normal(part)) if part == name),
            "{name:?}"
        );
        assert_eq!(components.next(), None, "{name:?}");
        assert!(!name.chars().any(is_forbidden), "{name:?}");
        assert!(!name.ends_with([' ', '.']), "{name:?}");
        assert!(!is_device_name(name), "{name:?}");
    }

    #[test]
    fn hostile_names_are_always_safe_and_fit() {
        const PIECES: &[&str] = &[
            "/", "\\", "..", ".", " ", ":", "\0", "\"", "con", "NUL", "com", "1", "¹", "lpt", "é",
            "漢", "😀", "\u{202e}", "\u{85}", "\t", "a", "file", ".txt", "_", "$", "\u{2028}", "|",
            "~1",
        ];
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        for _ in 0..30_000 {
            let mut text = String::new();
            for _ in 0..random.below(12) {
                let many = random.below(20) == 0;
                let times = if many { random.below(200) } else { 1 };
                text.push_str(&random.one_of(PIECES).repeat(times as usize));
            }
            let name = SafeFileName::new(&text);
            assert_safe(name.as_str());
            assert_eq!(SafeFileName::new(name.as_str()), name);

            for (name_use, suffix) in [
                (NameUse::PartialFile, PARTIAL_SUFFIX),
                (NameUse::File, ""),
                (NameUse::Folder, ""),
            ] {
                let names = CandidateNames::new(name.clone(), name_use);
                let mut seen = HashSet::new();
                for attempt in [0, 1, 2, 10, 9_999] {
                    let candidate = names.get(attempt).unwrap();
                    assert_safe(&candidate);
                    assert!(is_plain_name(&candidate), "{candidate:?}");
                    assert!(candidate.len() + suffix.len() <= MAX_NAME_BYTES);
                    assert!(seen.insert(candidate));
                }
            }
        }
    }
}
