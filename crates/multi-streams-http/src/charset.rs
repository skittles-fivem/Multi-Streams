//! Text in the charsets that came before Unicode, which mail gateways and old servers still name
//! files in.
//!
//! The names and tables are the WHATWG encoding standard's, as browsers and the original app have
//! them. Reading is strict: one byte out of place and there is no text, rather than invented text.

mod tables;

use std::ops::RangeInclusive;
use std::sync::OnceLock;

use tables::GB18030_RANGES;

/// Reads bytes in the charset of that name. `None` if we don't know it, or they aren't text in it.
pub fn decode(charset: &str, bytes: &[u8]) -> Option<String> {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    match Charset::named(charset)? {
        Charset::Utf8 => {
            let text = std::str::from_utf8(bytes).ok()?;
            out.push_str(text.strip_prefix('\u{FEFF}').unwrap_or(text));
        }
        Charset::Utf16 { read } => {
            let (pairs, odd) = bytes.as_chunks::<2>();
            if !odd.is_empty() {
                return None;
            }
            let units = pairs.iter().map(|pair| read(*pair));
            for (index, unit) in char::decode_utf16(units).enumerate() {
                let c = unit.ok()?;
                if index > 0 || c != '\u{FEFF}' {
                    out.push(c);
                }
            }
        }
        Charset::SingleByte(end) => {
            let end: Vec<char> = end.chars().collect();
            let first = 256 - end.len();
            for &byte in bytes {
                let c = match usize::from(byte).checked_sub(first) {
                    Some(index) => *end.get(index)?,
                    None => char::from(byte),
                };
                if c == char::REPLACEMENT_CHARACTER {
                    return None;
                }
                out.push(c);
            }
        }
        Charset::Iso2022Jp => read_iso_2022_jp(rest, &mut out)?,
        Charset::Gb18030 => {
            while !rest.is_empty() {
                out.push(next_gb18030(&mut rest)?);
            }
        }
        Charset::Big5 => {
            while !rest.is_empty() {
                read_big5(&mut rest, &mut out)?;
            }
        }
        Charset::EucKr => {
            while !rest.is_empty() {
                out.push(match take(&mut rest)? {
                    byte @ 0..0x80 => char::from(byte),
                    lead => EUC_KR.char_at(lead, take(&mut rest)?)?,
                });
            }
        }
        Charset::ShiftJis => {
            while !rest.is_empty() {
                out.push(match take(&mut rest)? {
                    byte @ 0..=0x80 => char::from(byte),
                    byte @ 0xA1..=0xDF => half_width_katakana(byte)?,
                    lead => SHIFT_JIS.char_at(lead, take(&mut rest)?)?,
                });
            }
        }
        Charset::EucJp => {
            while !rest.is_empty() {
                out.push(match take(&mut rest)? {
                    byte @ 0..0x80 => char::from(byte),
                    0x8E => half_width_katakana(take(&mut rest)?)?,
                    0x8F => JIS_X_0212.char_at(take(&mut rest)?, take(&mut rest)?)?,
                    lead => JIS_X_0208.char_at(lead, take(&mut rest)?)?,
                });
            }
        }
    }
    Some(out)
}

#[derive(Clone, Copy)]
enum Charset {
    Utf8,
    Utf16 {
        read: fn([u8; 2]) -> u16,
    },
    /// One byte a character. Holds the characters of its last bytes.
    SingleByte(&'static str),
    /// GB 2312 and GBK are read as this too: it holds all of both.
    Gb18030,
    Big5,
    EucKr,
    ShiftJis,
    EucJp,
    Iso2022Jp,
}

impl Charset {
    /// Latin-1 and ASCII are read as windows-1252, as browsers do.
    fn named(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf8" | "utf-8"
            | "x-unicode20utf8" => Self::Utf8,
            "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16le"
            | "utf-16" => Self::Utf16 {
                read: u16::from_le_bytes,
            },
            "unicodefffe" | "utf-16be" => Self::Utf16 {
                read: u16::from_be_bytes,
            },
            "866" | "cp866" | "csibm866" | "ibm866" => Self::SingleByte(tables::IBM866),
            "csisolatin2" | "iso-8859-2" | "iso-ir-101" | "iso8859-2" | "iso88592"
            | "iso_8859-2" | "iso_8859-2:1987" | "l2" | "latin2" => {
                Self::SingleByte(tables::ISO_8859_2)
            }
            "csisolatin3" | "iso-8859-3" | "iso-ir-109" | "iso8859-3" | "iso88593"
            | "iso_8859-3" | "iso_8859-3:1988" | "l3" | "latin3" => {
                Self::SingleByte(tables::ISO_8859_3)
            }
            "csisolatin4" | "iso-8859-4" | "iso-ir-110" | "iso8859-4" | "iso88594"
            | "iso_8859-4" | "iso_8859-4:1988" | "l4" | "latin4" => {
                Self::SingleByte(tables::ISO_8859_4)
            }
            "csisolatincyrillic" | "cyrillic" | "iso-8859-5" | "iso-ir-144" | "iso8859-5"
            | "iso88595" | "iso_8859-5" | "iso_8859-5:1988" => Self::SingleByte(tables::ISO_8859_5),
            "arabic" | "asmo-708" | "csiso88596e" | "csiso88596i" | "csisolatinarabic"
            | "ecma-114" | "iso-8859-6" | "iso-8859-6-e" | "iso-8859-6-i" | "iso-ir-127"
            | "iso8859-6" | "iso88596" | "iso_8859-6" | "iso_8859-6:1987" => {
                Self::SingleByte(tables::ISO_8859_6)
            }
            "csisolatingreek" | "ecma-118" | "elot_928" | "greek" | "greek8" | "iso-8859-7"
            | "iso-ir-126" | "iso8859-7" | "iso88597" | "iso_8859-7" | "iso_8859-7:1987"
            | "sun_eu_greek" => Self::SingleByte(tables::ISO_8859_7),
            "csiso88598e" | "csisolatinhebrew" | "hebrew" | "iso-8859-8" | "iso-8859-8-e"
            | "iso-ir-138" | "iso8859-8" | "iso88598" | "iso_8859-8" | "iso_8859-8:1988"
            | "visual" | "csiso88598i" | "iso-8859-8-i" | "logical" => {
                Self::SingleByte(tables::ISO_8859_8)
            }
            "csisolatin6" | "iso-8859-10" | "iso-ir-157" | "iso8859-10" | "iso885910" | "l6"
            | "latin6" => Self::SingleByte(tables::ISO_8859_10),
            "iso-8859-13" | "iso8859-13" | "iso885913" => Self::SingleByte(tables::ISO_8859_13),
            "iso-8859-14" | "iso8859-14" | "iso885914" => Self::SingleByte(tables::ISO_8859_14),
            "csisolatin9" | "iso-8859-15" | "iso8859-15" | "iso885915" | "iso_8859-15" | "l9" => {
                Self::SingleByte(tables::ISO_8859_15)
            }
            "iso-8859-16" => Self::SingleByte(tables::ISO_8859_16),
            "cskoi8r" | "koi" | "koi8" | "koi8-r" | "koi8_r" => Self::SingleByte(tables::KOI8_R),
            "koi8-ru" | "koi8-u" => Self::SingleByte(tables::KOI8_U),
            "csmacintosh" | "mac" | "macintosh" | "x-mac-roman" => {
                Self::SingleByte(tables::MACINTOSH)
            }
            "dos-874" | "iso-8859-11" | "iso8859-11" | "iso885911" | "tis-620" | "windows-874" => {
                Self::SingleByte(tables::WINDOWS_874)
            }
            "cp1250" | "windows-1250" | "x-cp1250" => Self::SingleByte(tables::WINDOWS_1250),
            "cp1251" | "windows-1251" | "x-cp1251" => Self::SingleByte(tables::WINDOWS_1251),
            "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819"
            | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
            | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252" | "x-cp1252" => {
                Self::SingleByte(tables::WINDOWS_1252)
            }
            "cp1253" | "windows-1253" | "x-cp1253" => Self::SingleByte(tables::WINDOWS_1253),
            "cp1254" | "csisolatin5" | "iso-8859-9" | "iso-ir-148" | "iso8859-9" | "iso88599"
            | "iso_8859-9" | "iso_8859-9:1989" | "l5" | "latin5" | "windows-1254" | "x-cp1254" => {
                Self::SingleByte(tables::WINDOWS_1254)
            }
            "cp1255" | "windows-1255" | "x-cp1255" => Self::SingleByte(tables::WINDOWS_1255),
            "cp1256" | "windows-1256" | "x-cp1256" => Self::SingleByte(tables::WINDOWS_1256),
            "cp1257" | "windows-1257" | "x-cp1257" => Self::SingleByte(tables::WINDOWS_1257),
            "cp1258" | "windows-1258" | "x-cp1258" => Self::SingleByte(tables::WINDOWS_1258),
            "x-mac-cyrillic" | "x-mac-ukrainian" => Self::SingleByte(tables::X_MAC_CYRILLIC),
            "chinese" | "csgb2312" | "csiso58gb231280" | "gb2312" | "gb_2312" | "gb_2312-80"
            | "gbk" | "iso-ir-58" | "x-gbk" | "gb18030" => Self::Gb18030,
            "big5" | "big5-hkscs" | "cn-big5" | "csbig5" | "x-x-big5" => Self::Big5,
            "cseuckr" | "csksc56011987" | "euc-kr" | "iso-ir-149" | "korean" | "ks_c_5601-1987"
            | "ks_c_5601-1989" | "ksc5601" | "ksc_5601" | "windows-949" => Self::EucKr,
            "csshiftjis" | "ms932" | "ms_kanji" | "shift-jis" | "shift_jis" | "sjis"
            | "windows-31j" | "x-sjis" => Self::ShiftJis,
            "cseucpkdfmtjapanese" | "euc-jp" | "x-euc-jp" => Self::EucJp,
            "csiso2022jp" | "iso-2022-jp" => Self::Iso2022Jp,
            _ => return None,
        })
    }
}

/// The characters written as two bytes: one line for each first byte, one character on it for each
/// second byte, and a dot where there is none.
struct TwoByteTable {
    first: RangeInclusive<u8>,
    second: RangeInclusive<u8>,
    text: &'static str,
    /// `text` without its line ends, laid out on first use so that a character is found by index.
    chars: OnceLock<Vec<char>>,
}

impl TwoByteTable {
    const fn new(
        first: RangeInclusive<u8>,
        second: RangeInclusive<u8>,
        text: &'static str,
    ) -> Self {
        Self {
            first,
            second,
            text,
            chars: OnceLock::new(),
        }
    }

    fn chars(&self) -> &[char] {
        self.chars
            .get_or_init(|| self.text.chars().filter(|c| !c.is_control()).collect())
    }

    fn char_at(&self, first: u8, second: u8) -> Option<char> {
        if !self.first.contains(&first) || !self.second.contains(&second) {
            return None;
        }
        let row = usize::from(first - self.first.start());
        let column = usize::from(second - self.second.start());
        let found = *self.chars().get(row * self.second.len() + column)?;
        (found != '.').then_some(found)
    }
}

static GBK: TwoByteTable =
    TwoByteTable::new(0x81..=0xFE, 0x40..=0xFE, include_str!("charset/gbk.txt"));
static BIG5: TwoByteTable =
    TwoByteTable::new(0x81..=0xFE, 0x40..=0xFE, include_str!("charset/big5.txt"));
static EUC_KR: TwoByteTable =
    TwoByteTable::new(0x81..=0xFE, 0x41..=0xFE, include_str!("charset/euc_kr.txt"));
static SHIFT_JIS: TwoByteTable = TwoByteTable::new(
    0x81..=0xFC,
    0x40..=0xFC,
    include_str!("charset/shift_jis.txt"),
);
static JIS_X_0208: TwoByteTable = TwoByteTable::new(
    0xA1..=0xFE,
    0xA1..=0xFE,
    include_str!("charset/jis_x_0208.txt"),
);
static JIS_X_0212: TwoByteTable = TwoByteTable::new(
    0xA1..=0xFE,
    0xA1..=0xFE,
    include_str!("charset/jis_x_0212.txt"),
);

/// The next byte, if there is one.
fn take(rest: &mut &[u8]) -> Option<u8> {
    let (&byte, after) = rest.split_first()?;
    *rest = after;
    Some(byte)
}

/// The narrow katakana, which Japanese charsets keep in one run.
fn half_width_katakana(byte: u8) -> Option<char> {
    let index = byte.checked_sub(0xA1).filter(|index| *index < 63)?;
    char::from_u32(0xFF61 + u32::from(index))
}

fn next_gb18030(rest: &mut &[u8]) -> Option<char> {
    let first = take(rest)?;
    if first < 0x80 {
        return Some(char::from(first));
    }
    let second = take(rest)?;
    if !second.is_ascii_digit() {
        return GBK.char_at(first, second);
    }
    let (third, fourth) = (take(rest)?, take(rest)?);
    let digit = |byte: u8, digits: RangeInclusive<u8>| {
        digits
            .contains(&byte)
            .then(|| u32::from(byte - digits.start()))
    };
    let place = digit(first, 0x81..=0xFE)?;
    let place = place * 10 + digit(second, b'0'..=b'9')?;
    let place = place * 126 + digit(third, 0x81..=0xFE)?;
    let place = place * 10 + digit(fourth, b'0'..=b'9')?;
    // Everything past U+FFFF is in order. Below it, only what has no shorter form is there.
    match place {
        0..39_420 => {
            let next = GB18030_RANGES.partition_point(|(start, _)| *start <= place);
            let (start, code) = *GB18030_RANGES.get(next.checked_sub(1)?)?;
            char::from_u32(code + (place - start))
        }
        189_000.. => char::from_u32(0x10000 + (place - 189_000)),
        _ => None,
    }
}

fn read_big5(rest: &mut &[u8], out: &mut String) -> Option<()> {
    let first = take(rest)?;
    if first < 0x80 {
        out.push(char::from(first));
        return Some(());
    }
    let second = take(rest)?;
    // The four that Unicode writes as a letter and an accent.
    match (first, second) {
        (0x88, 0x62) => out.push_str("\u{CA}\u{304}"),
        (0x88, 0x64) => out.push_str("\u{CA}\u{30C}"),
        (0x88, 0xA3) => out.push_str("\u{EA}\u{304}"),
        (0x88, 0xA5) => out.push_str("\u{EA}\u{30C}"),
        _ => out.push(BIG5.char_at(first, second)?),
    }
    Some(())
}

/// ISO-2022-JP, Japanese mail's own charset: seven bits, with escapes that change what the bytes
/// after them mean.
fn read_iso_2022_jp(mut rest: &[u8], out: &mut String) -> Option<()> {
    enum Set {
        Ascii,
        /// ASCII but for two characters.
        Roman,
        Katakana,
        Kanji,
    }
    let mut set = Set::Ascii;
    let mut just_escaped = false;
    while let Some(byte) = take(&mut rest) {
        if byte == 0x1B {
            // An escape that changes nothing is a way to hide text from a filter, so it's refused.
            if just_escaped {
                return None;
            }
            just_escaped = true;
            set = match (take(&mut rest)?, take(&mut rest)?) {
                (b'(', b'B') => Set::Ascii,
                (b'(', b'J') => Set::Roman,
                (b'(', b'I') => Set::Katakana,
                (b'$', b'@' | b'B') => Set::Kanji,
                _ => return None,
            };
            continue;
        }
        just_escaped = false;
        // Shifts to yet other sets, which this one doesn't have.
        if byte >= 0x80 || matches!(byte, 0x0E | 0x0F) {
            return None;
        }
        out.push(match set {
            Set::Roman if byte == b'\\' => '¥',
            Set::Roman if byte == b'~' => '‾',
            Set::Ascii | Set::Roman => char::from(byte),
            Set::Katakana => half_width_katakana(byte | 0x80)?,
            Set::Kanji => {
                let second = take(&mut rest).filter(|second| *second < 0x80)?;
                JIS_X_0208.char_at(byte | 0x80, second | 0x80)?
            }
        });
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    const NAMES: [&str; 38] = [
        "utf-8",
        "utf-16le",
        "utf-16be",
        "ibm866",
        "iso-8859-1",
        "iso-8859-2",
        "iso-8859-3",
        "iso-8859-4",
        "iso-8859-5",
        "iso-8859-6",
        "iso-8859-7",
        "iso-8859-8",
        "iso-8859-9",
        "iso-8859-10",
        "iso-8859-11",
        "iso-8859-13",
        "iso-8859-14",
        "iso-8859-15",
        "iso-8859-16",
        "koi8-r",
        "koi8-u",
        "macintosh",
        "windows-1250",
        "windows-1251",
        "windows-1252",
        "windows-1253",
        "windows-1254",
        "windows-1255",
        "windows-1256",
        "windows-1257",
        "windows-1258",
        "x-mac-cyrillic",
        "gb18030",
        "big5",
        "euc-jp",
        "iso-2022-jp",
        "shift_jis",
        "euc-kr",
    ];

    #[test]
    fn every_charset_reads_its_own_language() {
        for (charset, bytes, text) in [
            ("GB2312", b"\xC4\xE3\xBA\xC3.txt".as_slice(), "你好.txt"),
            ("gbk", b"\x81\x40", "丂"),
            ("gb18030", b"\x94\x39\xDA\x33", "💩"),
            (
                "gb18030",
                b"\x81\x30\x81\x30\x84\x31\xA4\x39",
                "\u{80}\u{FFFF}",
            ),
            ("big5", b"\xA7\x41\xA6\x6E\x88\x62", "你好\u{CA}\u{304}"),
            ("big5-hkscs", b"\x87\x40", "䏰"),
            ("shift_jis", b"\x93\xFA\x96\x7B\xB1\\", "日本ｱ\\"),
            ("euc-jp", b"\xC6\xFC\xCB\xDC\x8E\xB1\x8F\xB0\xA1", "日本ｱ丂"),
            (
                "iso-2022-jp",
                b"\x1B$BF|K\\\x1B(Ba\x1B(J\\~\x1B(I1",
                "日本a¥‾ｱ",
            ),
            ("euc-kr", b"\xC7\xD1\xB1\xDB\x8C\x63", "한글똠"),
            ("iso-8859-7", b"\xC1\xE8\xDE\xED\xE1", "Αθήνα"),
            ("windows-1255", b"\xF9\xEC\xE5\xED", "שלום"),
            ("windows-1256", b"\xE3\xD1\xCD\xC8\xC7", "مرحبا"),
            ("tis-620", b"\xCA\xC7\xD1\xCA", "สวัส"),
            ("iso-8859-9", b"\xFEark\xFD", "şarkı"),
            ("koi8-u", b"\xEB\xC9\xA7\xD7", "Київ"),
            ("utf-16le", b"\xFF\xFEa\0=\xD8\xA9\xDC", "a💩"),
            ("utf-16be", b"\0a\xFE\xFF", "a\u{FEFF}"),
        ] {
            assert_eq!(decode(charset, bytes).as_deref(), Some(text), "{charset}");
        }
    }

    #[test]
    fn a_byte_out_of_place_leaves_no_text() {
        for (charset, bytes) in [
            ("gbk", b"\xC4".as_slice()),
            ("gbk", b"\x80"),
            ("gbk", b"\x81\x7F"),
            ("gb18030", b"\x81\x30\x81"),
            ("gb18030", b"\x81\x30\x20\x30"),
            // Between the two parts, and past U+10FFFF.
            ("gb18030", b"\x85\x30\x81\x30"),
            ("gb18030", b"\xFE\x39\xFE\x39"),
            ("big5", b"\x81\x40"),
            ("euc-kr", b"\xC9\xA1"),
            ("shift_jis", b"\xA0"),
            ("shift_jis", b"\xFD\x40"),
            ("euc-jp", b"\x8E\xE0"),
            ("euc-jp", b"\x8F\xB0"),
            ("iso-2022-jp", b"\x1B$BF"),
            ("iso-2022-jp", b"\x1B$BF\xFC"),
            ("iso-2022-jp", b"\x1B$X"),
            ("iso-2022-jp", b"\x1B$B\x1B(B"),
            ("iso-2022-jp", b"\xB1"),
            ("windows-1253", b"\xFF"),
            ("utf-16le", b"a"),
            ("utf-16le", b"\x00\xD8"),
            ("utf-8", b"\xFF"),
            ("iso-2022-kr", b"a"),
            ("no-such-charset", b"a"),
        ] {
            assert_eq!(decode(charset, bytes), None, "{charset} {bytes:x?}");
        }
    }

    #[test]
    fn two_byte_tables_are_complete() {
        for (table, characters) in [
            (&GBK, 23_940),
            (&BIG5, 18_590),
            (&EUC_KR, 17_048),
            (&SHIFT_JIS, 9_416),
            (&JIS_X_0208, 7_336),
            (&JIS_X_0212, 6_067),
        ] {
            let chars = table.chars();
            assert_eq!(chars.len(), table.first.len() * table.second.len());
            assert_eq!(chars.iter().filter(|c| **c != '.').count(), characters);
        }
        assert!(GB18030_RANGES.is_sorted_by(|a, b| a.0 < b.0));
    }

    #[test]
    fn ascii_reads_the_same_in_every_charset_built_on_it() {
        let ascii: Vec<u8> = (b' '..0x7F).collect();
        for name in NAMES.iter().filter(|name| !name.starts_with("utf-16")) {
            let read = decode(name, &ascii);
            assert_eq!(
                read.map(String::into_bytes).as_ref(),
                Some(&ascii),
                "{name}"
            );
        }
    }

    #[test]
    fn single_byte_tables_are_complete() {
        for name in NAMES {
            if let Some(Charset::SingleByte(end)) = Charset::named(name) {
                assert!(matches!(end.chars().count(), 96 | 128), "{name}");
            }
        }
    }

    #[test]
    fn random_bytes_never_panic_and_never_invent_text() {
        let mut random = Random(11);
        for _ in 0..50_000 {
            let name = random.one_of(&NAMES);
            let bytes: Vec<u8> = (0..random.below(9))
                .map(|_| match random.below(6) {
                    0 => 0x1B,
                    1 => random.one_of(b"$(@BIJ"),
                    _ => random.below(256) as u8,
                })
                .collect();
            if let Some(text) = decode(name, &bytes) {
                assert!(
                    !text.contains(char::REPLACEMENT_CHARACTER)
                        || name.starts_with("utf")
                        || name == "gb18030"
                );
                assert!(text.chars().count() <= bytes.len());
            }
        }
    }
}
