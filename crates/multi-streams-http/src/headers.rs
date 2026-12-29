//! What a request says of itself: who is asking, and the sign-in the link came with.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::header::{
    ACCEPT_ENCODING, AUTHORIZATION, COOKIE, HOST, HeaderMap, HeaderValue, REFERER, USER_AGENT,
};
use multi_streams_types::state::{BrowserContext, BrowserCookie};
use percent_encoding::percent_decode_str;
use url::{Host, Url};

const OWN_USER_AGENT: &str = "MultiStreams/1.0";

/// The headers for one request, but for its range.
///
/// Made anew for every redirect, so that a site's cookie never reaches the next host, while one set
/// for a whole domain still follows a hop within it. A link's password goes only to its own host,
/// as a redirect elsewhere has none in it.
pub fn request_headers(url: &Url, browser: Option<&BrowserContext>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    // A value that can't be sent is left out. None of them can add a header of its own.
    let mut add = |name, value: &str, secret| {
        if let Ok(mut value) = HeaderValue::from_bytes(value.as_bytes()) {
            value.set_sensitive(secret);
            headers.insert(name, value);
        }
    };
    add(HOST, &host(url), false);
    // Without it a server may pack the file on its way, and what is saved would be something else.
    add(ACCEPT_ENCODING, "identity", false);
    let agent = browser.and_then(|browser| browser.user_agent.as_deref());
    add(USER_AGENT, agent.unwrap_or(OWN_USER_AGENT), false);
    if let Some(token) = basic(url) {
        add(AUTHORIZATION, &token, true);
    }
    if let Some(browser) = browser {
        let referer = browser.referer.as_deref();
        if let Some(referer) = referer.and_then(|referer| referer_for(referer, url)) {
            add(REFERER, &referer, true);
        }
        let cookies = cookies(url, &browser.cookies);
        if !cookies.is_empty() {
            add(COOKIE, &cookies, true);
        }
    }
    headers
}

/// Whether a request for this link would bring any of the browser's cookies.
pub fn is_signed_in(link: &str, browser: &BrowserContext) -> bool {
    Url::parse(link).is_ok_and(|url| !cookies(&url, &browser.cookies).is_empty())
}

/// The page a link was on, as far as a host may know it. Its own site is told all of it. Others
/// only learn which site it was, which is what they check, as a page's address can hold what is
/// nobody else's business. Nobody learns anything without encryption if the page had it. That is
/// what browsers do unless a page asks for something else.
fn referer_for(referer: &str, url: &Url) -> Option<String> {
    let page = Url::parse(referer).ok()?;
    if page.scheme() == "https" && url.scheme() != "https" {
        return None;
    }
    if url.origin() == page.origin() {
        return Some(referer.to_owned());
    }
    Some(format!("{}/", page.origin().ascii_serialization()))
}

/// The port only if it isn't the scheme's own.
fn host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

/// For a link with a name or password in it, which it holds escaped.
fn basic(url: &Url) -> Option<String> {
    let (name, password) = (url.username(), url.password().unwrap_or_default());
    if name.is_empty() && password.is_empty() {
        return None;
    }
    let mut token: Vec<u8> = percent_decode_str(name).collect();
    token.push(b':');
    token.extend(percent_decode_str(password));
    Some(format!("Basic {}", STANDARD.encode(token)))
}

/// RFC 6265, 5.4.
fn cookies(url: &Url, cookies: &[BrowserCookie]) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let is_name = matches!(url.host(), Some(Host::Domain(_)));
    let goes_there = |cookie: &&BrowserCookie| {
        let domain = cookie.domain.strip_prefix('.').unwrap_or(&cookie.domain);
        let domain = domain.to_ascii_lowercase();
        let within = !cookie.host_only
            && is_name
            && host
                .strip_suffix(&domain)
                .is_some_and(|front| front.ends_with('.'));
        (host == domain || within)
            && covers(&cookie.path, url.path())
            && (!cookie.secure || url.scheme() == "https")
    };
    let mut fitting: Vec<_> = cookies.iter().filter(goes_there).collect();
    fitting.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
    let texts: Vec<_> = fitting
        .into_iter()
        .map(|cookie| match cookie.name.as_str() {
            "" => cookie.value.reveal().to_owned(),
            name => format!("{name}={}", cookie.value.reveal()),
        })
        .collect();
    texts.join("; ")
}

fn covers(cookie: &str, path: &str) -> bool {
    path.strip_prefix(cookie)
        .is_some_and(|rest| rest.is_empty() || cookie.ends_with('/') || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::state::Secret;

    fn cookie(name: &str, domain: &str, path: &str) -> BrowserCookie {
        BrowserCookie {
            name: name.into(),
            value: Secret::new(format!("{name}!")),
            domain: domain.into(),
            host_only: false,
            path: path.into(),
            secure: false,
        }
    }

    fn browser(cookies: Vec<BrowserCookie>) -> BrowserContext {
        BrowserContext {
            cookies,
            referer: Some("https://site.test/page".into()),
            user_agent: Some("Browser/9".into()),
            name: None,
        }
    }

    fn header(url: &str, browser: Option<&BrowserContext>, name: http::HeaderName) -> String {
        let headers = request_headers(&Url::parse(url).unwrap(), browser);
        headers
            .get(name)
            .map_or(String::new(), |value| value.to_str().unwrap().to_owned())
    }

    fn sent(url: &str, cookies: Vec<BrowserCookie>) -> String {
        header(url, Some(&browser(cookies)), COOKIE)
    }

    #[test]
    fn a_request_says_who_asks() {
        assert_eq!(
            header("http://a.test/f", None, USER_AGENT),
            "MultiStreams/1.0"
        );
        assert_eq!(header("http://a.test/f", None, REFERER), "");
        let browser = browser(vec![]);
        let of = |name| header("https://site.test/f", Some(&browser), name);
        assert_eq!(of(USER_AGENT), "Browser/9");
        assert_eq!(of(REFERER), "https://site.test/page");
        assert_eq!(of(COOKIE), "");
    }

    #[test]
    fn only_a_pages_own_site_learns_its_whole_address() {
        let to = |referer: &str, url: &str| {
            let browser = BrowserContext {
                referer: Some(referer.into()),
                ..browser(vec![])
            };
            header(url, Some(&browser), REFERER)
        };
        let page = "https://site.test/inbox?user=me";
        assert_eq!(to(page, "https://site.test/f"), page);
        assert_eq!(to(page, "https://cdn.test/f"), "https://site.test/");
        assert_eq!(to(page, "https://site.test:81/f"), "https://site.test/");
        assert_eq!(to(page, "http://site.test/f"), "");
        assert_eq!(to(page, "http://cdn.test/f"), "");
        let plain = "http://site.test:8080/inbox?user=me";
        assert_eq!(to(plain, "http://site.test:8080/f"), plain);
        assert_eq!(to(plain, "https://b.test/g"), "http://site.test:8080/");
    }

    #[test]
    fn the_host_is_named_with_a_port_only_if_it_is_unusual() {
        assert_eq!(header("https://a.test:443/f", None, HOST), "a.test");
        assert_eq!(header("http://a.test:8080/f", None, HOST), "a.test:8080");
        assert_eq!(header("http://[::1]:81/f", None, HOST), "[::1]:81");
    }

    #[test]
    fn a_links_own_name_and_password_are_sent_unescaped() {
        let sent = header("http://us%40er:p%3A%C3%A9@a.test/f", None, AUTHORIZATION);
        assert_eq!(sent, format!("Basic {}", STANDARD.encode("us@er:p:\u{e9}")));
        assert_eq!(header("http://a.test/f", None, AUTHORIZATION), "");
        let sent = header("http://:only@a.test/f", None, AUTHORIZATION);
        assert_eq!(sent, format!("Basic {}", STANDARD.encode(":only")));
    }

    #[test]
    fn a_cookie_goes_only_to_the_hosts_it_is_for() {
        let own = BrowserCookie {
            host_only: true,
            ..cookie("own", "site.test", "/")
        };
        let all = || vec![own.clone(), cookie("all", ".Site.test", "/")];
        assert_eq!(sent("http://site.test/", all()), "own=own!; all=all!");
        assert_eq!(sent("http://cdn.site.test/", all()), "all=all!");
        assert_eq!(sent("http://notsite.test/", all()), "");
        assert_eq!(sent("http://site.test.evil.test/", all()), "");
        // An address has no subdomains.
        assert_eq!(
            sent("http://10.0.0.1/", vec![cookie("a", "0.0.1", "/")]),
            ""
        );
    }

    #[test]
    fn a_cookie_goes_only_to_the_paths_it_is_for_the_closest_first() {
        let all = || {
            vec![
                cookie("root", "a.test", "/"),
                cookie("dir", "a.test", "/files"),
                cookie("slash", "a.test", "/files/"),
            ]
        };
        let to = |path: &str| sent(&format!("http://a.test{path}"), all());
        assert_eq!(to("/files/x"), "slash=slash!; dir=dir!; root=root!");
        assert_eq!(to("/files"), "dir=dir!; root=root!");
        assert_eq!(to("/filesystem"), "root=root!");
    }

    #[test]
    fn only_a_link_that_gets_a_cookie_is_signed_in() {
        let own = browser(vec![cookie("own", "site.test", "/")]);
        assert!(is_signed_in("https://site.test/a", &own));
        assert!(!is_signed_in("https://cdn.test/a", &own));
        assert!(!is_signed_in("https://site.test/a", &browser(vec![])));
        assert!(!is_signed_in("nonsense", &own));
    }

    #[test]
    fn a_secure_cookie_goes_only_over_tls() {
        let secure = || BrowserCookie {
            secure: true,
            ..cookie("s", "a.test", "/")
        };
        assert_eq!(sent("http://a.test/", vec![secure()]), "");
        assert_eq!(sent("https://a.test/", vec![secure()]), "s=s!");
    }

    #[test]
    fn a_cookie_without_a_name_is_sent_as_its_value_alone() {
        let nameless = BrowserCookie {
            name: String::new(),
            value: Secret::new("v"),
            ..cookie("", "a.test", "/")
        };
        assert_eq!(sent("http://a.test/", vec![nameless]), "v");
    }

    #[test]
    fn a_line_break_never_starts_a_header_of_its_own() {
        let bad = BrowserCookie {
            value: Secret::new("v\r\nX-Evil: 1"),
            ..cookie("c", "a.test", "/")
        };
        let headers = request_headers(
            &Url::parse("http://a.test/").unwrap(),
            Some(&browser(vec![bad])),
        );
        assert!(headers.get(COOKIE).is_none());
        assert!(headers.get("x-evil").is_none());
    }

    #[test]
    fn secrets_are_marked_so_that_no_log_shows_them() {
        let headers = request_headers(
            &Url::parse("http://u:p@a.test/").unwrap(),
            Some(&browser(vec![cookie("c", "a.test", "/")])),
        );
        let shown = format!("{headers:?}");
        assert!(!shown.contains("c!") && !shown.contains("Basic"), "{shown}");
    }
}
