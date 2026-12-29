//! Checking a link: what it leads to, how long that is, and whether the server serves parts of it.

use std::sync::Arc;
use std::time::Duration;

use http::header::{CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_TYPE, HeaderValue, RANGE};
use http::{HeaderMap, StatusCode};
use multi_streams_net::Connector;
use multi_streams_types::engine::LinkRequest;
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::state::{BrowserContext, Probe, ProbeSource};
use tokio::time::Instant;
use url::Url;

use crate::HttpTimings;
use crate::client::{Client, Reach, SendError, parse};
use crate::filename::{file_name_from_response, packed_name};
use crate::headers::request_headers;
use crate::range::{content_length, content_range, is_empty_file};
use crate::version::{normalize_etag, text, validators};

const MAX_REDIRECTS: usize = 5;
/// The first bytes asked for. Not only one or two: some hosts answer a range that ends at byte 0 or
/// 1 with the whole file, though they serve every real part as asked.
const FIRST: &str = "bytes=0-1023";
const FIRST_BYTES: u64 = 1024;
const SECOND: &str = "bytes=1024-2047";
/// From when on nothing more is asked about the ETag of a link from the browser, which only waits a
/// few seconds for the answer. One that lacks this check still works, most often.
const BROWSER_WAITS: Duration = Duration::from_secs(4);

struct Head {
    status: StatusCode,
    headers: HeaderMap,
}

/// Asks for the first bytes and looks at the head of the answer only. Cheaper than the file, and
/// unlike a HEAD request it shows whether ranges really work.
async fn head(
    client: &mut Client,
    url: &Url,
    browser: Option<&BrowserContext>,
    range: Option<&'static str>,
    reach: &mut Reach,
    deadline: Instant,
) -> Result<(Head, Option<Result<Url, Error>>), Error> {
    let mut headers = request_headers(url, browser);
    if let Some(range) = range {
        headers.insert(RANGE, HeaderValue::from_static(range));
    }
    let answer = client.get(url, headers, *reach, deadline).await;
    let answer = answer.map_err(|error| match error {
        SendError::TimedOut => no_response(),
        SendError::NoRoute(error) | SendError::Connection(error) | SendError::Link(error)
            // The connector was given what was left of the time.
            if Instant::now() < deadline || !error.is_connection() =>
        {
            error
        }
        _ => no_response(),
    })?;
    reach.went_to(&answer);
    let location = answer.location(url);
    let head = Head {
        status: answer.status,
        headers: answer.headers.clone(),
    };
    // Its body goes with its connection.
    Ok((head, location))
}

/// Whether it may be the range that the server doesn't like.
fn refuses_ranges(answer: &Head) -> bool {
    match answer.status {
        StatusCode::RANGE_NOT_SATISFIABLE => !is_empty_file(&answer.headers),
        status => matches!(
            status,
            StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST | StatusCode::NOT_IMPLEMENTED
        ),
    }
}

fn no_response() -> Error {
    Error::new(
        ErrorKind::ConnectionTimedOut,
        "The server did not respond — check the link and try again",
    )
}

pub async fn probe(
    connector: Arc<dyn Connector>,
    timings: HttpTimings,
    link: LinkRequest,
) -> Result<Probe, Error> {
    let browser = link.browser.as_ref();
    let mut client = Client::new(connector, None, timings.probe);
    let began = Instant::now();
    // For all redirects together, so that a chain of slow ones can't stretch it.
    let deadline = began + timings.probe;
    let mut reach = Reach::new(browser.is_some());
    let mut url = parse(&link.url)?;
    let mut redirects = 0;
    let first = loop {
        let mut answer = head(
            &mut client,
            &url,
            browser,
            Some(FIRST),
            &mut reach,
            deadline,
        )
        .await?;
        if refuses_ranges(&answer.0) {
            // They may still serve the whole file.
            answer = head(&mut client, &url, browser, None, &mut reach, deadline).await?;
        }
        let (first, location) = answer;
        match location {
            Some(next) if first.status.is_redirection() => {
                if redirects == MAX_REDIRECTS {
                    return Err(Error::other("Too many redirects while checking the link"));
                }
                redirects += 1;
                url = next?;
            }
            _ => break first,
        }
    };

    let headers = &first.headers;
    let status = first.status;
    let empty = status == StatusCode::RANGE_NOT_SATISFIABLE && is_empty_file(headers);
    if !empty && !status.is_success() {
        return Err(Error::http_status(status.as_u16()));
    }
    let range = content_range(headers);
    let length = content_length(headers);
    // A server that serves parts has to answer with one, and with the one asked for. Some name the
    // end of the file there while sending only what was asked for: then the length says so.
    let supports_ranges = status == StatusCode::PARTIAL_CONTENT
        && range.is_some_and(|range| {
            range.start == 0 && (range.end < FIRST_BYTES || length == Some(FIRST_BYTES))
        });
    let total_bytes = if empty {
        Some(0)
    } else {
        let total = range.and_then(|range| range.total);
        // The length of a part says nothing about the file's.
        total.or(length.filter(|_| status == StatusCode::OK))
    };
    let mut validators = validators(headers);
    if supports_ranges
        && total_bytes.is_some_and(|total| total > 2 * FIRST_BYTES)
        && let Some(etag) = &validators.etag
    {
        let deadline = match browser {
            Some(_) => began + BROWSER_WAITS,
            None => Instant::now() + timings.probe,
        };
        if etag_is_per_range(&mut client, &url, browser, etag, reach, deadline).await {
            validators.etag = None;
        }
    }
    let disposition = headers.get(CONTENT_DISPOSITION);
    let name = file_name_from_response(disposition.map(HeaderValue::as_bytes), url.path());
    // Never asked for, but some send it so all the same.
    let encodings = headers.get_all(CONTENT_ENCODING).iter();
    let encodings: Vec<_> = encodings.filter_map(|value| value.to_str().ok()).collect();
    let name = packed_name(name, &encodings.join(","));
    Ok(Probe {
        requested_url: link.url,
        final_url: url.into(),
        supports_ranges,
        total_bytes,
        suggested_file_name: name.as_str().to_owned(),
        content_type: text(headers, CONTENT_TYPE),
        validators,
        source: ProbeSource::Http,
    })
}

/// Whether each range has an ETag of its own, so that none would ever match the first one's and
/// every part would be taken for a changed file. Asked again, the first range then keeps its label
/// while the next has another. Where servers share the load and label the same bytes differently,
/// the first changes too, and the ETag stays.
async fn etag_is_per_range(
    client: &mut Client,
    url: &Url,
    browser: Option<&BrowserContext>,
    first: &str,
    mut reach: Reach,
    deadline: Instant,
) -> bool {
    let mut etag_of = async |range| {
        let (head, _) = head(client, url, browser, Some(range), &mut reach, deadline)
            .await
            .ok()?;
        let etag = validators(&head.headers).etag;
        etag.filter(|_| head.status == StatusCode::PARTIAL_CONTENT)
    };
    let Some(again) = etag_of(FIRST).await else {
        return false;
    };
    if normalize_etag(&again) != normalize_etag(first) {
        return false;
    }
    let next = etag_of(SECOND).await;
    next.is_some_and(|next| normalize_etag(&next) != normalize_etag(first))
}
