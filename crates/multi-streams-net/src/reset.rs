//! Ending a connection without a goodbye.

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Decides how a [`Conn`](crate::Conn) ends when it is dropped. Off, as it is at first, the system
/// sends what is left and says goodbye: a server takes that for the end of a file that came whole.
/// On, it is reset: what wasn't sent yet is thrown away, and the server is told of an error.
#[derive(Debug, Clone, Default)]
pub struct ResetOnDrop(Arc<AtomicBool>);

impl ResetOnDrop {
    pub fn set(&self, reset: bool) {
        self.0.store(reset, Ordering::Release);
    }
}

/// A socket that ends as its [`ResetOnDrop`] says, whatever is wrapped around it.
pub(crate) struct Ending {
    inner: TcpStream,
    reset: ResetOnDrop,
}

impl Ending {
    pub fn new(inner: TcpStream) -> (Self, ResetOnDrop) {
        let reset = ResetOnDrop::default();
        let kept = reset.clone();
        (Self { inner, reset }, kept)
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if self.reset.0.load(Ordering::Acquire) {
            // If this fails, it is gone already.
            let _ = self.inner.set_zero_linger();
        }
    }
}

impl AsyncRead for Ending {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Ending {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, data)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn a_dropped_connection_says_goodbye_unless_it_is_to_be_reset() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        for reset in [false, true] {
            let client = TcpStream::connect(listener.local_addr().unwrap());
            let (client, server) = tokio::join!(client, listener.accept());
            let (mut client, ending) = Ending::new(client.unwrap());
            let (mut server, _) = server.unwrap();
            client.write_all(b"abc").await.unwrap();
            let mut data = [0; 3];
            server.read_exact(&mut data).await.unwrap();
            ending.set(reset);
            drop(client);
            let end = server.read(&mut data).await.map_err(|error| error.kind());
            let expected = match reset {
                true => Err(io::ErrorKind::ConnectionReset),
                false => Ok(0),
            };
            assert_eq!(end, expected);
        }
    }
}
