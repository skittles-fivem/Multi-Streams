//! Links by their tokens: being looked at, found good until the browser says that its own copy is
//! gone, and then for a while the word that the app has them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};

/// More than a browser would ever have on their way at once.
const MOST: usize = 256;

/// Whether the app keeps a link it was given. `None` until it knows.
pub(crate) type Outcome = watch::Receiver<Option<bool>>;

enum Slot<T> {
    Looking,
    Found(T),
    /// Why the browser should keep it.
    Refused(String),
    Taken(Outcome),
}

/// The first confirm gets the link, and any after it what became of it: the extension asks again if
/// it missed the answer.
pub(crate) enum Confirmed<T> {
    Now(T, watch::Sender<Option<bool>>),
    Before(Outcome),
}

pub(crate) struct Tokens<T> {
    held: Arc<Mutex<HashMap<String, Slot<T>>>>,
    /// Something was looked at.
    settled: Notify,
    good_for: Duration,
    remembered: Duration,
}

fn lock<T>(held: &Mutex<HashMap<String, Slot<T>>>) -> MutexGuard<'_, HashMap<String, Slot<T>>> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T: Send + 'static> Tokens<T> {
    pub fn new(good_for: Duration, remembered: Duration) -> Self {
        Self {
            held: Arc::default(),
            settled: Notify::new(),
            good_for,
            remembered,
        }
    }

    /// For a link that is about to be looked at. `None` if there are too many, or Windows has no
    /// random numbers.
    pub fn reserve(&self) -> Option<String> {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).ok()?;
        let token = bytes.iter().fold(String::new(), |mut token, byte| {
            let _ = write!(token, "{byte:02x}");
            token
        });
        let mut held = lock(&self.held);
        // What was taken holds nothing.
        let open = held.values().filter(|slot| !matches!(slot, Slot::Taken(_)));
        if open.count() >= MOST {
            return None;
        }
        held.insert(token.clone(), Slot::Looking);
        Some(token)
    }

    /// What came of looking at it.
    pub fn settle(&self, token: &str, found: Result<T, String>) {
        let slot = match found {
            Ok(link) => Slot::Found(link),
            Err(why) => Slot::Refused(why),
        };
        lock(&self.held).insert(token.to_owned(), slot);
        self.settled.notify_waiters();
        // It goes by itself, not when somebody next looks: there is a sign-in in it.
        self.forget(token, self.good_for, |slot| !matches!(slot, Slot::Taken(_)));
    }

    /// Drops a token after that long, if it is still in such a state.
    fn forget(&self, token: &str, after: Duration, is_over: fn(&Slot<T>) -> bool) {
        let (token, held) = (token.to_owned(), Arc::downgrade(&self.held));
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let Some(held) = held.upgrade() else {
                return;
            };
            let mut held = lock(&held);
            if held.get(&token).is_some_and(is_over) {
                held.remove(&token);
            }
        });
    }

    /// Those of `tokens` that were looked at, each with why it was refused if it was. One nobody
    /// knows any more is refused too. Waits for the first of them, but not for longer than `wait`.
    pub async fn answers(
        &self,
        tokens: Vec<String>,
        wait: Duration,
    ) -> Vec<(String, Option<String>)> {
        let looking = async {
            loop {
                let settled = self.settled.notified();
                tokio::pin!(settled);
                // From here on none is missed.
                settled.as_mut().enable();
                let answers = self.settled_of(&tokens);
                if !answers.is_empty() {
                    return answers;
                }
                settled.await;
            }
        };
        tokio::time::timeout(wait, looking)
            .await
            .unwrap_or_default()
    }

    fn settled_of(&self, tokens: &[String]) -> Vec<(String, Option<String>)> {
        let held = lock(&self.held);
        let answer = |token: &String| {
            let refused = match held.get(token) {
                Some(Slot::Looking) => return None,
                Some(Slot::Found(_) | Slot::Taken(_)) => None,
                Some(Slot::Refused(why)) => Some(why.clone()),
                None => Some("Multi Streams no longer knows that link.".to_owned()),
            };
            Some((token.clone(), refused))
        };
        tokens.iter().filter_map(answer).collect()
    }

    pub fn confirm(&self, token: &str) -> Option<Confirmed<T>> {
        let (known, outcome) = watch::channel(None);
        let link = {
            let mut held = lock(&self.held);
            let slot = held.get_mut(token)?;
            if let Slot::Taken(outcome) = slot {
                return Some(Confirmed::Before(outcome.clone()));
            }
            if !matches!(slot, Slot::Found(_)) {
                return None;
            }
            match std::mem::replace(slot, Slot::Taken(outcome)) {
                Slot::Found(link) => link,
                _ => return None,
            }
        };
        self.forget(token, self.remembered, |_| true);
        Some(Confirmed::Now(link, known))
    }
}
