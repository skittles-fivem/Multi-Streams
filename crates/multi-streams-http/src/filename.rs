//! What a download is called: the name the server gives it. It comes from whoever runs the server,
//! so it only leaves here as a [`SafeFileName`].

use std::borrow::Cow;

use multi_streams_fsio::names::SafeFileName;
use multi_streams_types::text::is_space;

use crate::charset;

/// The name for the file in a response: from its `Content-Disposition` header, else from the end
/// of the final URL's path, else "download".
///
/// `url_path` is the path as the URL has it, still escaped, without the query.
pub fn file_name_from_response(disposition: Option<&[u8]>, url_path: &str) -> SafeFileName {
    let from_header = disposition.and_then(content_disposition_file_name);
    let name = from_header.unwrap_or_else(|| {
        // Only the last segment is decoded: a malformed escape in a folder doesn't keep the
        // file's name escaped, and an escaped slash stays part of the name.
        let segment = url_path
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .unwrap_or_default();
        // A malformed escape: the raw name still names the file well enough.
        percent_decode(segment).unwrap_or_else(|| segment.to_owned())
    });
    SafeFileName::from_server(&name)
}

/// The name with the endings of what the file is packed in, by its `Content-Encoding`, in the order
/// that was done. It is saved as it comes, and under its plain name nobody would know what it is.
pub fn packed_name(name: SafeFileName, encodings: &str) -> SafeFileName {
    let mut packed = name.as_str().to_owned();
    for encoding in encodings.split(',') {
        let (ending, own): (_, &[&str]) = match encoding.trim().to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => (".gz", &[".tgz", ".svgz", ".gzip"]),
            "br" => (".br", &[]),
            "zstd" => (".zst", &[".tzst"]),
            "deflate" => (".deflate", &[]),
            _ => continue,
        };
        let is_named = |ending: &&str| {
            let front = packed.len().checked_sub(ending.len());
            let last = front.and_then(|front| packed.get(front..));
            last.is_some_and(|last| last.eq_ignore_ascii_case(ending))
        };
        // Many servers send an archive that was one all along like this.
        if !own.iter().chain([&ending]).any(is_named) {
            packed.push_str(ending);
        }
    }
    match packed == name.as_str() {
        true => name,
        false => SafeFileName::from_server(&packed),
    }
}

/// What a header's bytes were read as.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadAs {
    Utf8,
    Latin1,
}

/// A header's text. It is meant to be ASCII, but servers do send bare UTF-8 or Latin-1.
fn header_text(bytes: &[u8]) -> (Cow<'_, str>, ReadAs) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (Cow::Borrowed(text), ReadAs::Utf8),
        Err(_) => (
            Cow::Owned(bytes.iter().copied().map(char::from).collect()),
            ReadAs::Latin1,
        ),
    }
}

/// The file name a `Content-Disposition` header gives, exactly as sent once decoded. It is NOT
/// safe to save under: see [`SafeFileName`].
pub fn content_disposition_file_name(disposition: &[u8]) -> Option<String> {
    let (disposition, read_as) = header_text(disposition);
    let mut extended = None;
    let mut first_filename = None;
    let mut first_quoted = None;
    for parameter in parameters(&disposition) {
        if parameter.key.eq_ignore_ascii_case("filename*") {
            if !parameter.quoted && extended.is_none() {
                extended = extended_value(parameter.raw);
            }
        } else if parameter.key.eq_ignore_ascii_case("filename") {
            if parameter.quoted {
                first_quoted = first_quoted.or(Some(parameter.raw));
            }
            first_filename = first_filename.or(Some(parameter));
        }
    }

    // RFC 6266: filename* wins over filename.
    if let Some((charset, value)) = extended {
        // Latin-1 needs its own reading: its bytes, like %A3 for a pound sign, aren't UTF-8.
        return Some(if charset.eq_ignore_ascii_case("iso-8859-1") {
            decode_latin1_escapes(value)
        } else {
            percent_decode(value).unwrap_or_else(|| value.to_owned())
        });
    }

    let value = match first_quoted {
        Some(raw) if raw.len() > 2 => Cow::Owned(unescape_quoted(&raw[1..raw.len() - 1])),
        // An empty quoted name counts as none: the quotes aren't a name.
        _ => Cow::Borrowed(first_filename.filter(|p| !p.quoted)?.raw),
    };
    let decoded = percent_decode(&value).unwrap_or_else(|| value.into_owned());
    Some(decode_encoded_words(&decoded, read_as).into_owned()).filter(|name| !name.is_empty())
}

#[derive(Clone, Copy)]
struct Parameter<'a> {
    key: &'a str,
    /// The value as sent, quotes included.
    raw: &'a str,
    quoted: bool,
}

/// Reads every parameter in full, quoted ones included, so text inside one value can't pose as
/// another parameter.
fn parameters(header: &str) -> Vec<Parameter<'_>> {
    let mut found = Vec::new();
    // A parameter starts at the very beginning or after a semicolon.
    let mut start = 0;
    loop {
        let mut resume = start;
        if let Some((parameter, end)) = parameter_at(header, start) {
            found.push(parameter);
            resume = end;
        }
        match header[resume..].find(';') {
            Some(offset) => start = resume + offset + 1,
            None => return found,
        }
    }
}

/// The `key = value` at `start`, and where it ends.
fn parameter_at(header: &str, start: usize) -> Option<(Parameter<'_>, usize)> {
    const BLANK: [char; 2] = [' ', '\t'];
    let rest = header[start..].trim_start_matches(BLANK);
    let key_length = rest.find(|c| !is_token_char(c))?;
    let (key, rest) = rest.split_at(key_length);
    if key.is_empty() {
        return None;
    }
    // HTTP permits spaces and tabs around the equals sign.
    let rest = rest.trim_start_matches(BLANK).strip_prefix('=')?;
    let rest = rest.trim_start_matches(BLANK);
    let (raw, quoted) = match quoted_length(rest) {
        Some(length) => (&rest[..length], true),
        // An unquoted value runs to the next semicolon, as browsers read it: servers send
        // filename=my report.pdf. So does one whose quotes never close.
        None => {
            let end = rest.find(';').unwrap_or(rest.len());
            (rest[..end].trim_end_matches(BLANK), false)
        }
    };
    if raw.is_empty() {
        return None;
    }
    let end = header.len() - rest.len() + raw.len();
    Some((Parameter { key, raw, quoted }, end))
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c)
}

/// The length of the quoted string `text` starts with, quotes included.
fn quoted_length(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (index, byte) in text.strip_prefix('"')?.bytes().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return Some(index + 2),
            _ => {}
        }
    }
    None
}

/// Undoes the backslashes in a quoted string.
fn unescape_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    out
}

/// The charset and value of an RFC 5987 `charset'language'value`.
fn extended_value(raw: &str) -> Option<(&str, &str)> {
    let (charset, rest) = raw.split_once('\'')?;
    let (_language, value) = rest.split_once('\'')?;
    let value = value.split(is_space).next()?;
    let named = !charset.is_empty()
        && charset
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    (named && !value.is_empty()).then_some((charset, value))
}

/// The byte written as two hex digits just after the marker (`%` or `=`) at `index`.
fn escaped_byte(text: &[u8], index: usize) -> Option<u8> {
    let digit = |at: usize| char::from(*text.get(at)?).to_digit(16);
    let value = digit(index + 1)? * 16 + digit(index + 2)?;
    u8::try_from(value).ok()
}

/// Undoes percent-escapes, or `None` if one is malformed or they don't spell UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            out.push(escaped_byte(bytes, index)?);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Undoes percent-escapes that each stand for one Latin-1 character, leaving malformed ones.
fn decode_latin1_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        match escaped_byte(rest.as_bytes(), at) {
            Some(byte) => {
                out.push(char::from(byte));
                rest = &rest[at + 3..];
            }
            None => {
                out.push('%');
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decodes the RFC 2047 encoded words in a file name (`=?charset?B|Q?text?=`), which mail gateways
/// still send. White space between two of them is dropped (section 6.2); any other stays. If one
/// can't be decoded, the whole name is left as it was.
fn decode_encoded_words(name: &str, read_as: ReadAs) -> Cow<'_, str> {
    let mut out = String::new();
    let mut rest = name.trim_matches(is_space);
    let mut any_encoded = false;
    let mut after_encoded = false;
    while !rest.is_empty() {
        let word_start = rest.find(|c| !is_space(c)).unwrap_or(rest.len());
        let (space, after_space) = rest.split_at(word_start);
        let word_end = after_space.find(is_space).unwrap_or(after_space.len());
        let (part, remaining) = after_space.split_at(word_end);
        rest = remaining;

        let encoded = EncodedWord::parse(part);
        if !(after_encoded && encoded.is_some()) {
            out.push_str(space);
        }
        after_encoded = encoded.is_some();
        match encoded {
            Some(word) => {
                let Some(text) = word.decode(read_as) else {
                    return Cow::Borrowed(name);
                };
                out.push_str(&text);
                any_encoded = true;
            }
            None => out.push_str(part),
        }
    }
    if any_encoded {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(name)
    }
}

struct EncodedWord<'a> {
    charset: &'a str,
    base64: bool,
    text: &'a str,
}

impl<'a> EncodedWord<'a> {
    fn parse(part: &'a str) -> Option<Self> {
        let mut fields = part.strip_prefix("=?")?.strip_suffix("?=")?.split('?');
        let (charset, encoding, text) = (fields.next()?, fields.next()?, fields.next()?);
        if charset.is_empty() || fields.next().is_some() {
            return None;
        }
        let base64 = match encoding {
            "B" | "b" => true,
            "Q" | "q" => false,
            _ => return None,
        };
        Some(Self {
            charset,
            base64,
            text,
        })
    }

    /// Strict throughout: bytes that can't be read must not turn into invented text.
    fn decode(&self, read_as: ReadAs) -> Option<String> {
        let bytes = if self.base64 {
            decode_base64(self.text)?
        } else {
            decode_q(self.text, read_as)?
        };
        charset::decode(self.charset, &bytes)
    }
}

/// Q-encoding: `_` is a space and `=XX` a byte. A bare character is the bytes it was sent as, so it
/// matters how the header was read.
fn decode_q(text: &str, read_as: ReadAs) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '_' => out.push(b' '),
            '=' => {
                out.push(escaped_byte(text.as_bytes(), index)?);
                chars.nth(1);
            }
            _ if read_as == ReadAs::Latin1 => out.push(u8::try_from(c).ok()?),
            _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Some(out)
}

/// Base64 with its padding, refused if any bit of it is out of place.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let digits = text
        .strip_suffix("==")
        .or_else(|| text.strip_suffix('='))
        .unwrap_or(text);
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for group in digits.as_bytes().chunks(4) {
        let mut bits = 0u32;
        for &digit in group {
            bits = bits << 6 | u32::from(base64_digit(digit)?);
        }
        // 2, 3 or 4 digits carry 1, 2 or 3 bytes, and the bits left over must be 0.
        let whole = group.len() * 6 / 8;
        let spare = group.len() * 6 % 8;
        if whole == 0 || bits & ((1 << spare) - 1) != 0 {
            return None;
        }
        let [_, bytes @ ..] = (bits >> spare).to_be_bytes();
        out.extend_from_slice(&bytes[3 - whole..]);
    }
    Some(out)
}

fn base64_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    fn parsed(header: &str) -> Option<String> {
        content_disposition_file_name(header.as_bytes())
    }

    fn words(name: &str) -> Cow<'_, str> {
        decode_encoded_words(name, ReadAs::Utf8)
    }

    // scripts/contentDisposition.test.mts

    #[test]
    fn rfc_2047_base64_filename_is_decoded() {
        let header = r#"attachment; filename="=?UTF-8?B?dGVzdC50eHQ=?=""#;
        assert_eq!(parsed(header).as_deref(), Some("test.txt"));
    }

    #[test]
    fn rfc_2047_q_encoding_filename_is_decoded() {
        let header = r#"attachment; filename="=?UTF-8?Q?caf=C3=A9.txt?=""#;
        assert_eq!(parsed(header).as_deref(), Some("caf\u{e9}.txt"));
    }

    #[test]
    fn iso_8859_1_filename_star_still_wins_over_rfc_2047_filename() {
        let header = r#"attachment; filename="=?UTF-8?B?dGVzdC50eHQ=?="; filename*=iso-8859-1'en'%A3%20rates.txt"#;
        assert_eq!(parsed(header).as_deref(), Some("\u{a3} rates.txt"));
    }

    #[test]
    fn plain_filenames_are_unchanged() {
        let header = r#"attachment; filename="report.pdf""#;
        assert_eq!(parsed(header).as_deref(), Some("report.pdf"));
        assert_eq!(words("report.pdf"), "report.pdf");
    }

    #[test]
    fn whitespace_is_kept_in_mixed_plaintext_encoded_word_filenames() {
        assert_eq!(
            words("quarterly report =?UTF-8?Q?caf=C3=A9?= final.txt"),
            "quarterly report caf\u{e9} final.txt"
        );
    }

    #[test]
    fn whitespace_between_adjacent_encoded_words_is_discarded() {
        assert_eq!(
            words("=?UTF-8?Q?caf=C3=A9?= =?UTF-8?Q?_final.txt?="),
            "caf\u{e9} final.txt"
        );
    }

    #[test]
    fn malformed_base64_encoded_word_is_left_unchanged() {
        let name = "=?UTF-8?B?!!!!?=";
        assert_eq!(words(name), name);
    }

    #[test]
    fn unsupported_charset_encoded_word_is_left_unchanged() {
        let name = "=?x-unknown?B?Y2Fm6S50eHQ=?=";
        assert_eq!(words(name), name);
    }

    // e2e/probeFileName.spec.ts

    #[test]
    fn a_bad_escape_in_a_folder_still_decodes_the_file_name() {
        let name = file_name_from_response(None, "/50%/My%20Report.pdf");
        assert_eq!(name.as_str(), "My Report.pdf");
    }

    // New

    #[test]
    fn the_url_names_the_file_when_the_header_does_not() {
        let named = |header: Option<&str>, path: &str| {
            file_name_from_response(header.map(str::as_bytes), path).into_string()
        };
        assert_eq!(named(Some("inline"), "/a/b.zip"), "b.zip");
        assert_eq!(named(Some(r#"attachment; filename="""#), "/b.zip"), "b.zip");
        assert_eq!(
            named(Some("attachment; filename==?utf-8?q??="), "/b.zip"),
            "b.zip"
        );
        assert_eq!(named(None, "/a/folder//"), "folder");
        assert_eq!(named(None, "/bad%zz.bin"), "bad%zz.bin");
        assert_eq!(named(None, "/%FF.bin"), "%FF.bin");
        assert_eq!(named(None, "/a/..%2F..%5Cevil.exe"), ".._.._evil.exe");
        for nothing in ["", "/", "///", "/%2E%2E", "/.", "/%20"] {
            assert_eq!(named(None, nothing), "download", "{nothing:?}");
        }
    }

    #[test]
    fn a_name_that_explorer_acts_on_is_made_harmless() {
        let named = |name: &str| {
            let header = format!("attachment; filename=\"{name}\"");
            file_name_from_response(Some(header.as_bytes()), "/movie.zip").into_string()
        };
        for name in [
            "movie.lnk",
            "movie.URL",
            "movie.mp4.scf",
            "x.library-ms",
            "x.searchConnector-ms",
            "x.{20D04FE0-3AEA-1069-A2D8-08002B30309D}",
        ] {
            assert_eq!(named(name), format!("{name}.download"));
            // Windows drops what is after the ending.
            assert_eq!(named(&format!("{name}. .")), format!("{name}.download"));
        }
        assert_eq!(named("Desktop.ini"), "_Desktop.ini");
        assert_eq!(
            file_name_from_response(None, "/a/movie.lnk").as_str(),
            "movie.lnk.download"
        );
        for name in ["movie.mp4", "lnk", "url.zip", "my desktop.ini", "a.lnk.txt"] {
            assert_eq!(named(name), name);
        }
    }

    #[test]
    fn shortening_a_name_uncovers_no_ending_that_explorer_acts_on() {
        use multi_streams_fsio::names::{CandidateNames, NameUse};
        for length in 200..260 {
            let long = format!("{}.lnk {}", "a".repeat(length), "b".repeat(200));
            let name = file_name_from_response(Some(format!("a; filename={long}").as_bytes()), "");
            // As it is reserved. Publishing cuts nothing more off that.
            let saved = CandidateNames::new(name, NameUse::PartialFile);
            for name in saved.iter().take(2) {
                assert!(!name.ends_with(".lnk"), "{length}: {name}");
            }
        }
    }

    #[test]
    fn header_bytes_are_read_as_utf_8_else_latin_1() {
        let named = |bytes: &[u8]| file_name_from_response(Some(bytes), "/x").into_string();
        assert_eq!(named("a; filename=\"日本.zip\"".as_bytes()), "日本.zip");
        assert_eq!(named(b"a; filename=\"caf\xE9.zip\""), "café.zip");
    }

    #[test]
    fn bare_characters_in_an_encoded_word_are_the_bytes_they_were_sent_as() {
        let named = |bytes: &[u8]| content_disposition_file_name(bytes);
        for name in ["café.txt", "日本.zip", "💩"] {
            let header = format!("attachment; filename=\"=?UTF-8?Q?{name}?=\"");
            assert_eq!(named(header.as_bytes()).as_deref(), Some(name));
        }
        assert_eq!(
            named(b"a; filename=\"=?iso-8859-1?Q?caf\xE9.txt?=\"").as_deref(),
            Some("café.txt")
        );
        // Bytes that aren't text in the charset named leave the name as it was.
        assert_eq!(
            named(b"a; filename=\"=?utf-8?Q?caf\xE9?=\"").as_deref(),
            Some("=?utf-8?Q?café?=")
        );
    }

    #[test]
    fn a_name_inside_another_value_does_not_count() {
        for (header, expected) in [
            (
                r#"attachment; x="; filename=evil.exe"; filename=good.txt"#,
                Some("good.txt"),
            ),
            (
                r#"attachment; x="\"; filename=evil.exe"; filename="good.txt""#,
                Some("good.txt"),
            ),
            (r#"attachment; myfilename="evil.exe""#, None),
            (
                r#"attachment; filename="report; final.pdf""#,
                Some("report; final.pdf"),
            ),
        ] {
            assert_eq!(parsed(header).as_deref(), expected, "{header}");
        }
    }

    #[test]
    fn parameters_are_read_as_browsers_read_them() {
        for (header, expected) in [
            ("filename=a.txt", Some("a.txt")),
            (
                "attachment; FileName \t=\t my report.pdf \t; x=1",
                Some("my report.pdf"),
            ),
            ("attachment; filename=a; filename=b", Some("a")),
            (
                r#"attachment; filename=a; filename="b"; filename="c""#,
                Some("b"),
            ),
            (r#"attachment; filename=a; filename="""#, Some("a")),
            (r#"attachment; filename=""; filename=a"#, None),
            (r#"attachment; filename="open"#, Some("\"open")),
            (r#"attachment; filename="a\"b\\c""#, Some("a\"b\\c")),
            (
                "attachment; filename=50%25 off%20.txt",
                Some("50% off .txt"),
            ),
            ("attachment; filename=50% off.txt", Some("50% off.txt")),
            ("attachment; filename= ; x=1", None),
            ("attachment; filename", None),
            ("", None),
            (";;;=;", None),
        ] {
            assert_eq!(parsed(header).as_deref(), expected, "{header}");
        }
    }

    #[test]
    fn filename_star_counts_only_when_well_formed() {
        for (header, expected) in [
            ("a; filename=x; filename*=UTF-8''caf%C3%A9", "café"),
            ("a; filename=x; filename*=UTF-8''bad%C3", "bad%C3"),
            ("a; filename=x; filename*=UTF-8''cut short", "cut"),
            (r#"a; filename=x; filename*="UTF-8''quoted""#, "x"),
            ("a; filename=x; filename*=UTF-8''", "x"),
            ("a; filename=x; filename*=''y", "x"),
            ("a; filename=x; filename*=plain", "x"),
            ("a; filename*=plain; filename*=UTF-8''second", "second"),
            ("a; filename*=ISO-8859-1''100%%41%zz", "100%A%zz"),
        ] {
            assert_eq!(parsed(header).as_deref(), Some(expected), "{header}");
        }
    }

    #[test]
    fn encoded_words_are_decoded_strictly() {
        for (name, expected) in [
            ("=?iso-8859-1?Q?caf=E9_=80?=", "café €"),
            ("=?ISO-8859-2?Q?=A3=F3d=BC?=", "Łódź"),
            ("=?iso-8859-15?Q?=A4?=", "€"),
            ("=?windows-1250?B?jPOfnw==?=", "Śóźź"),
            ("=?windows-1251?Q?=CF=F0=E8=E2=E5=F2?=", "Привет"),
            ("=?koi8-r?Q?=F0=D2=C9=D7=C5=D4?=", "Привет"),
            ("=?utf-8?q?=EF=BB=BFa?=", "a"),
            ("=?gb2312?B?xOO6wy50eHQ=?=", "你好.txt"),
            ("=?Shift_JIS?B?k/qWey56aXA=?=", "日本.zip"),
            ("=?iso-2022-jp?B?GyRCRnxLXBsoQi56aXA=?=", "日本.zip"),
            ("=?big5?Q?=A7=41=A6n.txt?=", "你好.txt"),
            ("=?euc-kr?B?x9Gx2y50eHQ=?=", "한글.txt"),
            ("=?iso-8859-9?Q?=FEark=FD.txt?=", "şarkı.txt"),
            ("=?koi8-u?Q?=EB=C9=A7=D7?=", "Київ"),
        ] {
            assert_eq!(words(name), expected, "{name}");
        }
        for unchanged in [
            "=?utf-8?Q?a=?=",
            "=?utf-8?Q?a=4?=",
            "=?utf-8?Q?=FF?=",
            "=?utf-8?B?YQ?=",
            "=?utf-8?B?YR==?=",
            "=?utf-8?B?Y===?=",
            "=?utf-8?B?====?=",
            "=?utf-8?X?YQ==?=",
            "=??Q?a?=",
            "=?=",
            "=?utf-8?Q?ok?= =?utf-8?Q?=FF?=",
            "  spaced  ",
        ] {
            assert_eq!(words(unchanged), unchanged);
        }
    }

    /// Text made of the pieces that mean something to the code here.
    fn hostile(random: &mut Random, pieces: u64) -> String {
        const PIECES: &[&str] = &[
            "/",
            "\\",
            "..",
            ".",
            " ",
            ":",
            "\0",
            "\"",
            ";",
            "=",
            "%",
            "%2F",
            "%5c",
            "%C3",
            "%A9",
            "'",
            "''",
            "?",
            "=?",
            "?=",
            "=?utf-8?Q?",
            "=?utf-8?B?",
            "=2F",
            "Li4v",
            "filename",
            "filename*",
            "; filename=",
            "; filename=\"",
            "; filename*=UTF-8''",
            "; filename*=iso-8859-1''",
            "con",
            "NUL",
            "com",
            "1",
            "¹",
            "lpt",
            "é",
            "漢",
            "😀",
            "\u{202e}",
            "\u{85}",
            "\u{feff}",
            "\t",
            "a",
            "file",
            ".txt",
            "_",
            "$",
        ];
        let count = random.below(pieces);
        let mut text = String::new();
        for _ in 0..count {
            let piece = random.one_of(PIECES);
            let times = if random.below(20) == 0 {
                random.below(200) as usize
            } else {
                1
            };
            text.push_str(&piece.repeat(times));
        }
        text
    }

    /// Cleaning a safe name changes nothing.
    fn assert_safe(name: &str) {
        assert_eq!(SafeFileName::new(name).as_str(), name);
    }

    #[test]
    fn hostile_names_are_always_safe() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        for _ in 0..30_000 {
            let header = hostile(&mut random, 14);
            let path = hostile(&mut random, 8);
            let name = file_name_from_response(Some(header.as_bytes()), &path);
            assert_safe(name.as_str());
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut random = Random(42);
        for _ in 0..20_000 {
            let length = random.below(60);
            let mut header = b"a; filename=".to_vec();
            header.extend((0..length).map(|_| random.below(256) as u8));
            assert_safe(file_name_from_response(Some(&header), "").as_str());
        }
    }

    #[test]
    fn encoding_a_name_and_reading_it_back_gives_the_name() {
        let mut random = Random(7);
        for _ in 0..5_000 {
            let name = hostile(&mut random, 10);
            if name.is_empty() {
                continue;
            }
            let escaped: String = name.bytes().map(|b| format!("%{b:02X}")).collect();
            let header = format!("attachment; filename=no; filename*=UTF-8''{escaped}");
            assert_eq!(parsed(&header).as_deref(), Some(name.as_str()));

            // The byte order mark at a word's start is dropped by design.
            if !name.starts_with('\u{FEFF}') {
                let quoted: String = name.bytes().map(|b| format!("={b:02x}")).collect();
                let word = format!("=?utf-8?Q?{quoted}?=");
                assert_eq!(words(&word), name);
            }
        }
    }

    #[test]
    fn a_huge_header_is_read_in_reasonable_time() {
        for piece in [
            ";",
            ";a=\"",
            ";a=\"\\\"",
            "a ",
            "\"",
            ";filename=\"",
            "=?a?q??= ",
        ] {
            let header = piece.repeat(200_000);
            assert_safe(file_name_from_response(Some(header.as_bytes()), &header).as_str());
        }
    }
}
