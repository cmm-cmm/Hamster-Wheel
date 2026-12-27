//! HTTP/3 over QUIC (`server.tls.http3`, doc/HTTP3.md).
//!
//! QUIC is quinn over the TLS listener's own rustls configuration (same
//! certificates, SNI selection, client authentication and session state, but
//! TLS 1.3 only and ALPN `h3`); HTTP/3 framing and QPACK are the `h3` crate.
//! Each request is handed to the same `RequestService` that serves HTTP/1.1
//! and HTTP/2, so routing, handlers, the access log and metrics are shared.
//! This module holds only what differs: the request body, the response
//! writer and the connection's limits.

use std::{
    future::poll_fn,
    pin::pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, Bytes};
use h3::{
    error::{Code, StreamError},
    server::RequestStream,
};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Body, Frame, SizeHint},
    header::{self, HeaderName, HeaderValue},
};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

use crate::{
    config::HttpLimits,
    connection_room::{LEAVE_AFTER_GOODBYE, Room, leave},
    http2::{ActiveGuard, Activity, MAX_CONCURRENT_STREAMS},
    request_body::{RequestBody, RequestBodyError},
    server::RequestService,
};

/// Unidirectional streams a client may open: its control stream and the two
/// QPACK streams, with room for the reserved (grease) types RFC 9114 lets a
/// client send. Push is never enabled, so nothing else is valid.
const MAX_UNI_STREAMS: u32 = 8;

/// Response bytes one connection may have sent without an acknowledgement.
/// quinn keeps them for retransmission; its default is 10 MB. The limit also
/// caps a download at this much per round trip.
const SEND_WINDOW: u64 = 4 * 1_024 * 1_024;

/// The transport settings of the QUIC endpoint.
///
/// Streams per connection match HTTP/2's limit, so one connection has the
/// same share of admission whichever protocol it uses. QUIC's own idle timer
/// is only the transport's: a request that waits on PHP longer than it would
/// otherwise end the connection, so the server sends a PING every half
/// period. The application idle rule (no request for one to two
/// `header_read_timeout`) is `serve`'s, as it is for HTTP/2.
pub(crate) fn transport(limits: &HttpLimits) -> quinn::TransportConfig {
    let idle = limits.header_read_timeout().max(Duration::from_secs(2));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(MAX_CONCURRENT_STREAMS.into())
        .max_concurrent_uni_streams(MAX_UNI_STREAMS.into())
        .send_window(SEND_WINDOW)
        .max_idle_timeout(quinn::IdleTimeout::try_from(idle).ok())
        .keep_alive_interval(Some(idle / 2));
    transport
}

/// The `Alt-Svc` value a TCP response carries when the listener also serves
/// HTTP/3 on `port`, so a browser can switch on its next request.
pub(crate) fn alt_svc(port: u16) -> HeaderValue {
    HeaderValue::try_from(format!("h3=\":{port}\"; ma=86400"))
        .expect("an Alt-Svc value with a port is a valid header value")
}

/// Serves one established QUIC connection until the client leaves, it has
/// been idle, or the server stops.
pub(crate) async fn serve(
    connection: quinn::Connection,
    requests: RequestService,
    limits: HttpLimits,
    deadline: Instant,
    room: Arc<Room>,
    shutdown: watch::Receiver<bool>,
) {
    serve_transport(
        h3_quinn::Connection::new(connection),
        requests,
        limits,
        deadline,
        room,
        shutdown,
    )
    .await;
}

/// The HTTP/3 connection loop over any QUIC transport: quinn in production,
/// an in-memory one under the fuzzer (`src/fuzz.rs`).
pub(crate) async fn serve_transport<C>(
    transport: C,
    requests: RequestService,
    limits: HttpLimits,
    deadline: Instant,
    room: Arc<Room>,
    mut shutdown: watch::Receiver<bool>,
) where
    C: h3::quic::Connection<Bytes> + Send + 'static,
    C::BidiStream: h3::quic::BidiStream<Bytes> + Send + 'static,
    <C::BidiStream as h3::quic::BidiStream<Bytes>>::SendStream: Send + 'static,
    <C::BidiStream as h3::quic::BidiStream<Bytes>>::RecvStream: Send + 'static,
{
    let mut builder = h3::server::builder();
    builder.max_field_section_size(limits.http1_max_buffer_size() as u64);
    // Opening the control streams and exchanging SETTINGS is still part of
    // connection setup, so it is bounded by the handshake deadline.
    let built = tokio::select! {
        built = timeout_at(deadline, builder.build::<C, Bytes>(transport)) => built,
        _ = shutdown.wait_for(|stop| *stop) => return,
    };
    let Ok(Ok(mut h3)) = built else {
        return;
    };
    let activity = Arc::new(Activity::default());
    let mut streams = JoinSet::new();
    let period = limits.header_read_timeout();
    let mut needed = pin!(room.needed_by(&activity));
    loop {
        tokio::select! {
            accepted = h3.accept() => match accepted {
                Ok(Some(resolver)) => {
                    let guard = activity.begin();
                    let requests = requests.clone();
                    streams.spawn(async move {
                        serve_request(resolver, requests, limits, guard).await;
                    });
                }
                // The client sent GOAWAY and its requests are done.
                Ok(None) => break,
                // The peer closed, or broke the protocol: h3 has already
                // closed the connection with the matching error code. Not
                // logged: every client ends its connection this way, and a
                // peer's protocol errors must not become a write to stderr
                // per connection (the HTTP/2 rule, doc/HTTP2.md).
                Err(_) => break,
            },
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            () = &mut needed => {
                leave(h3.shutdown(0), LEAVE_AFTER_GOODBYE).await;
                break;
            }
            () = activity.idle(period) => {
                let _ = timeout(period, h3.shutdown(0)).await;
                break;
            }
            () = async { let _ = shutdown.wait_for(|stop| *stop).await; } => {
                // GOAWAY: no new requests; those in flight finish within the
                // same bounded drain HTTP/1.1 and HTTP/2 use.
                let _ = timeout(period, h3.shutdown(0)).await;
                break;
            }
        }
    }
    // Dropping the h3 connection closes the QUIC connection, so requests in
    // flight are given the drain interval first.
    let _ = timeout(period, async {
        while streams.join_next().await.is_some() {}
    })
    .await;
    streams.shutdown().await;
    drop(h3);
}

async fn serve_request<C>(
    resolver: h3::server::RequestResolver<C, Bytes>,
    requests: RequestService,
    limits: HttpLimits,
    active: ActiveGuard,
) where
    C: h3::quic::Connection<Bytes>,
    C::BidiStream: h3::quic::BidiStream<Bytes>,
    <C::BidiStream as h3::quic::BidiStream<Bytes>>::SendStream: Send + 'static,
    <C::BidiStream as h3::quic::BidiStream<Bytes>>::RecvStream: Send + 'static,
{
    // A stream that never sends its HEADERS frame is held to the same
    // deadline as an HTTP/1.1 connection that never sends a request line.
    let Ok(Ok((request, stream))) =
        timeout(limits.header_read_timeout(), resolver.resolve_request()).await
    else {
        return;
    };
    let (mut send, recv) = stream.split();
    let (parts, ()) = request.into_parts();
    let write_timeout = limits.write_progress_timeout();
    let declared = match request_framing(&parts.headers) {
        Ok(declared) => declared,
        Err(reason) => {
            let response = crate::handler::simple_response(StatusCode::BAD_REQUEST, reason);
            let _ = send_response(&mut send, response, false, write_timeout).await;
            return;
        }
    };
    let head_only = parts.method == Method::HEAD;
    let body: Box<RecvBody> = Box::new(RecvBody::new(recv, declared));
    let request = Request::from_parts(parts, RequestBody::Http3(body));
    let Ok(mut response) = requests.call(request, None).await;
    response.body_mut().share_connection(active.connection());
    let _ = send_response(&mut send, response, head_only, write_timeout).await;
}

/// Checks the fields HTTP/3 forbids in a request and reads `Content-Length`.
///
/// RFC 9114 section 4.2: connection-specific fields make a request
/// malformed, and `TE` may only say `trailers`. Section 4.1.2: a
/// `Content-Length` must match the DATA frames, which `RecvBody` checks
/// against the value returned here.
fn request_framing(headers: &HeaderMap) -> Result<Option<u64>, &'static str> {
    for name in [
        header::CONNECTION,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ] {
        if headers.contains_key(&name) {
            return Err("Bad Request: connection-specific field in an HTTP/3 request\n");
        }
    }
    for value in headers.get_all(header::TE) {
        if !value.as_bytes().eq_ignore_ascii_case(b"trailers") {
            return Err("Bad Request: TE other than trailers in an HTTP/3 request\n");
        }
    }
    let mut lengths = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(length) = lengths.next() else {
        return Ok(None);
    };
    let length = std::str::from_utf8(length.as_bytes())
        .ok()
        .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse::<u64>().ok())
        .ok_or("Bad Request: invalid Content-Length\n")?;
    // Repeated fields must all carry the same value (RFC 9110 section 8.6).
    for other in lengths {
        if other.as_bytes() != length.to_string().as_bytes() {
            return Err("Bad Request: conflicting Content-Length\n");
        }
    }
    Ok(Some(length))
}

/// Runs one write on `$send` within `$limit`. A write the client let make
/// no progress for that long resets the stream; the connection lives on.
macro_rules! bounded {
    ($send:ident, $limit:expr, $write:expr) => {
        match timeout($limit, $write).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(()),
            Err(_) => {
                $send.stop_stream(Code::H3_REQUEST_CANCELLED);
                return Err(());
            }
        }
    };
}

/// Writes one response on its stream.
///
/// Each write is bounded by `write_progress_timeout`: a client that grants
/// no flow-control credit leaves the write pending, and without a bound the
/// stream, its response and its share of admission would be held for as long
/// as the client liked. A stalled stream is reset; the connection lives on.
async fn send_response<S, B>(
    send: &mut RequestStream<S, Bytes>,
    response: Response<B>,
    head_only: bool,
    write_timeout: Duration,
) -> Result<(), ()>
where
    S: h3::quic::SendStream<Bytes>,
    B: Body<Data = Bytes>,
    B::Error: std::fmt::Display,
{
    let (mut parts, body) = response.into_parts();
    // Connection-specific fields are invalid in HTTP/3 (RFC 9114 section
    // 4.2). Handlers written for HTTP/1.1 may set them.
    for name in [
        header::CONNECTION,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        parts.headers.remove(&name);
    }
    parts.headers.remove("keep-alive");
    parts.headers.remove("proxy-connection");
    // hyper adds Date to every HTTP/1.1 and HTTP/2 response; so does this.
    if !parts.headers.contains_key(header::DATE) {
        parts.headers.insert(header::DATE, date());
    }
    let bodyless = head_only
        || parts.status.is_informational()
        || parts.status == StatusCode::NO_CONTENT
        || parts.status == StatusCode::NOT_MODIFIED;
    if !parts.headers.contains_key(header::CONTENT_LENGTH)
        && parts.status != StatusCode::NO_CONTENT
        && !parts.status.is_informational()
        && let Some(length) = body.size_hint().exact()
        && !(head_only && length == 0)
    {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    bounded!(
        send,
        write_timeout,
        send.send_response(Response::from_parts(parts, ()))
    );
    if bodyless {
        bounded!(send, write_timeout, send.finish());
        return Ok(());
    }
    let mut body = pin!(body);
    loop {
        // No deadline on the body itself: its source (a file, a worker, an
        // upstream) has its own, exactly as it does under hyper.
        match poll_fn(|cx| body.as_mut().poll_frame(cx)).await {
            None => break,
            Some(Err(error)) => {
                log_debug!("HTTP/3 response body failed: {error}");
                send.stop_stream(Code::H3_INTERNAL_ERROR);
                return Err(());
            }
            Some(Ok(frame)) => match frame.into_data() {
                Ok(data) => {
                    if !data.is_empty() {
                        bounded!(send, write_timeout, send.send_data(data));
                    }
                }
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        bounded!(send, write_timeout, send.send_trailers(trailers));
                        break;
                    }
                }
            },
        }
    }
    bounded!(send, write_timeout, send.finish());
    Ok(())
}

/// The current `Date` value, formatted once per second per thread.
fn date() -> HeaderValue {
    thread_local! {
        static CACHED: std::cell::RefCell<(u64, HeaderValue)> =
            const { std::cell::RefCell::new((0, HeaderValue::from_static(""))) };
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    CACHED.with(|cached| {
        let mut cached = cached.borrow_mut();
        if cached.0 != now {
            let formatted = crate::conditional::format_http_date(now);
            *cached = (
                now,
                HeaderValue::try_from(formatted).unwrap_or_else(|_| HeaderValue::from_static("")),
            );
        }
        cached.1.clone()
    })
}

/// The receiving side of an h3 request stream, whatever QUIC carries it.
pub(crate) trait RequestRecv: Send {
    fn poll_data(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>, StreamError>>;
    fn poll_trailers(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<HeaderMap>, StreamError>>;
    fn stop_sending(&mut self, code: Code);
}

impl<S> RequestRecv for RequestStream<S, Bytes>
where
    S: h3::quic::RecvStream + Send,
{
    fn poll_data(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>, StreamError>> {
        self.poll_recv_data(cx)
            .map_ok(|chunk| chunk.map(|mut chunk| chunk.copy_to_bytes(chunk.remaining())))
    }

    fn poll_trailers(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<HeaderMap>, StreamError>> {
        self.poll_recv_trailers(cx)
    }

    fn stop_sending(&mut self, code: Code) {
        RequestStream::stop_sending(self, code);
    }
}

/// The body of an HTTP/3 request: the DATA frames of its stream, then any
/// trailers. The stream is the last field, so a boxed body of any transport
/// coerces to `RecvBody<dyn RequestRecv>` in the same allocation.
pub(crate) struct RecvBody<S: ?Sized + RequestRecv = dyn RequestRecv> {
    state: RecvState,
    /// `Content-Length`, which the DATA frames must add up to.
    declared: Option<u64>,
    received: u64,
    stream: S,
}

enum RecvState {
    /// A chunk read ahead when the request arrived (see `new`).
    Ready(Bytes),
    Data,
    Trailers,
    Failed(Option<RequestBodyError>),
    Done,
}

#[derive(Debug)]
struct LengthMismatch {
    declared: u64,
    received: u64,
}

impl std::fmt::Display for LengthMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "request body length {} does not match Content-Length {}",
            self.received, self.declared
        )
    }
}

impl std::error::Error for LengthMismatch {}

impl<S: RequestRecv> RecvBody<S> {
    /// Reads ahead once, without waiting. A GET's stream almost always ends
    /// in the packet that carried its HEADERS, so the body is known to be
    /// empty before any handler asks, which keeps the empty-body paths
    /// (no budget reservation, no FastCGI STDIN) as cheap as under hyper.
    fn new(stream: S, declared: Option<u64>) -> Self {
        let mut body = Self {
            stream,
            state: if declared == Some(0) {
                RecvState::Trailers
            } else {
                RecvState::Data
            },
            declared,
            received: 0,
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());
        if let RecvState::Data = body.state {
            match body.poll_data(&mut cx) {
                Poll::Ready(Some(Ok(data))) => body.state = RecvState::Ready(data),
                Poll::Ready(Some(Err(error))) => body.state = RecvState::Failed(Some(error)),
                Poll::Ready(None) | Poll::Pending => {}
            }
        }
        if let RecvState::Trailers = body.state
            && let Poll::Ready(Ok(None)) = body.stream.poll_trailers(&mut cx)
        {
            body.state = RecvState::Done;
        }
        body
    }
}

impl<S: ?Sized + RequestRecv> RecvBody<S> {
    /// The next DATA chunk, with the length checks; `None` moves to the
    /// trailers.
    fn poll_data(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, RequestBodyError>>> {
        loop {
            match self.stream.poll_data(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(Box::new(error)))),
                Poll::Ready(Ok(None)) => {
                    if let Some(declared) = self.declared
                        && declared != self.received
                    {
                        return Poll::Ready(Some(Err(self.mismatch())));
                    }
                    self.state = RecvState::Trailers;
                    return Poll::Ready(None);
                }
                Poll::Ready(Ok(Some(data))) => {
                    if data.is_empty() {
                        continue;
                    }
                    self.received = self.received.saturating_add(data.len() as u64);
                    if let Some(declared) = self.declared
                        && self.received > declared
                    {
                        return Poll::Ready(Some(Err(self.mismatch())));
                    }
                    return Poll::Ready(Some(Ok(data)));
                }
            }
        }
    }

    fn mismatch(&mut self) -> RequestBodyError {
        self.stream.stop_sending(Code::H3_MESSAGE_ERROR);
        Box::new(LengthMismatch {
            declared: self.declared.unwrap_or_default(),
            received: self.received,
        })
    }

    pub(crate) fn poll_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, RequestBodyError>>> {
        loop {
            match std::mem::replace(&mut self.state, RecvState::Data) {
                RecvState::Ready(data) => return Poll::Ready(Some(Ok(Frame::data(data)))),
                RecvState::Data => match self.poll_data(cx) {
                    Poll::Ready(Some(Ok(data))) => return Poll::Ready(Some(Ok(Frame::data(data)))),
                    Poll::Ready(Some(Err(error))) => {
                        self.state = RecvState::Done;
                        return Poll::Ready(Some(Err(error)));
                    }
                    // `poll_data` moved on to the trailers.
                    Poll::Ready(None) => {}
                    Poll::Pending => return Poll::Pending,
                },
                RecvState::Trailers => match self.stream.poll_trailers(cx) {
                    Poll::Pending => {
                        self.state = RecvState::Trailers;
                        return Poll::Pending;
                    }
                    Poll::Ready(Ok(Some(trailers))) => {
                        self.state = RecvState::Done;
                        return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
                    }
                    Poll::Ready(Ok(None)) => {
                        self.state = RecvState::Done;
                        return Poll::Ready(None);
                    }
                    Poll::Ready(Err(error)) => {
                        self.state = RecvState::Done;
                        return Poll::Ready(Some(Err(Box::new(error))));
                    }
                },
                RecvState::Failed(error) => {
                    self.state = RecvState::Done;
                    return Poll::Ready(error.map(Err));
                }
                RecvState::Done => {
                    self.state = RecvState::Done;
                    return Poll::Ready(None);
                }
            }
        }
    }

    pub(crate) fn is_end_stream(&self) -> bool {
        matches!(self.state, RecvState::Done)
    }

    pub(crate) fn size_hint(&self) -> SizeHint {
        match (&self.state, self.declared) {
            (RecvState::Done, _) => SizeHint::with_exact(0),
            (RecvState::Ready(data), Some(declared)) => {
                SizeHint::with_exact(declared - self.received + data.len() as u64)
            }
            (_, Some(declared)) => SizeHint::with_exact(declared.saturating_sub(self.received)),
            (_, None) => SizeHint::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(fields: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in fields {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).expect("name"),
                HeaderValue::from_str(value).expect("value"),
            );
        }
        map
    }

    #[test]
    fn connection_specific_fields_make_a_request_malformed() {
        for name in [
            "connection",
            "transfer-encoding",
            "upgrade",
            "keep-alive",
            "proxy-connection",
        ] {
            assert!(request_framing(&headers(&[(name, "x")])).is_err(), "{name}");
        }
        assert!(request_framing(&headers(&[("te", "gzip")])).is_err());
        assert_eq!(request_framing(&headers(&[("te", "Trailers")])), Ok(None));
        assert_eq!(request_framing(&headers(&[("accept", "*/*")])), Ok(None));
    }

    #[test]
    fn content_length_is_one_unsigned_decimal() {
        assert_eq!(
            request_framing(&headers(&[("content-length", "0")])),
            Ok(Some(0))
        );
        assert_eq!(
            request_framing(&headers(&[
                ("content-length", "42"),
                ("content-length", "42")
            ])),
            Ok(Some(42))
        );
        for bad in ["", "-1", "+1", "1 ", "0x10", "18446744073709551616"] {
            let field = HeaderValue::from_str(bad).expect("value");
            let mut map = HeaderMap::new();
            map.insert(header::CONTENT_LENGTH, field);
            assert!(request_framing(&map).is_err(), "{bad:?}");
        }
        assert!(
            request_framing(&headers(&[
                ("content-length", "1"),
                ("content-length", "2")
            ]))
            .is_err()
        );
    }

    #[test]
    fn alt_svc_names_the_udp_port() {
        assert_eq!(alt_svc(8443), "h3=\":8443\"; ma=86400");
    }
}
