//! A stream's requests for parts of the file, and the checks that they get what they asked for.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant as StdInstant, SystemTime};

use bytes::Bytes;
use http::header::{HeaderValue, RANGE};
use http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Incoming};
use multi_streams_net::{Connector, Limits};
use multi_streams_transfer::session::{
    Abilities, ReadEnd, Reads, Sample, Session, SessionError, Sessions, SharedEnd, Sink, Verdict,
};
use multi_streams_transfer::timings::TransferTimings;
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{BrowserContext, FileValidators};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::client::{Answer, Client, Reach, SendError, broken, parse, read_all, stalled};
use crate::headers::request_headers;
use crate::range::{content_length, content_range, retry_after};
use crate::version::{Check, Version, changed, compare, is_labelled, validators};

const MAX_REDIRECTS: usize = 5;
/// How often a sample is asked for until a server with the label in question answers.
const SAMPLE_TRIES: usize = 4;
/// A server may answer with less than it was asked for. With less than this at a time, going on at
/// once would mean a flood of requests.
const SMALLEST_PART: u64 = 16 * 1024;
/// The longest wait for a limit before asking it again.
const LIMIT_LOOK: Duration = Duration::from_secs(1);

/// What all streams of a download have in common. The engine's thread changes the link, the workers
/// what they find out about the versions; none holds the lock for longer than that.
pub struct Source {
    pub connector: Arc<dyn Connector>,
    pub limits: Arc<dyn Limits>,
    pub timings: TransferTimings,
    state: Mutex<SourceState>,
}

struct SourceState {
    link: Link,
    /// The current link has served something.
    served: bool,
    total_bytes: Option<u64>,
    /// What the download began with, and the labels whose bytes turned out the same since.
    accepted: Vec<FileValidators>,
    /// This run goes on from bytes of an earlier one, and nothing has shown yet that the server
    /// still has the same file. Only its label or its bytes can.
    unproven: bool,
    /// The user insisted on the current link, so what is on the disk may well be of another file.
    insisted: bool,
    /// The size the last answer gave, if it was a wrong one.
    other_size: Option<u64>,
}

#[derive(Clone)]
pub struct Link {
    /// Counts up with every new link.
    pub number: u64,
    pub url: String,
    pub browser: Option<BrowserContext>,
}

impl Source {
    pub fn new(
        connector: Arc<dyn Connector>,
        limits: Arc<dyn Limits>,
        timings: TransferTimings,
        url: String,
        browser: Option<BrowserContext>,
        began_with: FileValidators,
    ) -> Self {
        Self {
            connector,
            limits,
            timings,
            state: Mutex::new(SourceState {
                link: Link {
                    number: 0,
                    url,
                    browser,
                },
                served: false,
                total_bytes: None,
                accepted: vec![began_with],
                unproven: false,
                insisted: false,
                other_size: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SourceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn link(&self) -> Link {
        self.lock().link.clone()
    }

    /// `only`: the labels accepted so far no longer count, but this one.
    pub fn set_link(
        &self,
        url: String,
        browser: Option<BrowserContext>,
        only: Option<FileValidators>,
    ) {
        let mut state = self.lock();
        state.link = Link {
            number: state.link.number + 1,
            url,
            browser,
        };
        state.served = false;
        state.other_size = None;
        if let Some(only) = only {
            state.accepted = vec![only];
            state.insisted = true;
        }
    }

    /// Whether the current link has served something.
    pub fn has_served(&self) -> bool {
        self.lock().served
    }

    fn served(&self, link: u64) {
        let mut state = self.lock();
        state.served |= state.link.number == link;
    }

    pub fn set_total(&self, total_bytes: Option<u64>) {
        self.lock().total_bytes = total_bytes;
    }

    /// A run begins. `has_data`: with parts of the file on the disk already.
    pub fn begin(&self, has_data: bool) {
        let mut state = self.lock();
        state.insisted &= has_data;
        state.unproven = has_data && !state.insisted;
        state.other_size = None;
    }

    fn check(&self, seen: &Version) -> Check {
        let state = self.lock();
        compare(&state.accepted, state.total_bytes, seen)
    }

    /// Whether an answer with all of a file says that it is this one: by its size, or else by its
    /// label. One that says nothing at all is most often a web page: too many connections, a link
    /// that has run out, a login.
    fn is_this_file(&self, seen: &Version) -> bool {
        let state = self.lock();
        match (state.total_bytes, seen.total_bytes) {
            (Some(own), Some(total)) => own == total,
            _ => is_labelled(&state.accepted, &seen.validators),
        }
    }

    /// Whether the last answer gave this wrong size too. One alone may be of anything, and must not
    /// be able to end a download.
    fn is_size_confirmed(&self, size: Option<u64>) -> bool {
        let last = std::mem::replace(&mut self.lock().other_size, size);
        size.is_some() && last == size
    }

    /// Whether an answer with this label can be of a file that was replaced since the last run, as
    /// far as anybody has looked.
    fn is_unproven(&self, label: &FileValidators) -> bool {
        let state = self.lock();
        state.unproven && !is_labelled(&state.accepted, label)
    }

    fn accept(&self, label: FileValidators) {
        let mut state = self.lock();
        state.accepted.push(label);
        state.unproven = false;
    }
}

/// Opens a download's sessions.
pub struct HttpSessions(pub Arc<Source>);

impl Sessions for HttpSessions {
    fn abilities(&self) -> Abilities {
        Abilities { hedges: true }
    }

    /// Connects only with the first request, as only that knows the link.
    fn open<'a>(
        &'a self,
        network: &'a NetworkId,
        reads: Reads,
        _deadline: StdInstant,
    ) -> BoxFuture<'a, Result<Box<dyn Session>, SessionError>> {
        let session = HttpSession::new(self.0.clone(), network.clone(), reads);
        Box::pin(std::future::ready(
            Ok(Box::new(session) as Box<dyn Session>),
        ))
    }
}

/// The version a response says it is from.
fn version_of(status: StatusCode, headers: &HeaderMap) -> Version {
    let total = content_range(headers).and_then(|range| range.total);
    // The length of a part says nothing about the file's.
    let length = content_length(headers).filter(|_| status == StatusCode::OK);
    Version {
        validators: validators(headers),
        total_bytes: total.or(length),
    }
}

pub struct HttpSession {
    source: Arc<Source>,
    network: NetworkId,
    client: Client,
    reads: Reads,
    /// The label that [`SessionError::Doubtful`] was about.
    doubt: Option<FileValidators>,
}

impl HttpSession {
    pub fn new(source: Arc<Source>, network: NetworkId, reads: Reads) -> Self {
        let client = Client::new(
            source.connector.clone(),
            Some(network.clone()),
            source.timings.connect,
        );
        Self {
            source,
            network,
            client,
            reads,
            doubt: None,
        }
    }

    /// Asks for a range, over redirects, and takes whatever answer there is at their end.
    async fn ask(&mut self, link: &Link, range: Option<&str>) -> Result<Answer, SessionError> {
        let mut url = parse(&link.url).map_err(SessionError::WrongAnswer)?;
        let mut redirects = 0;
        let mut reach = Reach::new(link.browser.is_some());
        loop {
            let mut headers = request_headers(&url, link.browser.as_ref());
            if let Some(range) = range.and_then(|range| HeaderValue::from_str(range).ok()) {
                headers.insert(RANGE, range);
            }
            // Connecting included. That has a shorter time of its own, so that a network which
            // can't get through is found out before a slow server would be.
            let deadline = Instant::now() + self.source.timings.stall;
            let answer = self.client.get(&url, headers, reach, deadline).await;
            let answer = answer.map_err(|error| match error {
                SendError::NoRoute(error) => SessionError::NoRoute(error),
                SendError::Connection(error) => SessionError::Connection(error),
                SendError::TimedOut => SessionError::Connection(stalled()),
                SendError::Link(error) => SessionError::WrongAnswer(error),
            })?;
            if !answer.status.is_redirection() {
                return Ok(answer);
            }
            let next = answer.location(&url).filter(|_| redirects < MAX_REDIRECTS);
            let Some(next) = next else {
                return Err(SessionError::WrongAnswer(Error::other(
                    "Too many redirects for range request",
                )));
            };
            reach.went_to(&answer);
            url = next.map_err(SessionError::WrongAnswer)?;
            redirects += 1;
            let came = self.client.skip(answer, deadline).await;
            self.book(came).await;
        }
    }

    /// Counts bytes that came in but aren't handed on, and waits as the limits say. Those that are
    /// handed on are the sink's to count.
    async fn book(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let limits = &self.source.limits;
        let mut wait = limits.take(&self.network, bytes);
        while wait > Duration::ZERO {
            sleep(wait.min(LIMIT_LOOK)).await;
            wait = limits.take(&self.network, 0);
        }
    }

    /// Everything that must be right before a byte is taken. `end` is the first byte not asked for.
    fn check(
        &mut self,
        answer: &Answer,
        link: &Link,
        from: u64,
        end: Option<u64>,
    ) -> Result<(), SessionError> {
        let status = answer.status;
        // The whole file is only right for one asked from its start: anywhere else its bytes would
        // land in the wrong place.
        if status != StatusCode::PARTIAL_CONTENT && !(status == StatusCode::OK && from == 0) {
            return Err(refused(status.as_u16(), &answer.headers, link));
        }
        // Each part is fetched by itself, so a file replaced meanwhile would be put together from
        // two versions, and still have the right length.
        let seen = version_of(status, &answer.headers);
        if status == StatusCode::OK
            && self.reads == Reads::Parts
            && !self.source.is_this_file(&seen)
        {
            return Err(SessionError::WrongAnswer(Error::other(
                "Server sent something else in place of the start of the file",
            )));
        }
        match self.source.check(&seen) {
            Check::Same => {
                self.source.is_size_confirmed(None);
            }
            Check::Size(detail) => {
                let error = changed(&detail);
                return Err(if self.source.is_size_confirmed(seen.total_bytes) {
                    SessionError::Changed(error)
                } else {
                    SessionError::WrongAnswer(error)
                });
            }
            Check::Validators(detail) => {
                self.doubt = Some(seen.validators);
                return Err(SessionError::Doubtful(changed(&detail)));
            }
        }
        if self.source.is_unproven(&seen.validators) {
            self.doubt = Some(seen.validators);
            return Err(SessionError::Doubtful(changed(
                "its contents are different",
            )));
        }
        if status == StatusCode::OK {
            return Ok(());
        }
        let wrong = |text: String| Err(SessionError::WrongAnswer(Error::other(text)));
        let Some(served) = content_range(&answer.headers) else {
            return wrong("Server sent a 206 without a usable Content-Range header".to_owned());
        };
        if served.start != from {
            let got = served.start;
            return wrong(format!(
                "Server returned the wrong range: asked for byte {from}, got {got}"
            ));
        }
        if let Some(end) = end
            && served.end >= end
            // Some name the end of the file while sending only what was asked for.
            && content_length(&answer.headers) != Some(end - from)
        {
            let (got, asked) = (served.end, end - 1);
            return wrong(format!(
                "Server returned more than the requested range: through byte {got}, asked through {asked}"
            ));
        }
        Ok(())
    }

    async fn read_part(
        &mut self,
        mut from: u64,
        end: &SharedEnd,
        to: &mut dyn Sink,
    ) -> Result<ReadEnd, SessionError> {
        loop {
            let (how, up_to) = self.read_answer(from, end, to).await?;
            match up_to {
                Some(up_to) if up_to < end.get() => from = up_to,
                _ => return Ok(how),
            }
        }
    }

    /// Reads what one request brings. If the server has said that this is less than was asked for, it
    /// also gives where to go on.
    async fn read_answer(
        &mut self,
        from: u64,
        end: &SharedEnd,
        to: &mut dyn Sink,
    ) -> Result<(ReadEnd, Option<u64>), SessionError> {
        let link = self.source.link();
        let asked = Some(end.get()).filter(|end| *end != u64::MAX);
        if asked.is_some_and(|asked| asked <= from) {
            return Ok((ReadEnd::Reusable, None));
        }
        let range = match asked {
            // Some servers refuse any range, and an empty file has no byte 0 to begin at.
            _ if self.reads == Reads::Whole && from == 0 => None,
            Some(end) => Some(format!("bytes={from}-{}", end - 1)),
            None => Some(format!("bytes={from}-")),
        };
        let answer = self.ask(&link, range.as_deref()).await?;
        self.check(&answer, &link, from, asked)?;
        let up_to = asked.and_then(|asked| shorter_part(&answer, from, asked));
        let (body, used) = answer.into_parts();
        let result = read_body(body, from, up_to.or(asked), end, to, self.source.timings).await;
        if let Ok(how) = result {
            self.source.served(link.number);
            if how == ReadEnd::Reusable {
                self.client.keep(used);
            }
        }
        result.map(|how| (how, up_to))
    }

    /// Whether nothing about that label is in doubt, or not any more.
    fn is_settled(&self, label: &FileValidators) -> bool {
        let seen = Version {
            validators: label.clone(),
            total_bytes: None,
        };
        self.source.check(&seen) == Check::Same && !self.source.is_unproven(label)
    }

    /// Whether the server still has these bytes. `label`: only an answer that bears it counts, and
    /// if another stream settles it first, that will do.
    ///
    /// Samples can't prove it. The more places they are from, the less is missed.
    pub async fn compare_samples(
        &mut self,
        samples: &[Sample],
        label: Option<&FileValidators>,
    ) -> Result<Verdict, Error> {
        let link = self.source.link();
        let mut compared = false;
        for sample in samples {
            if label.is_some_and(|label| self.is_settled(label)) {
                return Ok(Verdict::Same);
            }
            for _ in 0..SAMPLE_TRIES {
                let (data, seen) = self
                    .fetch(&link, sample)
                    .await
                    .map_err(SessionError::into_error)?;
                if let Some(label) = label
                    && compare(std::slice::from_ref(label), None, &seen) != Check::Same
                {
                    // From another server. It proves nothing.
                    continue;
                }
                if matches!(self.source.check(&seen), Check::Size(_)) || data != sample.data {
                    return Ok(Verdict::Different);
                }
                compared = true;
                break;
            }
        }
        Ok(if compared {
            Verdict::Same
        } else {
            Verdict::Unknown
        })
    }

    async fn fetch(
        &mut self,
        link: &Link,
        sample: &Sample,
    ) -> Result<(Vec<u8>, Version), SessionError> {
        let size = sample.data.len();
        let last = sample.offset + size as u64 - 1;
        let range = format!("bytes={}-{last}", sample.offset);
        let answer = self.ask(link, Some(&range)).await?;
        let status = answer.status;
        let served = content_range(&answer.headers);
        if status != StatusCode::PARTIAL_CONTENT
            || served.is_none_or(|served| served.start != sample.offset)
        {
            return Err(SessionError::WrongAnswer(Error::other(format!(
                "Unexpected response to a sample request (status {status})",
                status = status.as_u16()
            ))));
        }
        let seen = version_of(status, &answer.headers);
        let (body, used) = answer.into_parts();
        let deadline = Instant::now() + self.source.timings.stall;
        let mut came = 0;
        // One byte more than there may be, so that a longer answer isn't taken for the same.
        let read = timeout_at(deadline, read_all(body, size + 1, &mut came)).await;
        self.book(came).await;
        match read {
            Ok(Some(data)) if data.len() >= size => {
                self.client.keep(used);
                Ok((data, seen))
            }
            Ok(_) => Err(SessionError::WrongAnswer(Error::other(
                "Unexpected response to a sample request",
            ))),
            Err(_) => Err(SessionError::Connection(stalled())),
        }
    }
}

/// Where the part ends that is in an answer, if that is before what was asked for and the answer
/// leaves no doubt about it (RFC 9110, 15.3.7).
fn shorter_part(answer: &Answer, from: u64, asked: u64) -> Option<u64> {
    if answer.status != StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let up_to = content_range(&answer.headers)?.end.checked_add(1)?;
    let size = up_to.checked_sub(from)?;
    let is_clear = content_length(&answer.headers) == Some(size);
    (is_clear && up_to < asked && size >= SMALLEST_PART).then_some(up_to)
}

fn refused(status: u16, headers: &HeaderMap, link: &Link) -> SessionError {
    let error = Error::range_status(status);
    let retry_after = retry_after(headers, SystemTime::now());
    match status {
        401 | 403 | 410 => SessionError::LinkRefused {
            error,
            link: link.number,
            crowded: status == 403,
        },
        429 | 503 => SessionError::Refused { error, retry_after },
        408 | 500 | 502 | 504 => SessionError::Busy { error, retry_after },
        _ => SessionError::WrongAnswer(error),
    }
}

async fn read_body(
    mut body: Incoming,
    from: u64,
    asked: Option<u64>,
    end: &SharedEnd,
    to: &mut dyn Sink,
    timings: TransferTimings,
) -> Result<ReadEnd, SessionError> {
    let mut position = from;
    to.ready().await;
    loop {
        let whole = asked == Some(position);
        if whole && body.is_end_stream() {
            return Ok(ReadEnd::Reusable);
        }
        if !whole && position >= end.get() {
            // The rest is another stream's now. It is still on its way over this connection, so
            // that can carry nothing else.
            return Ok(ReadEnd::Spent);
        }
        let frame = match timeout(timings.stall, body.frame()).await {
            Ok(frame) => frame,
            // All of it is there.
            Err(_) if whole => return Ok(ReadEnd::Spent),
            Err(_) => return Err(SessionError::Connection(stalled())),
        };
        let data = match frame {
            Some(Ok(frame)) => frame.into_data().unwrap_or_default(),
            Some(Err(_)) if whole => return Ok(ReadEnd::Spent),
            Some(Err(error)) => return Err(SessionError::Connection(broken(&error))),
            None => {
                return match asked {
                    Some(asked) if position < asked => {
                        let (got, wanted) = (position - from, asked - from);
                        Err(SessionError::WrongAnswer(Error::other(format!(
                            "Server returned {got} bytes for a {wanted}-byte range"
                        ))))
                    }
                    _ => Ok(ReadEnd::Reusable),
                };
            }
        };
        if data.is_empty() {
            continue;
        }
        let left = asked.map_or(u64::MAX, |asked| asked - position);
        let fits = usize::try_from(left).unwrap_or(usize::MAX).min(data.len());
        let too_long = fits < data.len();
        let part: Bytes = data.slice(..fits);
        position += part.len() as u64;
        if !part.is_empty() {
            to.take(part).await?;
        }
        if too_long {
            if position > end.get() {
                return Ok(ReadEnd::Spent);
            }
            return Err(SessionError::WrongAnswer(Error::other(
                "Server sent more data than the requested range",
            )));
        }
    }
}

impl Session for HttpSession {
    fn read<'a>(
        &'a mut self,
        from: u64,
        end: &'a SharedEnd,
        to: &'a mut dyn Sink,
    ) -> BoxFuture<'a, Result<ReadEnd, SessionError>> {
        Box::pin(self.read_part(from, end, to))
    }

    fn compare<'a>(&'a mut self, samples: &'a [Sample]) -> BoxFuture<'a, Verdict> {
        Box::pin(async move {
            let Some(label) = self.doubt.take() else {
                return Verdict::Unknown;
            };
            if self.is_settled(&label) {
                // Another stream has settled it meanwhile.
                return Verdict::Same;
            }
            let verdict = self.compare_samples(samples, Some(&label)).await;
            let verdict = verdict.unwrap_or(Verdict::Unknown);
            if verdict == Verdict::Same {
                self.source.accept(label);
            }
            verdict
        })
    }
}
