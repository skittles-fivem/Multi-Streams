//! `Content-Range` and `Retry-After`.

use std::time::{Duration, SystemTime};

use http::header::{CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, RETRY_AFTER};

use crate::version::text;

/// `bytes 0-9/100`, or `/*` if the server doesn't say how long the file is. `end` is the last byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

/// Digits and nothing else: no sign, no spaces.
fn number(text: &str) -> Option<u64> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    digits.then(|| text.parse().ok())?
}

/// What follows the unit.
fn in_bytes(value: &str) -> Option<&str> {
    let (unit, rest) = value.trim().split_once(|c: char| c.is_ascii_whitespace())?;
    unit.eq_ignore_ascii_case("bytes")
        .then(|| rest.trim_start())
}

fn parse(value: &str) -> Option<ContentRange> {
    let (range, total) = in_bytes(value)?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end) = (number(start)?, number(end)?);
    let total = match total {
        "*" => None,
        total => Some(number(total)?),
    };
    (start <= end).then_some(ContentRange { start, end, total })
}

pub fn content_range(headers: &HeaderMap) -> Option<ContentRange> {
    parse(&text(headers, CONTENT_RANGE)?)
}

/// `bytes */0`, how a server says that there is no first byte to send.
pub fn is_empty_file(headers: &HeaderMap) -> bool {
    text(headers, CONTENT_RANGE).is_some_and(|value| in_bytes(&value) == Some("*/0"))
}

pub fn content_length(headers: &HeaderMap) -> Option<u64> {
    number(text(headers, CONTENT_LENGTH)?.trim())
}

/// How long the server asks to be left alone: seconds, or a date.
pub fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = text(headers, RETRY_AFTER)?;
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        // One too long for a number is only cut down later on, like any other.
        return Some(Duration::from_secs(number(value).unwrap_or(u64::MAX)));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(name: http::HeaderName, value: &str) -> HeaderMap {
        HeaderMap::from_iter([(name, value.parse().unwrap())])
    }

    #[test]
    fn a_content_range_is_read_strictly() {
        let read = |value: &str| {
            content_range(&headers(CONTENT_RANGE, value)).map(|r| (r.start, r.end, r.total))
        };
        assert_eq!(read("bytes 0-1023/5000"), Some((0, 1023, Some(5000))));
        assert_eq!(read(" BYTES  7-7/* "), Some((7, 7, None)));
        for bad in [
            "bytes 9-8/10",
            "bytes */10",
            "items 0-1/2",
            "bytes 0-1",
            "bytes +0-1/2",
            "bytes 0-1/x",
            "bytes=0-1/2",
            "0-1/2",
            "bytes 0-99999999999999999999999/1",
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }
        assert_eq!(content_range(&HeaderMap::new()), None);
    }

    #[test]
    fn an_empty_file_is_known_by_its_refusal() {
        assert!(is_empty_file(&headers(CONTENT_RANGE, "bytes */0")));
        assert!(!is_empty_file(&headers(CONTENT_RANGE, "bytes */10")));
        assert!(!is_empty_file(&HeaderMap::new()));
    }

    #[test]
    fn a_server_asks_for_time_in_seconds_or_until_a_date() {
        let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        let read = |value| retry_after(&headers(RETRY_AFTER, value), now);
        assert_eq!(read("120"), Some(Duration::from_secs(120)));
        assert_eq!(read(" 0 "), Some(Duration::ZERO));
        let minute = Some(Duration::from_secs(60));
        assert_eq!(read("Sun, 06 Nov 1994 08:50:37 GMT"), minute);
        // In the past: right away.
        assert_eq!(read("Sun, 06 Nov 1994 08:00:00 GMT"), Some(Duration::ZERO));
        assert_eq!(
            read("99999999999999999999999"),
            Some(Duration::from_secs(u64::MAX))
        );
        for bad in ["soon", "", "-5", "1.5"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }
}
