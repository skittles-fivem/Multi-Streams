//! The control connection: one command out, its answer in.

use std::time::Duration;

use multi_streams_net::Conn;
use multi_streams_types::error::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::command::Command;
use crate::reply::{Replies, Reply};

/// Why no answer came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lost {
    /// Not in time. One may still come.
    Silent,
    /// The server closed the connection in good order. ftpsrv does so only between two commands.
    Ended,
    Broken(Error),
    /// What came is no answer, or not to what was asked.
    Nonsense,
    /// The command wasn't sent: it would have been taken for two.
    Unsendable,
}

pub(crate) struct Control {
    conn: Conn,
    replies: Replies,
    /// Set for good once nothing more can come.
    lost: Option<Lost>,
    /// Whether the server follows Telnet's rules.
    pub telnet: bool,
}

impl Control {
    pub fn new(conn: Conn) -> Self {
        Self {
            conn,
            replies: Replies::default(),
            lost: None,
            telnet: true,
        }
    }

    pub fn conn(&self) -> &Conn {
        &self.conn
    }

    /// No answer will ever come again.
    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    /// The next answer, however long it takes. Dropping the future loses nothing.
    pub async fn read(&mut self) -> Result<Reply, Lost> {
        if let Some(lost) = &self.lost {
            return Err(lost.clone());
        }
        let lost = loop {
            match self.replies.next() {
                Ok(Some(reply)) => return Ok(reply),
                Ok(None) => {}
                Err(_) => break Lost::Nonsense,
            }
            self.replies.buffer.reserve(4 << 10);
            match self.conn.stream.read_buf(&mut self.replies.buffer).await {
                Ok(0) => break Lost::Ended,
                Ok(_) => {}
                Err(error) => break Lost::Broken(Error::from_connection(&error)),
            }
        };
        self.lost = Some(lost.clone());
        Err(lost)
    }

    pub async fn read_within(&mut self, limit: Duration) -> Result<Reply, Lost> {
        timeout(limit, self.read())
            .await
            .unwrap_or(Err(Lost::Silent))
    }

    /// The last answer to what was sent before: those that only say "wait" are left out.
    pub async fn read_final(&mut self) -> Result<Reply, Lost> {
        loop {
            let reply = self.read().await?;
            if !reply.is_first() {
                return Ok(reply);
            }
        }
    }

    /// Sends a command, all of it at once: etaHEN takes whatever arrives together for one command.
    pub async fn send(&mut self, command: Command<'_>, limit: Duration) -> Result<(), Lost> {
        if let Some(lost) = &self.lost {
            return Err(lost.clone());
        }
        let line = command.line(self.telnet).ok_or(Lost::Unsendable)?;
        let lost = match timeout(limit, self.conn.stream.write_all(&line)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => Lost::Broken(Error::from_connection(&error)),
            // Half a command may be on its way.
            Err(_) => Lost::Broken(Error::other("A command could not be sent in time")),
        };
        self.lost = Some(lost.clone());
        Err(lost)
    }

    /// Sends a command and gives the first answer to it.
    pub async fn ask(&mut self, command: Command<'_>, limit: Duration) -> Result<Reply, Lost> {
        self.expect_nothing().await?;
        self.send(command, limit).await?;
        self.read_within(limit).await
    }

    /// Something said without having been asked, such as "you were idle for too long", would be
    /// taken for the answer to the next command.
    async fn expect_nothing(&mut self) -> Result<(), Lost> {
        let said = {
            let mut read = std::pin::pin!(self.read());
            std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await
        };
        let lost = match said {
            std::task::Poll::Pending if self.replies.is_empty() => return Ok(()),
            std::task::Poll::Ready(Err(lost)) => return Err(lost),
            std::task::Poll::Ready(Ok(reply)) if reply.code == 421 => Lost::Ended,
            _ => Lost::Nonsense,
        };
        self.lost = Some(lost.clone());
        Err(lost)
    }
}
