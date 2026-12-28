//! Which version of a file a response is from.

use http::header::{ETAG, HeaderMap, HeaderName, LAST_MODIFIED};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::state::FileValidators;

/// What a server says about the version it serves.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Version {
    pub validators: FileValidators,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Nothing suggests another file.
    Same,
    /// The same bytes can't have another size: this is proof.
    Size(String),
    /// Only a hint, as servers that share the load may label the same bytes differently. The bytes
    /// themselves have to settle it.
    Validators(String),
}

/// A header as text, whatever bytes are in it.
pub fn text(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    let value = headers.get(name)?;
    Some(String::from_utf8_lossy(value.as_bytes()).into_owned())
}

pub fn validators(headers: &HeaderMap) -> FileValidators {
    let filled = |name| text(headers, name).filter(|value| !value.is_empty());
    FileValidators {
        etag: filled(ETAG),
        last_modified: filled(LAST_MODIFIED),
    }
}

/// Without what differs between servers though the bytes don't: the mark of a weak one, the quotes,
/// and the ending some servers add for a compressed variant.
pub fn normalize_etag(etag: &str) -> &str {
    let mut etag = etag.trim();
    if let Some((mark, rest)) = etag.split_at_checked(2)
        && mark.eq_ignore_ascii_case("w/")
    {
        etag = rest;
    }
    if let Some(inner) = etag.strip_prefix('"').and_then(|e| e.strip_suffix('"')) {
        etag = inner;
    }
    if let Some(at) = etag.rfind(['-', ';']) {
        let ending = &etag[at + 1..];
        let known = ["gzip", "br", "deflate", "zstd"];
        if known.iter().any(|one| ending.eq_ignore_ascii_case(one)) {
            etag = &etag[..at];
        }
    }
    etag
}

/// `accepted` are the labels the download began with, and those whose bytes turned out the same
/// since.
pub fn compare(accepted: &[FileValidators], total_bytes: Option<u64>, seen: &Version) -> Check {
    if let (Some(expected), Some(now)) = (total_bytes, seen.total_bytes)
        && expected != now
    {
        return Check::Size(format!("it is now {now} bytes instead of {expected}"));
    }
    let mut etags = accepted.iter().filter_map(|one| one.etag.as_deref());
    if let Some(etag) = &seen.validators.etag
        && etags.clone().next().is_some()
    {
        // A match settles it, whatever the dates say.
        return if etags.any(|one| normalize_etag(one) == normalize_etag(etag)) {
            Check::Same
        } else {
            Check::Validators(format!("its ETag is now {etag}"))
        };
    }
    let mut dates = accepted
        .iter()
        .filter_map(|one| one.last_modified.as_deref());
    if let Some(date) = &seen.validators.last_modified
        && dates.clone().next().is_some()
        && !dates.any(|one| one == date)
    {
        return Check::Validators(format!("it was modified at {date}"));
    }
    Check::Same
}

/// Whether a response bears a label known to be the file's. Unlike [`compare`], silence isn't taken
/// for a yes.
pub fn is_labelled(accepted: &[FileValidators], seen: &FileValidators) -> bool {
    accepted.iter().any(|one| match (&one.etag, &seen.etag) {
        (Some(own), Some(etag)) => normalize_etag(own) == normalize_etag(etag),
        _ => seen.last_modified.is_some() && one.last_modified == seen.last_modified,
    })
}

pub fn changed(detail: &str) -> Error {
    Error::new(
        ErrorKind::RemoteChanged,
        format!(
            "The file on the server changed during the download ({detail}). Start the download over."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(etag: &str, date: &str) -> FileValidators {
        let filled = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        FileValidators {
            etag: filled(etag),
            last_modified: filled(date),
        }
    }

    fn check(accepted: &[FileValidators], etag: &str, date: &str) -> Check {
        let seen = Version {
            validators: label(etag, date),
            total_bytes: Some(10),
        };
        compare(accepted, Some(10), &seen)
    }

    #[test]
    fn an_etag_is_compared_without_what_varies_between_servers() {
        for etag in [
            "\"v1\"",
            "W/\"v1\"",
            "w/\"v1\"",
            " \"v1-gzip\" ",
            "\"v1;br\"",
            "v1",
            "W/\"v1-ZSTD\"",
        ] {
            assert_eq!(normalize_etag(etag), "v1", "{etag}");
        }
        assert_eq!(normalize_etag("\"v1-gzip-gzip\""), "v1-gzip");
        assert_eq!(normalize_etag("\"v1-gzipped\""), "v1-gzipped");
        assert_eq!(normalize_etag("\""), "\"");
        assert_eq!(normalize_etag("\u{e9}"), "\u{e9}");
        assert_eq!(normalize_etag(""), "");
    }

    #[test]
    fn another_size_is_proof_and_an_unknown_one_says_nothing() {
        let own = [label("\"a\"", "")];
        let mut seen = Version {
            validators: label("\"a\"", ""),
            total_bytes: Some(12),
        };
        let proof = Check::Size("it is now 12 bytes instead of 10".into());
        assert_eq!(compare(&own, Some(10), &seen), proof);
        assert_eq!(compare(&own, None, &seen), Check::Same);
        seen.total_bytes = None;
        assert_eq!(compare(&own, Some(10), &seen), Check::Same);
    }

    #[test]
    fn silence_is_no_label() {
        let own = [label("", ""), label("\"a\"", "Monday")];
        assert!(is_labelled(&own, &label("W/\"a\"", "")));
        assert!(is_labelled(&own, &label("", "Monday")));
        for other in [
            label("", ""),
            label("\"b\"", "Monday"),
            label("", "Tuesday"),
        ] {
            assert!(!is_labelled(&own, &other), "{other:?}");
        }
        assert!(!is_labelled(&own[..1], &label("", "")));
    }

    #[test]
    fn an_etag_decides_before_a_date() {
        let own = [label("\"a\"", "Monday"), label("\"b\"", "")];
        assert_eq!(check(&own, "\"a\"", "Tuesday"), Check::Same);
        assert_eq!(check(&own, "W/\"b\"", ""), Check::Same);
        let other = Check::Validators("its ETag is now \"c\"".into());
        assert_eq!(check(&own, "\"c\"", "Monday"), other);
        // Without one on either side, the date is all there is.
        let other = Check::Validators("it was modified at Tuesday".into());
        assert_eq!(check(&own, "", "Tuesday"), other);
        assert_eq!(check(&own, "", "Monday"), Check::Same);
        let dated = [label("", "Monday")];
        assert_eq!(check(&dated, "\"c\"", "Tuesday"), other);
        assert_eq!(check(&[], "\"c\"", "Tuesday"), Check::Same);
    }
}
