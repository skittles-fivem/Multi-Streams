//! "Something changed, look again."

use tokio::sync::watch;

/// The side that says so. Cheap to clone, and any thread may use it, inside a runtime or not.
#[derive(Debug, Clone)]
pub struct ChangeSender(watch::Sender<()>);

impl Default for ChangeSender {
    fn default() -> Self {
        Self(watch::Sender::new(()))
    }
}

impl ChangeSender {
    pub fn notify(&self) {
        self.0.send_replace(());
    }

    /// Hears what is notified from now on.
    pub fn subscribe(&self) -> ChangeStream {
        ChangeStream(self.0.subscribe())
    }
}

/// The side that hears it. Several changes since the last look are one.
#[derive(Debug, Clone)]
pub struct ChangeStream(watch::Receiver<()>);

impl ChangeStream {
    /// Waits for a change since the last time this was ready. Never ready once nobody can tell any
    /// more, so it is safe in a `select!`. Dropping the future loses nothing.
    pub async fn changed(&mut self) {
        if self.0.changed().await.is_err() {
            std::future::pending().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test(start_paused = true)]
    async fn changes_are_joined_and_silence_is_not_a_change() {
        let sender = ChangeSender::default();
        let mut stream = sender.subscribe();
        let second = Duration::from_secs(1);
        assert!(timeout(second, stream.changed()).await.is_err());
        sender.notify();
        sender.notify();
        assert!(timeout(second, stream.changed()).await.is_ok());
        assert!(timeout(second, stream.changed()).await.is_err());
        drop(sender);
        assert!(timeout(second, stream.changed()).await.is_err());
    }
}
