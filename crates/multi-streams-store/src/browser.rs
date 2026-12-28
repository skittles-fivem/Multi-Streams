//! The browser's sign-in, as sealed in a manifest and as the extension sends it.

use multi_streams_types::state::{BrowserContext, BrowserCookie, Secret};
use serde_json::{Value, json};

use crate::json::{Fields, Object, put};

const MAX_COOKIES: usize = 500;
/// In UTF-16 units, as the original counted.
const MAX_TEXT: usize = 8192;
const MAX_NAME: usize = 40;

/// Reads a sign-in from outside the app. Only known fields are kept, and one bad value refuses it
/// all: a line break would start a header of its own.
pub fn browser_context_from(value: &Value) -> Option<BrowserContext> {
    let context = value.as_object()?;
    let cookies = context.list("cookies")?;
    if cookies.len() > MAX_COOKIES {
        return None;
    }
    let referer = optional(context, "referer")?;
    let is_web = |link: &String| {
        let starts = |scheme: &str| {
            link.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        };
        starts("http://") || starts("https://")
    };
    if !referer.as_ref().is_none_or(is_web) {
        return None;
    }
    let name = optional(context, "name")?;
    if name.as_ref().is_some_and(|name| length(name) > MAX_NAME) {
        return None;
    }
    Some(BrowserContext {
        cookies: cookies.iter().map(cookie).collect::<Option<_>>()?,
        referer,
        user_agent: optional(context, "userAgent")?,
        name,
    })
}

fn cookie(value: &Value) -> Option<BrowserCookie> {
    let cookie = value.as_object()?;
    // `;` is what separates cookies.
    let part = |key| text(cookie, key).filter(|text| !text.contains(';'));
    Some(BrowserCookie {
        name: part("name")?,
        value: Secret::new(part("value")?),
        domain: text(cookie, "domain")?,
        host_only: cookie.flag("hostOnly")?,
        path: text(cookie, "path").filter(|path| path.starts_with('/'))?,
        secure: cookie.flag("secure")?,
    })
}

/// `None` if it is there but refused.
fn optional(object: &Object, key: &str) -> Option<Option<String>> {
    if object.contains_key(key) {
        text(object, key).map(Some)
    } else {
        Some(None)
    }
}

fn text(object: &Object, key: &str) -> Option<String> {
    object
        .owned(key)
        .filter(|text| length(text) <= MAX_TEXT && !text.contains(|c: char| c.is_ascii_control()))
}

fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The whole sign-in as text to seal.
pub(crate) fn write(context: &BrowserContext) -> Secret {
    let cookies = context.cookies.iter().map(|cookie| {
        json!({
            "name": cookie.name,
            "value": cookie.value.reveal(),
            "domain": cookie.domain,
            "hostOnly": cookie.host_only,
            "path": cookie.path,
            "secure": cookie.secure,
        })
    });
    let mut object = Object::new();
    object.insert("cookies".into(), cookies.collect());
    put(&mut object, "referer", context.referer.as_deref());
    put(&mut object, "userAgent", context.user_agent.as_deref());
    put(&mut object, "name", context.name.as_deref());
    Secret::new(Value::Object(object).to_string())
}

pub(crate) fn read(text: &Secret) -> Option<BrowserContext> {
    browser_context_from(&serde_json::from_str(text.reveal()).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> Value {
        json!({
            "cookies": [{
                "name": "session", "value": "abc", "domain": ".example.com",
                "hostOnly": false, "path": "/", "secure": true,
            }],
            "referer": "HTTPS://example.com/page",
            "userAgent": "UA",
            "name": "Firefox",
        })
    }

    // e2e/browserContext.spec.ts
    #[test]
    fn browser_context_from_outside_is_checked_and_a_header_break_is_refused() {
        let mut extra = valid();
        extra["extra"] = json!("dropped");
        let context = browser_context_from(&extra).unwrap();
        assert_eq!(context.cookies[0].value.reveal(), "abc");
        assert_eq!(read(&write(&context)), Some(context.clone()));
        assert!(!format!("{context:?}").contains("abc"));

        for (field, value) in [
            ("userAgent", json!("UA\nHost: evil")),
            ("userAgent", json!(null)),
            ("userAgent", json!("x".repeat(MAX_TEXT + 1))),
            ("referer", json!("javascript:alert(1)")),
            ("referer", json!("é")),
            ("name", json!("x".repeat(41))),
            ("cookies", json!("cookies")),
            (
                "cookies",
                Value::from(vec![valid()["cookies"][0].clone(); 501]),
            ),
        ] {
            let mut context = valid();
            context[field] = value;
            assert_eq!(browser_context_from(&context), None, "{field}");
        }
        for (field, value) in [
            ("value", json!("a\r\nX-Evil: 1")),
            ("value", json!("a; b=c")),
            ("name", json!("a;")),
            ("value", json!(1)),
            ("path", json!("docs")),
            ("domain", json!("a\u{7f}")),
            ("hostOnly", json!("yes")),
            ("secure", json!(null)),
        ] {
            let mut context = valid();
            context["cookies"][0][field] = value;
            assert_eq!(browser_context_from(&context), None, "{field}");
        }
        assert_eq!(browser_context_from(&json!("cookies")), None);
        assert_eq!(browser_context_from(&json!({})), None);
    }
}
