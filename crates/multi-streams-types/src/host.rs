//! The host of a link as a browser writes it, so that one dressed up as another can't pass for it.

use std::net::{Ipv4Addr, Ipv6Addr};

/// The one way to write the host of a web link: lowercase, escapes undone, a number spelled out as
/// its IPv4 address, and letters outside ASCII in Punycode ("xn--bcher-kva.de"). `None` if it can't
/// be a host.
///
/// Unicode's own mapping of look-alikes (IDNA) takes tables this doesn't have: letters are only
/// made lowercase, and the full-width dots read as dots. A host written in some rarer form thus
/// comes out as another `xn--` name than in a browser, but never as a plain one. Nor is what follows an
/// `xn--` checked, where a browser may refuse it.
pub fn normal_host(host: &str) -> Option<String> {
    if host.starts_with('[') {
        return ipv6(host);
    }
    let labels: Vec<String> = unescape(host)?
        .to_lowercase()
        .split(['.', '\u{3002}', '\u{FF0E}', '\u{FF61}'])
        .map(ascii_label)
        .collect::<Option<_>>()?;
    let host = labels.join(".");
    if host.is_empty() || host.chars().any(is_forbidden) {
        return None;
    }
    // One dot may end a host.
    let last = match labels.as_slice() {
        [.., last, end] if end.is_empty() => last,
        [.., last] => last,
        [] => return None,
    };
    let is_number = !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())
        || last.starts_with("0x") && number(last).is_some();
    if is_number {
        return ipv4(host.strip_suffix('.').unwrap_or(&host));
    }
    Some(host)
}

/// The host of a link that isn't a web one, which means whatever its scheme says: written as it is,
/// but for the characters a link can't hold, which are escaped. `None` if it can't be a host.
pub fn normal_opaque_host(host: &str) -> Option<String> {
    if host.starts_with('[') {
        return ipv6(host);
    }
    let mut out = String::with_capacity(host.len());
    for c in host.chars() {
        // Escapes stay, and most control characters become them.
        if "\0\t\n\r #/:<>?@[\\]^|".contains(c) {
            return None;
        }
        if c.is_ascii() && !c.is_ascii_control() {
            out.push(c);
        } else {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    Some(out)
}

/// An IPv6 address in its brackets.
fn ipv6(host: &str) -> Option<String> {
    let address: Ipv6Addr = host.strip_prefix('[')?.strip_suffix(']')?.parse().ok()?;
    Some(match address.to_ipv4_mapped() {
        // Rust would end it as an IPv4 address; browsers don't.
        Some(_) => {
            let [.., high, low] = address.segments();
            format!("[::ffff:{high:x}:{low:x}]")
        }
        None => format!("[{address}]"),
    })
}

/// What no web host has in it.
fn is_forbidden(c: char) -> bool {
    c.is_control() || " #/:<>?@[\\]^|%\u{FFFD}".contains(c)
}

/// Undoes the percent-escapes, leaving malformed ones. `None` if they don't spell UTF-8.
fn unescape(host: &str) -> Option<String> {
    let bytes = host.as_bytes();
    let digit = |at: usize| char::from(*bytes.get(at)?).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let escaped = digit(at + 1).zip(digit(at + 2));
        match escaped.and_then(|(high, low)| u8::try_from(high * 16 + low).ok()) {
            Some(value) if byte == b'%' => {
                out.push(value);
                at += 3;
            }
            _ => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// A number in an IPv4 address: decimal, octal after a 0, hexadecimal after "0x".
fn number(text: &str) -> Option<u64> {
    let (digits, radix) = if let Some(digits) = text.strip_prefix("0x") {
        (digits, 16)
    } else if text.len() > 1 && text.starts_with('0') {
        (&text[1..], 8)
    } else {
        (text, 10)
    };
    if digits.is_empty() {
        // "0x" alone is 0; nothing at all isn't a number.
        return (radix == 16).then_some(0);
    }
    digits.chars().try_fold(0_u64, |value, c| {
        // Past any address, how far past doesn't matter.
        let digit = u64::from(c.to_digit(radix)?);
        Some(value.saturating_mul(radix.into()).saturating_add(digit))
    })
}

/// An address of up to four numbers, the last of which fills all the bytes left.
fn ipv4(host: &str) -> Option<String> {
    let numbers: Vec<u64> = host.split('.').map(number).collect::<Option<_>>()?;
    let (last, first) = numbers.split_last()?;
    let left = 4_u32.checked_sub(u32::try_from(first.len()).ok()?)?;
    if left == 0 || *last >= 1 << (8 * left) {
        return None;
    }
    let mut address = *last;
    for (at, value) in (0..4_u32).zip(first) {
        if *value > 255 {
            return None;
        }
        address += value << (8 * (3 - at));
    }
    Some(Ipv4Addr::from(u32::try_from(address).ok()?).to_string())
}

/// One label of a host, in Punycode if ASCII can't write it.
fn ascii_label(label: &str) -> Option<String> {
    if label.is_ascii() {
        return Some(label.to_owned());
    }
    // One that says it's encoded already can't also need it. And past any real length, stop: the
    // encoding takes time that grows with its square.
    if label.starts_with("xn--") || label.len() > 1000 {
        return None;
    }
    Some(format!("xn--{}", punycode(label)?))
}

/// 0 to 25 are the letters and 26 to 35 the digits.
fn punycode_digit(value: u32) -> Option<char> {
    let value = u8::try_from(value).ok()?;
    Some(char::from(match value {
        0..26 => b'a' + value,
        26..36 => b'0' + (value - 26),
        _ => return None,
    }))
}

/// RFC 3492. `None` if the numbers get out of hand.
fn punycode(label: &str) -> Option<String> {
    const BASE: u32 = 36;
    const T_MIN: u32 = 1;
    const T_MAX: u32 = 26;

    let mut out: String = label.chars().filter(char::is_ascii).collect();
    let plain = u32::try_from(out.len()).ok()?;
    if plain > 0 {
        out.push('-');
    }
    let length = u32::try_from(label.chars().count()).ok()?;
    let (mut code, mut delta, mut bias) = (128_u32, 0_u32, 72_u32);
    let mut handled = plain;
    while handled < length {
        let next = label.chars().map(u32::from).filter(|c| *c >= code).min()?;
        delta = delta.checked_add((next - code).checked_mul(handled + 1)?)?;
        code = next;
        for c in label.chars().map(u32::from) {
            if c < code {
                delta = delta.checked_add(1)?;
            }
            if c != code {
                continue;
            }
            let mut rest = delta;
            let mut k = BASE;
            loop {
                let threshold = k.saturating_sub(bias).clamp(T_MIN, T_MAX);
                if rest < threshold {
                    break;
                }
                let span = BASE - threshold;
                out.push(punycode_digit(threshold + (rest - threshold) % span)?);
                rest = (rest - threshold) / span;
                k += BASE;
            }
            out.push(punycode_digit(rest)?);
            // The bias follows how large the numbers have been running.
            delta /= if handled == plain { 700 } else { 2 };
            delta += delta / (handled + 1);
            let mut shift = 0;
            while delta > (BASE - T_MIN) * T_MAX / 2 {
                delta /= BASE - T_MIN;
                shift += BASE;
            }
            bias = shift + (BASE - T_MIN + 1) * delta / (delta + 38);
            delta = 0;
            handled += 1;
        }
        delta = delta.checked_add(1)?;
        code += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    #[test]
    fn a_host_reads_as_a_browser_writes_it() {
        for (host, normal) in [
            ("Example.COM", "example.com"),
            ("example.com.", "example.com."),
            ("ex%61mple.com", "example.com"),
            ("my_host-1", "my_host-1"),
            ("bücher.de", "xn--bcher-kva.de"),
            ("B%C3%9Ccher.de", "xn--bcher-kva.de"),
            ("аррӏе.com", "xn--80ak6aa92e.com"),
            ("例え。テスト", "xn--r8jz45g.xn--zckzah"),
            ("münchen-ost.de", "xn--mnchen-ost-9db.de"),
            ("💩.la", "xn--ls8h.la"),
            ("0x7f.1", "127.0.0.1"),
            ("2130706433", "127.0.0.1"),
            ("0177.0.0.01.", "127.0.0.1"),
            ("1.2.3", "1.2.0.3"),
            ("0x", "0.0.0.0"),
            ("1.2.3.4x", "1.2.3.4x"),
            ("[::1]", "[::1]"),
            ("[2001:DB8:0:0:1:0:0:1]", "[2001:db8::1:0:0:1]"),
            ("[::ffff:1.2.3.4]", "[::ffff:102:304]"),
        ] {
            assert_eq!(normal_host(host).as_deref(), Some(normal), "{host}");
        }
        for broken in [
            "",
            "a b",
            "a<b",
            "a%zz",
            "a%2Fb",
            "a%00",
            "%FF",
            "a|b",
            "[::1",
            "[]",
            "[fe80::1%eth0]",
            "256.1.1.1",
            "1.2.3.4.5",
            "1.2.3.08",
            "4294967296",
            "a.1",
            "99999999999999999999999",
        ] {
            assert_eq!(normal_host(broken), None, "{broken}");
        }
    }

    #[test]
    fn a_host_of_another_scheme_is_left_as_it_is() {
        for (host, normal) in [
            ("Tracker", Some("Tracker")),
            ("a%zz", Some("a%zz")),
            ("é", Some("%C3%A9")),
            ("[::1]", Some("[::1]")),
            ("", Some("")),
            ("a b", None),
            ("a]", None),
            ("[::1]x", None),
        ] {
            assert_eq!(normal_opaque_host(host).as_deref(), normal, "{host}");
        }
    }

    #[test]
    fn any_host_comes_out_plain_and_stays_the_same_or_not_at_all() {
        const PIECES: [&str; 18] = [
            ".", "0x", "1", "255", "08", "a", "Z", "-", "xn--", "%", "%41", "%C3%BC", "ü", "İ",
            "漢", "💩", "。", "[::",
        ];
        let mut random = Random(3);
        for _ in 0..50_000 {
            let pieces = random.below(8);
            let host: String = (0..pieces).map(|_| random.one_of(&PIECES)).collect();
            if let Some(normal) = normal_host(&host) {
                assert!(normal.is_ascii(), "{host}");
                assert_eq!(normal_host(&normal), Some(normal), "{host}");
            }
        }
        assert_eq!(normal_host(&"漢字".repeat(100_000)), None);
        assert!(normal_host(&"\u{10FFFF}a".repeat(200)).is_some());
    }
}
