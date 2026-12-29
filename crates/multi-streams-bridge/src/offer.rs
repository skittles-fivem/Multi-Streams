//! Reading what the extension sends. Whatever breaks a rule is refused whole.

use std::fmt;

use multi_streams_store::browser_context_from;
use multi_streams_types::state::BrowserContext;
use serde_json::{Map, Value};

/// In UTF-16 units, as the extension counts.
const MAX_LINK: usize = 8192;
const MAX_NAME: usize = 255;
const MAX_TOKENS: usize = 256;
/// The largest whole number JavaScript is sure of.
const MAX_NUMBER: u64 = (1 << 53) - 1;

/// A link the browser was about to download.
#[derive(Clone, PartialEq, Eq)]
pub struct Offer {
    pub url: String,
    /// Its sign-in there.
    pub browser: Option<BrowserContext>,
    /// The page the link was on.
    pub page_url: Option<String>,
    /// The user wants the browser to keep smaller files.
    pub min_bytes: Option<u64>,
    /// What the browser would call the file. Only it knows if the page chose a name.
    pub file_name: Option<String>,
    /// How long the browser's own answer says the file is.
    pub total_bytes: Option<u64>,
    /// What kind of file it is there.
    pub mime_type: Option<String>,
}

/// Without the links.
impl fmt::Debug for Offer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Offer")
            .field("browser", &self.browser)
            .field("min_bytes", &self.min_bytes)
            .field("total_bytes", &self.total_bytes)
            .field("mime_type", &self.mime_type)
            .finish_non_exhaustive()
    }
}

/// With whether the answer is to be asked for later. `None` if anything in it isn't as it should be.
/// Fields it doesn't know are left out.
pub(crate) fn read_offer(body: &[u8]) -> Option<(Offer, bool)> {
    let object = read_object(body)?;
    let web = |text: &String| is_web(text);
    let offer = Offer {
        url: text(object.get("url")?).filter(web)?,
        browser: optional(&object, "browser", browser_context_from)?,
        page_url: optional(&object, "pageUrl", |page| text(page).filter(web))?,
        min_bytes: optional(&object, "minBytes", amount)?,
        file_name: optional(&object, "fileName", file_name)?,
        total_bytes: optional(&object, "totalBytes", amount)?,
        mime_type: optional(&object, "mimeType", mime_type)?,
    };
    let is_later = optional(&object, "later", Value::as_bool)?;
    Some((offer, is_later.unwrap_or(false)))
}

/// The tokens of links that were offered. Those too many are left out, and so asked for again.
pub(crate) fn read_tokens(body: &[u8]) -> Option<Vec<String>> {
    let object = read_object(body)?;
    let tokens = object.get("tokens")?.as_array()?.iter().take(MAX_TOKENS);
    tokens
        .map(|token| token.as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn read_token(body: &[u8]) -> Option<String> {
    let object = read_object(body)?;
    object.get("token")?.as_str().map(str::to_owned)
}

fn read_object(body: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice(body).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

/// `None` if it is there but refused, as `null` is too.
fn optional<T>(
    object: &Map<String, Value>,
    key: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Option<Option<T>> {
    match object.get(key) {
        Some(value) => read(value).map(Some),
        None => Some(None),
    }
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let is_plain = !text.contains(|c: char| c.is_ascii_control());
    (is_plain && text.encode_utf16().count() <= MAX_LINK).then(|| text.to_owned())
}

fn is_web(link: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        let start = link.get(..scheme.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

fn amount(value: &Value) -> Option<u64> {
    // Less than nothing leaves nothing out.
    let below = value.as_i64().filter(|amount| *amount < 0);
    let amount = match below {
        Some(below) if below.unsigned_abs() <= MAX_NUMBER => 0,
        Some(_) => return None,
        None => value.as_u64()?,
    };
    (amount <= MAX_NUMBER).then_some(amount)
}

/// Only what can't be a name at all is refused: it is made fit for the disk later, as any other.
fn file_name(value: &Value) -> Option<String> {
    let name = text(value)?;
    let length = name.encode_utf16().count();
    let is_name = (1..=MAX_NAME).contains(&length) && !name.contains(['/', '\\']);
    is_name.then_some(name)
}

fn mime_type(value: &Value) -> Option<String> {
    let kind = text(value)?;
    (kind.encode_utf16().count() <= MAX_NAME).then_some(kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(value: &Value) -> Option<Offer> {
        read_offer(value.to_string().as_bytes()).map(|(offer, _)| offer)
    }

    #[test]
    fn a_whole_offer_is_read_and_shows_none_of_its_secrets() {
        let offer = read(&json!({
            "url": "HTTPS://files.test/a?token=secret",
            "browser": {
                "cookies": [{ "name": "id", "value": "secret", "domain": "files.test",
                    "hostOnly": true, "path": "/", "secure": true }],
                "name": "Chrome",
            },
            "pageUrl": "https://files.test/list?secret",
            "minBytes": 1024,
            "fileName": "Größe.zip",
            "totalBytes": 2048,
            "mimeType": "application/zip",
            "unheard-of": "ignored",
        }))
        .unwrap();
        assert_eq!(offer.url, "HTTPS://files.test/a?token=secret");
        assert_eq!(offer.browser.as_ref().unwrap().cookies.len(), 1);
        assert_eq!(offer.min_bytes, Some(1024));
        assert_eq!(offer.file_name.as_deref(), Some("Größe.zip"));
        assert_eq!(offer.total_bytes, Some(2048));
        assert_eq!(offer.mime_type.as_deref(), Some("application/zip"));
        assert!(!format!("{offer:?}").contains("secret"), "{offer:?}");
    }

    #[test]
    fn only_the_link_is_needed() {
        let offer = read(&json!({ "url": "http://a.test/" })).unwrap();
        assert_eq!(offer.browser, None);
        assert_eq!(offer.page_url, None);
        assert_eq!(offer.min_bytes, None);
        assert_eq!(offer.file_name, None);
        assert_eq!((offer.total_bytes, offer.mime_type), (None, None));
    }

    #[test]
    fn one_bad_value_refuses_it_all() {
        let link = "https://a.test/";
        for bad in [
            json!([]),
            json!("https://a.test/"),
            json!({}),
            json!({ "url": 1 }),
            json!({ "url": "magnet:?xt=urn:btih:1" }),
            json!({ "url": "file:///C:/secret" }),
            json!({ "url": "ftp://a.test/a" }),
            json!({ "url": " https://a.test/" }),
            json!({ "url": "https://a.test/\r\nHost: evil" }),
            json!({ "url": format!("{link}{}", "a".repeat(MAX_LINK)) }),
            json!({ "url": link, "browser": null }),
            json!({ "url": link, "browser": {} }),
            json!({ "url": link, "browser": { "cookies": [], "userAgent": "a\nb" } }),
            json!({ "url": link, "pageUrl": null }),
            json!({ "url": link, "pageUrl": "chrome://settings" }),
            json!({ "url": link, "minBytes": "1" }),
            json!({ "url": link, "minBytes": 1.5 }),
            json!({ "url": link, "minBytes": MAX_NUMBER + 1 }),
            json!({ "url": link, "minBytes": null }),
            json!({ "url": link, "fileName": "" }),
            json!({ "url": link, "fileName": "a/b" }),
            json!({ "url": link, "fileName": "..\\b" }),
            json!({ "url": link, "fileName": "a\u{0}" }),
            json!({ "url": link, "fileName": "a".repeat(MAX_NAME + 1) }),
            json!({ "url": link, "totalBytes": "1" }),
            json!({ "url": link, "mimeType": 1 }),
            json!({ "url": link, "mimeType": "a".repeat(MAX_NAME + 1) }),
            json!({ "url": link, "later": 1 }),
        ] {
            assert_eq!(read(&bad), None, "{bad}");
        }
        for junk in [
            &b""[..],
            b"{",
            b"\xff\xfe",
            b"{\"url\":\"https://a.test/\"} x",
        ] {
            assert_eq!(read_offer(junk), None);
        }
        // Brackets without end must not take the program down with them.
        assert_eq!(read_offer("[".repeat(64 * 1024).as_bytes()), None);
    }

    #[test]
    fn a_least_size_below_nothing_leaves_nothing_out() {
        let offer = read(&json!({ "url": "http://a.test/", "minBytes": -5 }));
        assert_eq!(offer.unwrap().min_bytes, Some(0));
    }
}
