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

use crate::config::HttpLimits;

/// Streams one client may have open at once. RFC 9113 recommends at least
/// 100; a browser opens far fewer to one origin. Each stream is one request
/// in the ordinary admission paths (body budget, worker queues), so this
/// bounds one connection's share, not the server's.
pub(crate) const MAX_CONCURRENT_STREAMS: u32 = 128;

/// The connection settings for one negotiated HTTP/2 connection.
///
/// The header list limit reuses the HTTP/1.1 buffer limit, so one request's
/// header bytes are bounded the same way whichever protocol carried them.
/// hyper's defaults already bound reset floods (pending accept resets and
/// locally caused resets) and the send buffer per stream.
pub(crate) fn builder(limits: &HttpLimits) -> http2::Builder<TokioExecutor> {
    let mut builder = http2::Builder::new(TokioExecutor::new());
    builder
        .timer(TokioTimer::new())
        .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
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
#[derive(Default)]
pub(crate) struct Activity {
    active: AtomicUsize,
    begun: AtomicU64,
}

impl Activity {
    pub(crate) fn begin(self: &Arc<Self>) -> ActiveGuard {
        self.begun.fetch_add(1, Ordering::AcqRel);
        self.active.fetch_add(1, Ordering::AcqRel);
        ActiveGuard(Arc::clone(self))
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

pub(crate) struct ActiveGuard(Arc<Activity>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A response body that keeps its stream counted as active until dropped.
pub(crate) struct ActiveBody<B> {
    inner: B,
    _guard: ActiveGuard,
}

impl<B> ActiveBody<B> {
    pub(crate) const fn new(inner: B, guard: ActiveGuard) -> Self {
        Self {
            inner,
            _guard: guard,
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
        Pin::new(&mut self.inner).poll_frame(cx)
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

    #[tokio::test]
    async fn idle_waits_for_streams_to_finish_and_for_a_quiet_period() {
        let activity = Arc::new(Activity::default());
        let period = Duration::from_millis(100);

        // Nothing ever begun: idle after one period.
        let started = Instant::now();
        activity.idle(period).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= period && elapsed < period * 2, "{elapsed:?}");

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
        assert!(elapsed >= period * 2 && elapsed < period * 3, "{elapsed:?}");
    }
}
