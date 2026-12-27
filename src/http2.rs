//! HTTP/2 over TLS: the connection settings and the idle rule.
//!
//! HTTP/2 is only ever negotiated by ALPN on the TLS listener
//! (`server.tls.http2`); cleartext HTTP/2 (h2c) is not offered. Everything
//! above the connection, from routing to handlers and the access log, is the
//! same code that serves HTTP/1.1. This module holds only what differs.

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use hyper::{
    body::{Body, Frame, SizeHint},
    server::conn::http2,
};
use hyper_util::rt::{TokioExecutor, TokioTimer};

use crate::{config::HttpLimits, response_body::STATIC_FILE_CHUNK_SIZE};

/// Streams one client may have open at once. RFC 9113 recommends at least
/// 100; a browser opens far fewer to one origin. Each stream is one request
/// in the ordinary admission paths (body budget, worker queues), so this
/// bounds one connection's share, not the server's.
pub(crate) const MAX_CONCURRENT_STREAMS: u32 = 128;

/// Response bytes h2 may queue for one stream before it asks its body for
/// more. Every stream can hold this much for a client that grants a large
/// window and stops reading, so it counts [`MAX_CONCURRENT_STREAMS`] times;
/// hyper's default is 400 KiB.
const MAX_SEND_BUFFER: usize = 32 * 1_024;

/// File bytes the streams of one connection read ahead together, as far as
/// [`MIN_FILE_CHUNK`] allows. See [`Activity::file_chunk`].
const FILE_READ_AHEAD: usize = 1_024 * 1_024;

/// The smallest file read: one full HTTP/2 DATA frame at the default size.
const MIN_FILE_CHUNK: usize = 16 * 1_024;

/// The connection settings for one negotiated HTTP/2 connection.
///
/// The header list limit reuses the HTTP/1.1 buffer limit, so one request's
/// header bytes are bounded the same way whichever protocol carried them.
/// hyper's defaults already bound reset floods (pending accept resets and
/// locally caused resets).
pub(crate) fn builder(limits: &HttpLimits) -> http2::Builder<TokioExecutor> {
    let mut builder = http2::Builder::new(TokioExecutor::new());
    builder
        .timer(TokioTimer::new())
        .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
        .max_send_buf_size(MAX_SEND_BUFFER)
        .max_header_list_size(u32::try_from(limits.http1_max_buffer_size()).unwrap_or(u32::MAX));
    builder
}

/// Whether a connection has had anything in flight recently.
///
/// HTTP/1.1's header deadline is also its idle limit: an open connection that
/// sends no request is closed. HTTP/2 has no such deadline in hyper, so a
/// client could otherwise hold a TLS connection, and its memory, forever
/// without asking for anything. A stream counts as active from the moment its
/// request arrives until its response body is dropped, which is after the
/// last byte was handed to the connection.
///
/// It also tracks whether the client lets responses move. HTTP/2 flow
/// control lets a client grant no window, so the server never writes and the
/// socket write deadline (`WriteProgressTimeout`) never arms, while the
/// stream, its response body and the connection's admission slot stay held.
/// A body that has handed hyper a frame, or has not yet been asked for one,
/// waits on the client; one whose source is pending waits on the server side,
/// which has its own deadlines.
#[derive(Debug, Default)]
pub(crate) struct Activity {
    active: AtomicUsize,
    begun: AtomicU64,
    /// Bodies waiting for hyper to ask for their next frame.
    awaiting_client: AtomicUsize,
    /// Bumped whenever hyper asks any body for a frame, and when one starts.
    progress: AtomicU64,
}

impl Activity {
    pub(crate) fn begin(self: &Arc<Self>) -> ActiveGuard {
        self.begun.fetch_add(1, Ordering::AcqRel);
        self.active.fetch_add(1, Ordering::AcqRel);
        ActiveGuard(Arc::clone(self))
    }

    /// How much one response may read from its file at a time.
    ///
    /// Each stream holds the frame it read last until the client makes room
    /// for it, so a connection's streams share [`FILE_READ_AHEAD`]: a few
    /// downloads read full chunks, and many at once read small ones.
    pub(crate) fn file_chunk(&self) -> usize {
        let streams = self.active.load(Ordering::Relaxed).max(1);
        (FILE_READ_AHEAD / streams).clamp(MIN_FILE_CHUNK, STATIC_FILE_CHUNK_SIZE)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) > 0
    }

    /// Requests begun since the connection opened.
    pub(crate) fn begun(&self) -> u64 {
        self.begun.load(Ordering::Acquire)
    }

    /// Completes once the connection has had no stream in flight and begun
    /// none for at least `period`, and at most twice `period`. The coarse
    /// bound keeps the cost at one timer per period per idle connection.
    pub(crate) async fn idle(&self, period: Duration) {
        let mut seen = self.begun.load(Ordering::Acquire);
        loop {
            tokio::time::sleep(period).await;
            let begun = self.begun.load(Ordering::Acquire);
            if begun == seen && self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            seen = begun;
        }
    }
}

impl Activity {
    /// Completes once some response has waited on the client for at least
    /// `period` (and at most twice `period`) while hyper asked no response
    /// body for anything: the client is granting no flow-control window or
    /// not reading. This is the HTTP/2 counterpart of the socket write
    /// deadline: it bounds zero progress, not a slow client that moves.
    pub(crate) async fn stalled(&self, period: Duration) {
        let mut seen = self.progress.load(Ordering::Acquire);
        loop {
            tokio::time::sleep(period).await;
            let progress = self.progress.load(Ordering::Acquire);
            if progress == seen && self.awaiting_client.load(Ordering::Acquire) > 0 {
                return;
            }
            seen = progress;
        }
    }
}

pub(crate) struct ActiveGuard(Arc<Activity>);

impl ActiveGuard {
    pub(crate) fn connection(&self) -> &Arc<Activity> {
        &self.0
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A response body that keeps its stream counted as active until dropped.
pub(crate) struct ActiveBody<B> {
    inner: B,
    guard: ActiveGuard,
    awaiting_client: bool,
}

impl<B> ActiveBody<B> {
    pub(crate) fn new(inner: B, guard: ActiveGuard) -> Self {
        // Until hyper first asks for a frame the body waits on the client:
        // with no window granted it never will.
        guard.0.awaiting_client.fetch_add(1, Ordering::AcqRel);
        guard.0.progress.fetch_add(1, Ordering::AcqRel);
        Self {
            inner,
            guard,
            awaiting_client: true,
        }
    }

    fn set_awaiting_client(&mut self, awaiting: bool) {
        if self.awaiting_client != awaiting {
            self.awaiting_client = awaiting;
            if awaiting {
                self.guard.0.awaiting_client.fetch_add(1, Ordering::AcqRel);
            } else {
                self.guard.0.awaiting_client.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

impl<B> Drop for ActiveBody<B> {
    fn drop(&mut self) {
        if self.awaiting_client {
            self.guard.0.awaiting_client.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl<B> Body for ActiveBody<B>
where
    B: Body + Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.guard.0.progress.fetch_add(1, Ordering::AcqRel);
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        // A frame handed over waits for hyper to send it and come back; a
        // pending source, an error or the end does not wait on the client.
        let handed_over = matches!(polled, Poll::Ready(Some(Ok(_))));
        self.set_awaiting_client(handed_over);
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Instant, sleep, timeout};

    #[test]
    fn the_streams_of_one_connection_share_the_file_read_ahead() {
        let activity = Arc::new(Activity::default());
        assert_eq!(activity.file_chunk(), STATIC_FILE_CHUNK_SIZE);
        let mut guards = Vec::new();
        let mut held = 0;
        for _ in 0..MAX_CONCURRENT_STREAMS {
            guards.push(activity.begin());
            held += activity.file_chunk();
        }
        assert_eq!(activity.file_chunk(), MIN_FILE_CHUNK);
        // The worst order: each stream reads as soon as it opens.
        assert!(held <= 5 * FILE_READ_AHEAD, "{held}");
        guards.truncate(8);
        assert_eq!(activity.file_chunk(), STATIC_FILE_CHUNK_SIZE);
    }

    #[tokio::test]
    async fn idle_waits_for_streams_to_finish_and_for_a_quiet_period() {
        let activity = Arc::new(Activity::default());
        let period = Duration::from_millis(100);

        // Nothing ever begun: idle after one period.
        let started = Instant::now();
        activity.idle(period).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= period && elapsed < period * 5, "{elapsed:?}");

        // An active stream holds the connection open indefinitely.
        let guard = activity.begin();
        assert!(timeout(period * 4, activity.idle(period)).await.is_err());
        drop(guard);

        // A stream that began during the last period postpones idleness.
        let started = Instant::now();
        let waiting = {
            let activity = Arc::clone(&activity);
            tokio::spawn(async move { activity.idle(period).await })
        };
        sleep(period / 2).await;
        drop(activity.begin());
        waiting.await.expect("idle task");
        let elapsed = started.elapsed();
        assert!(elapsed >= period * 2 && elapsed < period * 6, "{elapsed:?}");
    }

    /// A body whose source never has anything: it waits on the server side.
    struct Pending;

    impl Body for Pending {
        type Data = bytes::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Pending
        }
    }

    /// A body that always has another frame ready.
    struct Endless;

    impl Body for Endless {
        type Data = bytes::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(Some(Ok(Frame::data(bytes::Bytes::from_static(b"x")))))
        }
    }

    fn poll_once<B: Body + Unpin>(body: &mut ActiveBody<B>) {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let _ = Pin::new(body).poll_frame(&mut cx);
    }

    #[tokio::test]
    async fn stalled_fires_only_while_a_response_waits_on_the_client() {
        let activity = Arc::new(Activity::default());
        let period = Duration::from_millis(100);

        // Nothing in flight never counts as stalled.
        assert!(timeout(period * 4, activity.stalled(period)).await.is_err());

        // A body hyper never asks for (no window granted) is stalled within
        // one to two periods, and so is one whose frame hyper took and never
        // came back for.
        let mut body = ActiveBody::new(Endless, activity.begin());
        let started = Instant::now();
        activity.stalled(period).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= period && elapsed < period * 3, "{elapsed:?}");
        poll_once(&mut body);
        let started = Instant::now();
        activity.stalled(period).await;
        assert!(started.elapsed() < period * 3, "{:?}", started.elapsed());

        // A client that keeps taking frames is not stalled, however slowly.
        let polling = tokio::spawn(async move {
            loop {
                poll_once(&mut body);
                sleep(period / 2).await;
            }
        });
        assert!(timeout(period * 6, activity.stalled(period)).await.is_err());
        polling.abort();
        let _ = polling.await;

        // A source with nothing yet waits on the server side, not the client.
        let mut waiting = ActiveBody::new(Pending, activity.begin());
        poll_once(&mut waiting);
        assert!(timeout(period * 6, activity.stalled(period)).await.is_err());
        drop(waiting);
        assert_eq!(activity.awaiting_client.load(Ordering::Acquire), 0);
    }
}
