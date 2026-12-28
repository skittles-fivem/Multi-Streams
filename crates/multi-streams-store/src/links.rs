//! What is secret in a download's links. A login or a signature works for anybody who reads it, so
//! a manifest or an entry of the history holds each link without them, and the whole ones sealed
//! beside it.

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::format::link_without_login;
use multi_streams_types::state::Secret;
use serde_json::Value;

use crate::json::{Object, put};
use crate::secret::SecretStore;

const SEALED: &str = "links";

/// Where a record holds links, in the order they are sealed in.
type Places = [&'static [&'static str]];
pub(crate) const MANIFEST: &Places = &[
    &["state", "url"],
    &["state", "requestedUrl"],
    &["request", "url"],
    &["request", "requestedUrl"],
];
pub(crate) const ENTRY: &Places = &[&["url"], &["requestedUrl"]];

fn at<'a>(record: &'a mut Object, place: &[&str]) -> Option<&'a mut Value> {
    let (first, rest) = place.split_first()?;
    let mut value = record.get_mut(*first)?;
    for key in rest {
        value = value.get_mut(key)?;
    }
    Some(value)
}

/// A web link's server and path. Any other kind is no secret, or has no part that could go.
fn cut(link: &str) -> String {
    let is_web = (link.split_once(':')).is_some_and(|(kind, _)| {
        ["http", "https"]
            .iter()
            .any(|web| kind.eq_ignore_ascii_case(web))
    });
    if !is_web {
        return link.to_owned();
    }
    let link = link_without_login(link);
    let end = link.find(['?', '#']).unwrap_or(link.len());
    link[..end].to_owned()
}

/// Whether [`seal`] would take anything away.
pub(crate) fn has_secret(record: &Object, places: &Places) -> bool {
    places.iter().any(|place| {
        let mut keys = place.iter();
        let first = keys.next().and_then(|key| record.get(*key));
        let link = keys.fold(first, |value, key| value?.get(*key));
        let link = link.and_then(Value::as_str);
        link.is_some_and(|link| cut(link) != link)
    })
}

/// Cuts a record's links, and adds the whole ones sealed if that took anything away. If they can't
/// be sealed they are lost, and the record says so.
pub(crate) fn seal(record: &mut Object, places: &Places, secrets: &dyn SecretStore) {
    let mut whole = Vec::new();
    let mut has_secret = false;
    for place in places {
        let link = at(record, place);
        whole.push(link.as_deref().cloned().unwrap_or(Value::Null));
        if let Some(Value::String(link)) = link {
            let short = cut(link);
            has_secret |= short != *link;
            *link = short;
        }
    }
    if has_secret {
        let whole = Secret::new(Value::from(whole).to_string());
        put(
            record,
            SEALED,
            Some(secrets.seal(&whole).unwrap_or_default()),
        );
    }
}

pub(crate) struct Opened {
    pub record: Object,
    /// The whole links are lost, so nobody can go on with these.
    pub is_cut: bool,
}

/// Puts the whole links back. `None` if nothing was taken from them.
pub(crate) fn open(record: &Object, places: &Places, secrets: &dyn SecretStore) -> Option<Opened> {
    let sealed = record.get(SEALED)?;
    let mut record = record.clone();
    let whole = (sealed.as_str())
        .and_then(|sealed| secrets.unseal(sealed).ok())
        .and_then(|whole| serde_json::from_str::<Vec<Value>>(whole.reveal()).ok())
        .filter(|whole| whole.len() == places.len());
    let is_cut = whole.is_none();
    for (place, link) in places.iter().zip(whole.unwrap_or_default()) {
        if link.is_string()
            && let Some(cut) = at(&mut record, place)
        {
            *cut = link;
        }
    }
    Some(Opened { record, is_cut })
}

/// Whether [`seal`] has been here.
pub(crate) fn is_sealed(record: &Object) -> bool {
    record.contains_key(SEALED)
}

pub(crate) fn cannot_be_opened() -> Error {
    Error::new(
        ErrorKind::InvalidLink,
        "This download’s saved link can’t be read any more. Give it a new link to go on.",
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_what_can_be_secret_is_cut() {
        for (link, short) in [
            (
                "https://me:pw@h.test/a/b.zip?sig=S#x",
                "https://h.test/a/b.zip",
            ),
            ("HTTP://h.test?token=S", "HTTP://h.test"),
            ("https://h.test/a@b", "https://h.test/a@b"),
            ("magnet:?xt=urn:btih:abc", "magnet:?xt=urn:btih:abc"),
            ("", ""),
        ] {
            assert_eq!(cut(link), short);
            for place in [&["url"][..], &["state", "url"]] {
                let record = (place.iter().rev())
                    .fold(Value::from(link), |value, key| json!({ *key: value }));
                let record = record.as_object().unwrap();
                assert_eq!(has_secret(record, &[place]), link != short, "{link}");
            }
        }
        assert!(!has_secret(&Object::new(), MANIFEST));
    }
}
