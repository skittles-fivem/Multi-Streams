//! Whether a sign-in handed over with a link may be used (02, 14.3).

use multi_streams_types::state::BrowserContext;

const MAX_COOKIES: usize = 500;
/// In UTF-16 units, as the browser extension counts.
const MAX_TEXT: usize = 8192;
const MAX_NAME: usize = 40;

/// One bad value refuses all of it. The same rules as `multi_streams_store::browser_context_from` has for
/// one that arrives as JSON: anything that breaks them could put headers of its own in a request.
pub(crate) fn is_usable(context: &BrowserContext) -> bool {
    let length = |text: &str| text.encode_utf16().count();
    let is_text =
        |text: &str| length(text) <= MAX_TEXT && !text.contains(|c: char| c.is_ascii_control());
    let is_web = |link: &str| {
        ["http://", "https://"].iter().any(|scheme| {
            link.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        })
    };
    let BrowserContext {
        cookies,
        referer,
        user_agent,
        name,
    } = context;
    cookies.len() <= MAX_COOKIES
        && cookies.iter().all(|cookie| {
            let value = cookie.value.reveal();
            is_text(&cookie.name)
                && is_text(value)
                && is_text(&cookie.domain)
                && is_text(&cookie.path)
                && !cookie.name.contains(';')
                && !value.contains(';')
                && cookie.path.starts_with('/')
        })
        && referer.as_deref().is_none_or(|r| is_text(r) && is_web(r))
        && user_agent.as_deref().is_none_or(is_text)
        && (name.as_deref()).is_none_or(|name| is_text(name) && length(name) <= MAX_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::state::{BrowserCookie, Secret};

    #[test]
    fn one_bad_value_refuses_it_all() {
        let good = BrowserContext {
            cookies: vec![BrowserCookie {
                name: "session".into(),
                value: Secret::new("abc"),
                domain: ".example.com".into(),
                host_only: false,
                path: "/".into(),
                secure: true,
            }],
            referer: Some("HTTPS://example.com/page".into()),
            user_agent: Some("UA".into()),
            name: Some("Firefox".into()),
        };
        assert!(is_usable(&good));
        assert!(is_usable(&BrowserContext::default()));
        let bad: [fn(&mut BrowserContext); 9] = [
            |c| c.user_agent = Some("UA\r\nHost: evil".into()),
            |c| c.user_agent = Some("x".repeat(MAX_TEXT + 1)),
            |c| c.referer = Some("javascript:alert(1)".into()),
            |c| c.referer = Some("é".into()),
            |c| c.name = Some("x".repeat(MAX_NAME + 1)),
            |c| c.cookies = vec![c.cookies[0].clone(); MAX_COOKIES + 1],
            |c| c.cookies[0].value = Secret::new("a; b=c"),
            |c| c.cookies[0].name = "a;".into(),
            |c| c.cookies[0].path = "docs".into(),
        ];
        for (at, spoil) in bad.into_iter().enumerate() {
            let mut context = good.clone();
            spoil(&mut context);
            assert!(!is_usable(&context), "{at}");
        }
    }
}
