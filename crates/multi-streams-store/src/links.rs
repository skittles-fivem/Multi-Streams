//! What is secret in a download's links. A login or a signature works for anybody who reads it, so
//! a manifest holds each link without them, and the whole ones sealed beside it.

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::format::link_without_login;
use multi_streams_types::state::Secret;
use serde_json::Value;

use crate::json::{Object, put};
use crate::secret::SecretStore;

const SEALED: &str = "links";

/// Where links are, in the order they are sealed in.
const PLACES: [(&str, &str); 4] = [
    ("state", "url"),
    ("state", "requestedUrl"),
    ("request", "url"),
    ("request", "requestedUrl"),
];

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

/// Cuts a manifest's links, and adds the whole ones sealed if that took anything away. If they
/// can't be sealed they are lost, and the manifest says so.
pub(crate) fn seal(manifest: &mut Object, secrets: &dyn SecretStore) {
    let mut whole = Vec::new();
    let mut has_secret = false;
    for (part, key) in PLACES {
        let link = manifest.get_mut(part).and_then(|part| part.get_mut(key));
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
            manifest,
            SEALED,
            Some(secrets.seal(&whole).unwrap_or_default()),
        );
    }
}

pub(crate) struct Opened {
    pub manifest: Object,
    /// The whole links are lost, so nobody can go on with these.
    pub is_cut: bool,
}

/// Puts the whole links back. `None` if nothing was taken from them.
pub(crate) fn open(manifest: &Object, secrets: &dyn SecretStore) -> Option<Opened> {
    let sealed = manifest.get(SEALED)?;
    let mut manifest = manifest.clone();
    let whole = (sealed.as_str())
        .and_then(|sealed| secrets.unseal(sealed).ok())
        .and_then(|whole| serde_json::from_str::<Vec<Value>>(whole.reveal()).ok())
        .filter(|whole| whole.len() == PLACES.len());
    let is_cut = whole.is_none();
    for ((part, key), link) in PLACES.into_iter().zip(whole.unwrap_or_default()) {
        if link.is_string()
            && let Some(Value::Object(part)) = manifest.get_mut(part)
        {
            part.insert(key.to_owned(), link);
        }
    }
    Some(Opened { manifest, is_cut })
}

pub(crate) fn cannot_be_opened() -> Error {
    Error::new(
        ErrorKind::InvalidLink,
        "This download’s saved link can’t be read any more. Give it a new link to go on.",
    )
}

#[cfg(test)]
mod tests {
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
        }
    }
}
