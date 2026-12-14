//! Byte tunnels that outlive the HTTP/1.1 exchange that opened them.
//!
//! A protocol upgrade (WebSocket through the reverse proxy) ends the HTTP
//! exchange with a `101 Switching Protocols`, after which the downstream
//! socket is no longer HTTP. Hyper hands that socket over only once its
//! connection future has finished, so the tunnel cannot run inside the
//! handler. The handler instead leaves the tunnel in the connection's
//! [`TunnelSlot`], and the task that served the connection runs it next.
//!
//! Running the tunnel on that same task keeps everything the accept loop
//! counts tied to the socket that is actually open: the connection gauge,
//! `max_connections` admission and the shutdown drain all keep seeing it until
//! the last byte has moved.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{Instant, sleep_until},
};

/// Per direction. Large enough that a typical 16 KiB WebSocket message moves
/// in one read and one write; the pages are only touched as far as messages
/// fill them, so an idle tunnel keeps very little of it resident.
const BUFFER: usize = 32 * 1_024;

/// The work a connection task runs after Hyper gave up the socket.
pub(crate) type Tunnel = Pin<Box<dyn Future<Output = ()> + Send>>;

/// At most one tunnel per HTTP/1.1 connection: a 101 is the last response a
/// connection ever sends. Cloned into each request's extensions.
#[derive(Clone, Default)]
pub(crate) struct TunnelSlot(Arc<Mutex<Option<Tunnel>>>);

impl TunnelSlot {
    pub(crate) fn install(&self, tunnel: Tunnel) {
        let previous = self.lock().replace(tunnel);
        drop(previous);
    }

    pub(crate) fn take(&self) -> Option<Tunnel> {
        self.lock().take()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Tunnel>> {
        // Every critical section is one replace or take.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Why a relay stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayEnd {
    /// Both directions reached end of stream.
    Closed,
    /// Nothing was read from either side for the whole idle interval.
    Idle,
    /// A read or write failed; the other side is closed by dropping it.
    Failed,
}

/// Copies both directions until both have ended, one fails, or no byte has
/// been read from either side for `idle`. Half-close is passed on: an end of
/// stream on one side shuts down writing on the other, and the opposite
/// direction keeps flowing.
pub(crate) async fn relay<A, B>(a: A, b: B, idle: Duration) -> RelayEnd
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let origin = Instant::now();
    let activity = Arc::new(AtomicU64::new(0));
    let mut a = Watched {
        inner: a,
        origin,
        activity: Arc::clone(&activity),
    };
    let mut b = Watched {
        inner: b,
        origin,
        activity: Arc::clone(&activity),
    };
    let copy = tokio::io::copy_bidirectional_with_sizes(&mut a, &mut b, BUFFER, BUFFER);
    tokio::pin!(copy);
    loop {
        let last = Duration::from_millis(activity.load(Ordering::Relaxed));
        let deadline = origin + last + idle;
        tokio::select! {
            result = &mut copy => {
                return match result {
                    Ok(_) => RelayEnd::Closed,
                    Err(_) => RelayEnd::Failed,
                };
            }
            () = sleep_until(deadline) => {
                // Bytes may have moved while this timer ran; only a deadline
                // that still stands after re-reading the activity ends it.
                let last = Duration::from_millis(activity.load(Ordering::Relaxed));
                if Instant::now() >= origin + last + idle {
                    return RelayEnd::Idle;
                }
            }
        }
    }
}

/// Records the time of every successful, non-empty read.
struct Watched<T> {
    inner: T,
    origin: Instant,
    activity: Arc<AtomicU64>,
}

impl<T> Watched<T> {
    fn touch(&self) {
        let elapsed = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.activity.fetch_max(elapsed, Ordering::Relaxed);
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Watched<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buffer);
        if matches!(polled, Poll::Ready(Ok(()))) && buffer.filled().len() > before {
            self.touch();
        }
        polled
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Watched<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buffer)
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
    use super::{RelayEnd, relay};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[tokio::test]
    async fn bytes_cross_both_ways_and_half_close_is_passed_on() {
        let (client, near) = duplex(64);
        let (far, server) = duplex(64);
        let relay = tokio::spawn(relay(near, far, Duration::from_secs(5)));
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let (mut server_read, mut server_write) = tokio::io::split(server);

        client_write.write_all(b"ping").await.unwrap();
        let mut buffer = [0_u8; 4];
        server_read.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"ping");

        // The client stops sending; the server still answers afterwards.
        client_write.shutdown().await.unwrap();
        let mut rest = Vec::new();
        server_read.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
        server_write.write_all(b"pong").await.unwrap();
        server_write.shutdown().await.unwrap();
        let mut answer = Vec::new();
        client_read.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"pong");

        assert_eq!(relay.await.unwrap(), RelayEnd::Closed);
    }

    #[tokio::test]
    async fn silence_for_the_idle_interval_ends_the_relay() {
        let (_client, near) = duplex(64);
        let (far, _server) = duplex(64);
        let started = tokio::time::Instant::now();
        let end = relay(near, far, Duration::from_millis(200)).await;
        assert_eq!(end, RelayEnd::Idle);
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test]
    async fn traffic_keeps_an_idle_relay_open() {
        let (mut client, near) = duplex(64);
        let (far, mut server) = duplex(64);
        let relay = tokio::spawn(relay(near, far, Duration::from_millis(300)));
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            client.write_all(b"x").await.unwrap();
            let mut byte = [0_u8; 1];
            server.read_exact(&mut byte).await.unwrap();
        }
        assert!(
            !relay.is_finished(),
            "600 ms of traffic outlived a 300 ms idle limit"
        );
        let end = tokio::time::timeout(Duration::from_secs(5), relay).await;
        assert_eq!(end.unwrap().unwrap(), RelayEnd::Idle);
    }
}
