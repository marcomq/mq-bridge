//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Answers all frames of one socket read with one write.

use std::io::IoSlice;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Replies of this size or more are written at once instead of copied.
const MAX_HELD: usize = 16 * 1024;
/// A flush this long after the last read writes, so a slow handler doesn't delay replies.
const MAX_HOLD_TIME: Duration = Duration::from_millis(1);

#[cfg(not(test))]
fn max_hold_time() -> Duration {
    MAX_HOLD_TIME
}

#[cfg(test)]
thread_local! {
    /// Lets a test on one thread hold replies for as long as it needs.
    pub(super) static TEST_HOLD_TIME: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(MAX_HOLD_TIME) };
}

#[cfg(test)]
fn max_hold_time() -> Duration {
    TEST_HOLD_TIME.get()
}

/// A stream that, while it [holds](Self::hold), keeps flushed bytes until the next read needs
/// the socket. `tokio-websockets` reads only once every buffered frame was handed out, so the
/// replies to one read leave together. A reader that stops reading has to release them.
pub(super) struct ReplyBuffer<S> {
    stream: S,
    held: Vec<u8>,
    written: usize,
    /// Bytes went to `stream` that it was not asked to flush yet; TLS keeps them otherwise.
    unflushed: bool,
    holding: bool,
    last_read: Instant,
}

impl<S> ReplyBuffer<S> {
    pub(super) fn new(stream: S) -> Self {
        Self {
            stream,
            held: Vec::new(),
            written: 0,
            unflushed: false,
            holding: false,
            last_read: Instant::now(),
        }
    }

    /// With `false`, the next flush writes everything.
    pub(super) fn hold(&mut self, holding: bool) {
        self.holding = holding;
    }
}

impl<S: AsyncWrite + Unpin> ReplyBuffer<S> {
    fn poll_write_held(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while self.written < self.held.len() {
            let rest = &self.held[self.written..];
            match ready!(Pin::new(&mut self.stream).poll_write(cx, rest))? {
                0 => return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into())),
                written => self.written += written,
            }
            self.unflushed = true;
        }
        self.held.clear();
        self.written = 0;
        Poll::Ready(Ok(()))
    }

    fn poll_release(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        ready!(self.poll_write_held(cx))?;
        if self.unflushed {
            ready!(Pin::new(&mut self.stream).poll_flush(cx))?;
            self.unflushed = false;
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for ReplyBuffer<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.holding {
            ready!(this.poll_release(cx))?;
        }
        let read = ready!(Pin::new(&mut this.stream).poll_read(cx, buf));
        if this.holding {
            this.last_read = Instant::now();
        }
        Poll::Ready(read)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ReplyBuffer<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let len = bufs.iter().map(|buf| buf.len()).sum::<usize>();
        if !this.holding || this.held.len() + len > MAX_HELD {
            ready!(this.poll_write_held(cx))?;
        }
        if !this.holding || len >= MAX_HELD {
            let written = ready!(Pin::new(&mut this.stream).poll_write_vectored(cx, bufs))?;
            this.unflushed = true;
            return Poll::Ready(Ok(written));
        }
        for buf in bufs {
            this.held.extend_from_slice(buf);
        }
        Poll::Ready(Ok(len))
    }

    fn is_write_vectored(&self) -> bool {
        self.holding || self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.holding && this.last_read.elapsed() < max_hold_time() {
            return Poll::Ready(Ok(()));
        }
        this.poll_release(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_release(cx))?;
        Pin::new(&mut this.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Records each write; takes at most `max_write` bytes at once.
    struct Recorder {
        writes: Vec<Vec<u8>>,
        max_write: usize,
    }

    impl AsyncRead for Recorder {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            buf.put_slice(b"x");
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Recorder {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let len = buf.len().min(self.max_write);
            self.writes.push(buf[..len].to_vec());
            Poll::Ready(Ok(len))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn holding(max_write: usize) -> ReplyBuffer<Recorder> {
        let mut buffer = ReplyBuffer::new(Recorder {
            writes: Vec::new(),
            max_write,
        });
        buffer.hold(true);
        // Far enough ahead that a slow test machine can't reach the hold time.
        buffer.last_read = Instant::now() + Duration::from_secs(60);
        buffer
    }

    async fn reply(buffer: &mut ReplyBuffer<Recorder>, bytes: &[u8]) {
        buffer.write_all(bytes).await.unwrap();
        buffer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn the_next_read_writes_all_replies_at_once() {
        let mut buffer = holding(usize::MAX);
        reply(&mut buffer, b"one").await;
        reply(&mut buffer, b"two").await;
        assert!(buffer.stream.writes.is_empty());
        buffer.read_u8().await.unwrap();
        assert_eq!(buffer.stream.writes, [b"onetwo"]);
    }

    #[tokio::test]
    async fn a_partial_write_continues_where_it_stopped() {
        let mut buffer = holding(4);
        reply(&mut buffer, b"one").await;
        reply(&mut buffer, b"two").await;
        buffer.read_u8().await.unwrap();
        assert_eq!(buffer.stream.writes.concat(), b"onetwo");
    }

    #[tokio::test]
    async fn a_large_reply_is_written_after_the_held_ones() {
        let mut buffer = holding(usize::MAX);
        let large = vec![b'l'; MAX_HELD];
        reply(&mut buffer, b"one").await;
        reply(&mut buffer, &large).await;
        assert_eq!(buffer.stream.writes, [b"one".to_vec(), large]);
    }

    #[tokio::test]
    async fn a_flush_long_after_the_last_read_writes() {
        let mut buffer = holding(usize::MAX);
        buffer.last_read = Instant::now();
        tokio::time::sleep(MAX_HOLD_TIME * 2).await;
        reply(&mut buffer, b"one").await;
        assert_eq!(buffer.stream.writes, [b"one"]);
    }

    #[tokio::test]
    async fn a_flush_without_holding_writes_what_was_held() {
        let mut buffer = holding(usize::MAX);
        reply(&mut buffer, b"one").await;
        buffer.hold(false);
        buffer.flush().await.unwrap();
        assert_eq!(buffer.stream.writes, [b"one"]);
    }
}
