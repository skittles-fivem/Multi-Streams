//! What the window sees: one numbered line of changes, and the state they add up to.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};

use multi_streams_types::engine::{
    Change, EngineEvent, EventSource, EventStream, Mirror, Snapshot,
};
use multi_streams_types::state::{Applied, Download, DownloadUpdate, FileBlock, Transfer};

/// How many changes a stream may be behind. One that nobody reads must not fill the memory: it
/// gets a snapshot in place of them all.
const MOST_WAITING: usize = 512;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shared by the engine, which alone changes it, and every [`EventStream`].
///
/// It keeps a copy of the state made from the very changes it sends. So a snapshot is always
/// exactly what a window that heard them all has.
#[derive(Default)]
pub(crate) struct Hub(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// Empty until what was saved has been read.
    shown: Mirror,
    streams: Vec<Weak<Mutex<Queue>>>,
    ended: bool,
}

#[derive(Default)]
struct Queue {
    events: VecDeque<EngineEvent>,
    is_behind: bool,
    ended: bool,
    waker: Option<Waker>,
}

impl Hub {
    /// The state is known: streams that were waiting begin.
    pub fn begin(&self, state: Snapshot) {
        let mut inner = lock(&self.0);
        inner.post(EngineEvent::Snapshot(Box::new(state)));
    }

    pub fn change(&self, change: Change) {
        lock(&self.0).change(change);
    }

    /// Sends what is new about a download: all of its blocks only the first time.
    pub fn show(&self, download: &Download) {
        let mut inner = lock(&self.0);
        let Some(state) = inner.shown.state() else {
            return;
        };
        let held = state.download(download.id());
        let transfer = match (held.map(|held| &held.transfer), &download.transfer) {
            (Some(Transfer::Http(held)), Transfer::Http(http))
                if held.blocks.len() == http.blocks.len() =>
            {
                let differs = |(now, held): &(&FileBlock, &FileBlock)| now != held;
                let mut changed = http.clone_without_blocks();
                let blocks = http.blocks.iter().zip(&held.blocks).filter(differs);
                changed.blocks = blocks.map(|(now, _)| now.clone()).collect();
                Transfer::Http(changed)
            }
            _ => download.transfer.clone(),
        };
        let update = DownloadUpdate {
            seq: held.map_or(0, |held| held.seq) + 1,
            info: download.info.clone(),
            total_blocks: download.transfer.block_count(),
            transfer,
        };
        inner.change(Change::Download(Box::new(update)));
    }

    /// Reads the state as last sent. Not for asking the hub anything else meanwhile.
    pub fn read<T>(&self, read: impl FnOnce(&Snapshot) -> T) -> Option<T> {
        lock(&self.0).shown.state().map(read)
    }

    pub fn end(&self) {
        let mut inner = lock(&self.0);
        inner.ended = true;
        for stream in inner.streams.drain(..).filter_map(|s| s.upgrade()) {
            let mut queue = lock(&stream);
            queue.ended = true;
            queue.wake();
        }
    }
}

trait WithoutBlocks {
    fn clone_without_blocks(&self) -> Self;
}

impl WithoutBlocks for multi_streams_types::state::HttpTransfer {
    fn clone_without_blocks(&self) -> Self {
        Self {
            details: self.details.clone(),
            streams: self.streams.clone(),
            blocks: Vec::new(),
        }
    }
}

impl Inner {
    fn change(&mut self, change: Change) {
        // Before the first snapshot nobody is told anything: it will say it all.
        let Some(state) = self.shown.state() else {
            return;
        };
        let number = state.number + 1;
        self.post(EngineEvent::Change { number, change });
    }

    fn post(&mut self, event: EngineEvent) {
        let applied = self.shown.apply(event.clone());
        debug_assert_eq!(applied, Applied::Yes, "{event:?}");
        self.streams.retain(|stream| {
            let Some(stream) = stream.upgrade() else {
                return false;
            };
            let mut queue = lock(&stream);
            if queue.events.len() >= MOST_WAITING {
                queue.events.clear();
                queue.is_behind = true;
            }
            if !queue.is_behind {
                queue.events.push_back(event.clone());
            }
            queue.wake();
            true
        });
    }
}

impl Queue {
    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

struct Listener {
    hub: Arc<Hub>,
    queue: Arc<Mutex<Queue>>,
}

pub(crate) fn listen(hub: &Arc<Hub>) -> EventStream {
    let mut inner = lock(&hub.0);
    let mut queue = Queue {
        ended: inner.ended,
        ..Queue::default()
    };
    if let Some(state) = inner.shown.state() {
        let snapshot = EngineEvent::Snapshot(Box::new(state.clone()));
        queue.events.push_back(snapshot);
    }
    let queue = Arc::new(Mutex::new(queue));
    inner.streams.push(Arc::downgrade(&queue));
    drop(inner);
    EventStream::new(Listener {
        hub: hub.clone(),
        queue,
    })
}

impl EventSource for Listener {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<EngineEvent>> {
        // The hub is locked first, as it does itself, so that no change falls in between.
        let inner = lock(&self.hub.0);
        let mut queue = lock(&self.queue);
        if queue.is_behind
            && let Some(state) = inner.shown.state()
        {
            queue.is_behind = false;
            return Poll::Ready(Some(EngineEvent::Snapshot(Box::new(state.clone()))));
        }
        match queue.events.pop_front() {
            Some(event) => Poll::Ready(Some(event)),
            None if queue.ended => Poll::Ready(None),
            None => {
                queue.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::fakes::download;
    use multi_streams_types::state::BlockStatus;

    fn changed_blocks(event: &EngineEvent) -> usize {
        let EngineEvent::Change {
            change: Change::Download(update),
            ..
        } = event
        else {
            panic!("{event:?}");
        };
        update.transfer.block_count()
    }

    #[test]
    fn a_stream_starts_with_a_snapshot_then_gets_only_what_changed() {
        let hub = Arc::new(Hub::default());
        let mut early = listen(&hub);
        assert_eq!(early.try_next(), None);
        hub.change(Change::Removed(download(9, 0).id()));
        hub.begin(Snapshot::default());

        let mut one = download(1, 5);
        hub.show(&one);
        let Transfer::Http(http) = &mut one.transfer else {
            panic!("not HTTP");
        };
        http.blocks[3].status = BlockStatus::Downloading;
        hub.show(&one);

        let mut mirror = Mirror::default();
        let events: Vec<_> = std::iter::from_fn(|| early.try_next()).collect();
        assert_eq!(events.len(), 3);
        assert_eq!(changed_blocks(&events[1]), 10);
        assert_eq!(changed_blocks(&events[2]), 1);
        for event in events {
            assert_eq!(mirror.apply(event), Applied::Yes);
        }
        let mut late = Mirror::default();
        assert_eq!(late.apply(listen(&hub).try_next().unwrap()), Applied::Yes);
        assert_eq!(late.state(), mirror.state());
        assert_eq!(late.state().unwrap().downloads[0].transfer, one.transfer);
    }

    #[test]
    fn a_stream_nobody_reads_is_given_a_snapshot_instead_of_a_long_line() {
        let hub = Arc::new(Hub::default());
        hub.begin(Snapshot::default());
        let mut slow = listen(&hub);
        for n in 0..3 * MOST_WAITING as u64 {
            hub.change(Change::Usage([("Wi-Fi".into(), n)].into()));
        }
        let mut mirror = Mirror::default();
        let mut events = 0;
        while let Some(event) = slow.try_next() {
            assert_eq!(mirror.apply(event), Applied::Yes);
            events += 1;
        }
        assert!(events <= MOST_WAITING, "{events}");
        assert_eq!(hub.read(|state| state.clone()).as_ref(), mirror.state());
    }

    #[test]
    fn the_end_comes_after_everything_that_was_sent() {
        let hub = Arc::new(Hub::default());
        hub.begin(Snapshot::default());
        let mut stream = listen(&hub);
        hub.change(Change::Links(vec![]));
        hub.end();
        let mut cx = Context::from_waker(Waker::noop());
        let mut next = || {
            let next = std::pin::pin!(stream.next());
            next.poll(&mut cx)
        };
        assert!(matches!(next(), Poll::Ready(Some(_))));
        assert!(matches!(next(), Poll::Ready(Some(_))));
        assert_eq!(next(), Poll::Ready(None));
        assert_eq!(
            listen(&hub).try_next(),
            Some(
                hub.read(|s| EngineEvent::Snapshot(Box::new(s.clone())))
                    .unwrap()
            )
        );
    }
}
