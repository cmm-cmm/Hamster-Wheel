use std::{
    borrow::Cow,
    fmt, io,
    net::{IpAddr, SocketAddr},
    ops::Range,
};

use bytes::{BufMut, Bytes};
use hyper::{HeaderMap, Method, Uri};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{response_body::WorkerBody, transport::Scheme};

pub(crate) const PROTOCOL_VERSION: u16 = 3;
pub(crate) const MAX_FRAME_LEN: usize = 8 * 1024 * 1024;
pub(crate) const MAX_HEADERS: usize = 128;

const READY: u8 = 1;
const REQUEST: u8 = 2;
const RESPONSE: u8 = 3;
const SHUTDOWN: u8 = 4;
const SHUTDOWN_ACK: u8 = 5;
/// A RESPONSE sent before the worker's per-request cleanup has run. Accepted
/// only from a pool configured with `respond_before_cleanup`; the worker stays
/// busy until the matching [`CLEANUP_DONE`].
const RESPONSE_BEFORE_CLEANUP: u8 = 6;
const CLEANUP_DONE: u8 = 7;
/// A piece of a message too large for one frame. Every piece but the last is
/// a PART; the last is a LAST_PART. The pieces' bytes after the kind byte,
/// joined in order, are the payload of one ordinary frame, so a RESPONSE of
/// any size up to `php.max_response_size` can cross the 8 MiB frame limit.
const PART: u8 = 8;
const LAST_PART: u8 = 9;
// php.prefork (Linux): the process that booted the application answers
// ZYGOTE_READY, then forks a worker for each FORK and answers FORKED.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const ZYGOTE_READY: u8 = 10;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FORK: u8 = 11;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FORKED: u8 = 12;
/// A response whose body follows in STREAM_CHUNK frames of any number, ended
/// by STREAM_END: the head, with any first bytes of the body, goes to the
/// client at once and each chunk as it arrives (SSE, token streaming). Only
/// a worker sends these, so the version stays 3.
const STREAM_HEAD: u8 = 13;
const STREAM_CHUNK: u8 = 14;
/// A streamed chunk written to the worker's stream ring (Linux): request ID,
/// position (u64) and length (u32); see `stream_ring` in php_worker.rs.
const STREAM_CHUNK_SHARED: u8 = 19;
const STREAM_END: u8 = 15;
/// Server to worker, only during a streamed response: the client has gone,
/// so the worker may stop producing. It still ends with STREAM_END.
const CANCEL: u8 = 16;
/// A RESPONSE whose body is not in the frame: its fields end at the body
/// length, and the body is that many bytes at the start of the worker's
/// shared body file (Linux; see `php_worker::shared_body`).
const RESPONSE_SHARED: u8 = 17;
/// RESPONSE_SHARED sent before cleanup, as RESPONSE_BEFORE_CLEANUP.
const RESPONSE_SHARED_BEFORE_CLEANUP: u8 = 18;
/// The largest body a RESPONSE_SHARED may declare. Hamster reads it in one
/// call on the connection's thread, about 0.2 ms at this size; larger
/// bodies come in frames.
pub(crate) const SHARED_BODY_LIMIT: usize = 2 * 1024 * 1024;
const HTTP_10: u8 = 1;
const HTTP_11: u8 = 2;
const HTTP_2: u8 = 3;
const HTTP_3: u8 = 4;
const SCHEME_HTTP: u8 = 1;
const SCHEME_HTTPS: u8 = 2;
const IPV4: u8 = 4;
const IPV6: u8 = 6;

#[derive(Debug)]
pub(crate) enum ProtocolError {
    Io(io::Error),
    Invalid(String),
    FrameTooLarge(usize),
    /// A message sent in parts grew past the pool's `php.max_response_size`.
    MessageTooLarge {
        length: usize,
        limit: usize,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "protocol I/O: {error}"),
            Self::Invalid(message) => write!(formatter, "invalid protocol: {message}"),
            Self::FrameTooLarge(length) => write!(
                formatter,
                "protocol frame is {length} bytes; maximum is {MAX_FRAME_LEN}"
            ),
            Self::MessageTooLarge { length, limit } => write!(
                formatter,
                "response reached {length} bytes; php.max_response_size is {limit}"
            ),
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Invalid(_) | Self::FrameTooLarge(_) | Self::MessageTooLarge { .. } => None,
        }
    }
}

impl From<io::Error> for ProtocolError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReadyFrame {
    pub pid: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorkerRequest {
    pub http_version: WorkerHttpVersion,
    /// The connection's trusted scheme, never derived from a request header.
    pub scheme: Scheme,
    pub peer_addr: SocketAddr,
    pub local_addr: SocketAddr,
    /// The request's own method, target and headers, moved from the HTTP
    /// request rather than copied: the frame encoder reads them in place, so
    /// a request costs no allocation per header on its way to the worker.
    pub method: Method,
    pub target: Uri,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// The request target as the client sent it. An origin-form target (the
/// usual case) is borrowed; only an absolute-form one is formatted.
fn request_target(target: &Uri) -> Cow<'_, str> {
    match target.path_and_query() {
        Some(path_and_query) if target.scheme().is_none() && target.authority().is_none() => {
            Cow::Borrowed(path_and_query.as_str())
        }
        _ => Cow::Owned(target.to_string()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerHttpVersion {
    Http10,
    Http11,
    /// Only over TLS with `server.tls.http2`. A worker library older than
    /// this code rejects the request frame, so enabling HTTP/2 requires the
    /// matching `protocol.php`.
    Http2,
    /// Only over QUIC with `server.tls.http3`, and likewise needs the
    /// matching `protocol.php`.
    Http3,
}

#[derive(Debug)]
pub(crate) struct WorkerResponse {
    pub request_id: u64,
    pub status: u16,
    /// Views into the payload the head arrived in, like `body`: a header
    /// becomes a `HeaderValue` without being copied.
    pub headers: Vec<(Bytes, Bytes)>,
    /// A view into the payload the response arrived in, so a large body is
    /// never copied out of it. Empty when `stream` carries the body.
    pub body: Bytes,
    /// The body of a response sent in parts, still arriving from the worker.
    pub stream: Option<WorkerBody>,
}

/// A frame write that failed, and how much of it reached the pipe first.
///
/// `transferred` is what makes the never-retry invariant decidable. A failure
/// at zero transferred bytes proves the peer cannot have seen any part of this
/// frame, so the job it carried never started. Any other count leaves open the
/// possibility that PHP read the frame and began work, and those are never
/// retried.
#[derive(Debug)]
pub(crate) struct FrameWriteError {
    pub source: ProtocolError,
    pub transferred: usize,
}

impl fmt::Display for FrameWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} after {} byte(s) written",
            self.source, self.transferred
        )
    }
}

pub(crate) async fn write_frame<W>(writer: &mut W, payload: &[u8]) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
{
    write_frame_tracked(writer, payload)
        .await
        .map_err(|error| error.source)
}

/// Writes a frame, reporting how many bytes were handed to the writer when it
/// fails. `write_all` cannot answer that question, so the length prefix and the
/// payload are written through one loop that counts its own progress.
pub(crate) async fn write_frame_tracked<W>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), FrameWriteError>
where
    W: AsyncWrite + Unpin,
{
    let too_large = |length: usize| FrameWriteError {
        source: ProtocolError::FrameTooLarge(length),
        transferred: 0,
    };
    if payload.len() > MAX_FRAME_LEN {
        return Err(too_large(payload.len()));
    }
    let length = u32::try_from(payload.len()).map_err(|_| too_large(payload.len()))?;
    write_parts_tracked(writer, &[&length.to_be_bytes()[..], payload]).await
}

/// Writes an encoded REQUEST frame, with the same failure accounting as
/// [`write_frame_tracked`].
pub(crate) async fn write_request_frame_tracked<W>(
    writer: &mut W,
    frame: &RequestFrame<'_>,
) -> Result<(), FrameWriteError>
where
    W: AsyncWrite + Unpin,
{
    write_parts_tracked(writer, &frame.parts()).await
}

/// Writes `parts` back to back and flushes. `write_all` cannot say how far it
/// got, so the parts go through one loop that counts its own progress.
///
/// The parts are handed over together as one vectored write. On a Linux
/// pipe that is one `writev`: PHP, blocked reading the frame, wakes once to
/// a whole frame instead of once for the head and again for a body or
/// payload written after it. A writer without vectored writes takes the
/// first part each time, as separate writes would. On Windows each `write`
/// on a Tokio child pipe is a round trip through the blocking pool, which
/// is why callers hand over as few parts as they can.
async fn write_parts_tracked<W>(writer: &mut W, parts: &[&[u8]]) -> Result<(), FrameWriteError>
where
    W: AsyncWrite + Unpin,
{
    let total: usize = parts.iter().map(|part| part.len()).sum();
    let mut transferred = 0_usize;
    while transferred < total {
        let mut skip = transferred;
        let mut slices = [io::IoSlice::new(&[]); MAX_WRITE_PARTS];
        let mut count = 0;
        for &part in parts {
            if skip >= part.len() {
                skip -= part.len();
                continue;
            }
            if count == MAX_WRITE_PARTS {
                break;
            }
            slices[count] = io::IoSlice::new(&part[skip..]);
            skip = 0;
            count += 1;
        }
        match writer.write_vectored(&slices[..count]).await {
            Ok(0) => {
                return Err(FrameWriteError {
                    source: ProtocolError::Io(io::Error::from(io::ErrorKind::WriteZero)),
                    transferred,
                });
            }
            Ok(written) => transferred += written,
            Err(error) => {
                return Err(FrameWriteError {
                    source: ProtocolError::Io(error),
                    transferred,
                });
            }
        }
    }
    writer.flush().await.map_err(|error| FrameWriteError {
        source: ProtocolError::Io(error),
        transferred,
    })?;
    Ok(())
}

/// The most parts one vectored write in [`write_parts_tracked`] carries;
/// every caller passes two.
const MAX_WRITE_PARTS: usize = 4;

pub(crate) async fn read_frame<R>(reader: &mut R) -> Result<Vec<u8>, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0_u8; 4];
    reader.read_exact(&mut length).await?;
    let length = checked_frame_length(length)?;
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

fn checked_frame_length(length: [u8; 4]) -> Result<usize, ProtocolError> {
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 {
        return Err(ProtocolError::Invalid("empty frame".to_owned()));
    }
    if length > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge(length));
    }
    Ok(length)
}

/// Reads a frame's length and its kind byte in one read, and returns the
/// kind and the length of the rest. An empty frame is an error either way;
/// the byte read past it is lost with the worker that sent it.
async fn read_frame_start<R>(reader: &mut R) -> Result<(u8, usize), ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut start = [0_u8; 5];
    reader.read_exact(&mut start).await?;
    let length = checked_frame_length([start[0], start[1], start[2], start[3]])?;
    Ok((start[4], length - 1))
}

/// Appends exactly `count` bytes from `reader` to `message`, writing them
/// straight into its spare capacity rather than through a separate buffer.
async fn read_appending<R>(
    reader: &mut R,
    message: &mut Vec<u8>,
    count: usize,
) -> Result<(), ProtocolError>
where
    R: AsyncRead + Unpin,
{
    message.reserve(count);
    let mut tail = message.limit(count);
    while tail.has_remaining_mut() {
        if reader.read_buf(&mut tail).await? == 0 {
            return Err(ProtocolError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
    }
    Ok(())
}

/// The full length a RESPONSE (or RESPONSE_BEFORE_CLEANUP) payload declares,
/// read from its head, when that head is whole in `prefix`.
fn declared_response_length(prefix: &[u8]) -> Option<usize> {
    let kind = *prefix.first()?;
    if kind != RESPONSE && kind != RESPONSE_BEFORE_CLEANUP {
        return None;
    }
    let mut decoder = Decoder::new(prefix);
    decoder.position = 1;
    decoder.u64().ok()?;
    decoder.u16().ok()?;
    let header_count = decoder.u16().ok()?;
    for _ in 0..header_count {
        decoder.bytes_u16().ok()?;
        decoder.bytes_u32().ok()?;
    }
    let body = decoder.u32().ok()? as usize;
    decoder.position.checked_add(body)
}

/// How much of a message sent in parts is read before its head is looked
/// for. The head of a RESPONSE is its status and headers, so this is almost
/// always enough, and more is read only for a head that is not.
const HEAD_CHUNK: usize = 64 * 1024;

/// The start of a response, as [`read_response`] found it.
pub(crate) enum ResponseStart {
    /// A response that fitted in one frame, read and decoded whole.
    Whole(WorkerResponse, ResponseCommit),
    /// A RESPONSE_SHARED: the head, with an empty body, and the length of
    /// the body waiting in the worker's shared body file. Only a Linux
    /// worker has the file; elsewhere it is refused as a protocol error.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Shared {
        head: WorkerResponse,
        commit: ResponseCommit,
        length: usize,
    },
    /// A response sent in parts: its head, with an empty body, the first
    /// bytes of the body, and the rest still in the pipe behind `rest`.
    Parts {
        head: WorkerResponse,
        commit: ResponseCommit,
        first: Bytes,
        body_length: usize,
        rest: PartReader,
    },
    /// A STREAM_HEAD: the head, with an empty body, and the first bytes of
    /// a body of unknown length whose chunks are still to come.
    Stream { head: WorkerResponse, first: Bytes },
}

/// Reads a response. One that fits in one frame is read and decoded whole,
/// exactly as [`decode_response_commit`] decodes it. One sent in
/// parts is read only up to its head, so the caller can pass its body on
/// piece by piece instead of holding all of it.
///
/// `limit` bounds the whole message; a response sent in parts that declares
/// more is refused before its body is read.
pub(crate) async fn read_response<R>(
    reader: &mut R,
    limit: usize,
    allow_before_cleanup: bool,
) -> Result<ResponseStart, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let (kind, rest) = read_frame_start(reader).await?;
    if kind == STREAM_HEAD {
        let mut payload = Vec::with_capacity(rest + 1);
        payload.push(kind);
        read_appending(reader, &mut payload, rest).await?;
        let mut decoder = Decoder::new(&payload);
        decoder.expect_kind(STREAM_HEAD, "STREAM_HEAD")?;
        let (head, body) = decode_response_fields(decoder)?;
        let payload = Bytes::from(payload);
        let first = payload.slice(body);
        return Ok(ResponseStart::Stream {
            head: head.with_body(&payload, Bytes::new()),
            first,
        });
    }
    if kind == RESPONSE_SHARED || kind == RESPONSE_SHARED_BEFORE_CLEANUP {
        let mut payload = Vec::with_capacity(rest + 1);
        payload.push(kind);
        read_appending(reader, &mut payload, rest).await?;
        let mut decoder = Decoder::new(&payload);
        let commit = if allow_before_cleanup && kind == RESPONSE_SHARED_BEFORE_CLEANUP {
            decoder.expect_kind(
                RESPONSE_SHARED_BEFORE_CLEANUP,
                "RESPONSE_SHARED_BEFORE_CLEANUP",
            )?;
            ResponseCommit::CleanupPending
        } else {
            decoder.expect_kind(RESPONSE_SHARED, "RESPONSE_SHARED")?;
            ResponseCommit::Complete
        };
        let (head, length) = decode_response_head(&mut decoder)?;
        decoder.finish()?;
        let limit = limit.min(SHARED_BODY_LIMIT);
        if length > limit {
            return Err(ProtocolError::MessageTooLarge { length, limit });
        }
        let payload = Bytes::from(payload);
        return Ok(ResponseStart::Shared {
            head: head.with_body(&payload, Bytes::new()),
            commit,
            length,
        });
    }
    if kind != PART && kind != LAST_PART {
        let mut payload = Vec::with_capacity(rest + 1);
        payload.push(kind);
        read_appending(reader, &mut payload, rest).await?;
        let (response, commit) = decode_response_commit(payload, allow_before_cleanup)?;
        return Ok(ResponseStart::Whole(response, commit));
    }
    let mut parts = PartReader::new(kind, rest, limit)?;
    let mut prefix = Vec::new();
    let total = loop {
        if let Some(total) = declared_response_length(&prefix) {
            break total;
        }
        if let Some(&kind) = prefix.first()
            && kind != RESPONSE
            && kind != RESPONSE_BEFORE_CLEANUP
        {
            // Not a response at all; say so in the usual words.
            decode_response_commit(prefix, allow_before_cleanup)?;
            return Err(ProtocolError::Invalid(
                "message sent in parts is not a response".to_owned(),
            ));
        }
        if !parts.read_into(reader, &mut prefix, HEAD_CHUNK).await? {
            if prefix.is_empty() {
                return Err(ProtocolError::Invalid(
                    "message sent in parts is empty".to_owned(),
                ));
            }
            let (response, commit) = decode_response_commit(prefix, allow_before_cleanup)?;
            return Ok(ResponseStart::Whole(response, commit));
        }
    };
    if total > limit {
        return Err(ProtocolError::MessageTooLarge {
            length: total,
            limit,
        });
    }
    if prefix.len() > total {
        return Err(ProtocolError::Invalid(format!(
            "parts carry more than the {total} bytes the response declares"
        )));
    }
    let mut decoder = Decoder::new(&prefix);
    let commit = if allow_before_cleanup && prefix[0] == RESPONSE_BEFORE_CLEANUP {
        decoder.expect_kind(RESPONSE_BEFORE_CLEANUP, "RESPONSE_BEFORE_CLEANUP")?;
        ResponseCommit::CleanupPending
    } else {
        decoder.expect_kind(RESPONSE, "RESPONSE")?;
        ResponseCommit::Complete
    };
    let (head, body_length) = decode_response_head(&mut decoder)?;
    let body_start = decoder.position;
    let prefix = Bytes::from(prefix);
    let first = prefix.slice(body_start..);
    Ok(ResponseStart::Parts {
        head: head.with_body(&prefix, Bytes::new()),
        commit,
        first,
        body_length,
        rest: parts,
    })
}

/// The unread rest of a message sent in parts, read piece by piece.
#[derive(Debug)]
pub(crate) struct PartReader {
    /// Bytes of the current part still in the pipe.
    left: usize,
    /// Whether the current part is the LAST_PART.
    last: bool,
    /// Bytes of the message read so far.
    read: usize,
    limit: usize,
}

impl PartReader {
    fn new(kind: u8, rest: usize, limit: usize) -> Result<Self, ProtocolError> {
        if rest > limit {
            return Err(ProtocolError::MessageTooLarge {
                length: rest,
                limit,
            });
        }
        Ok(Self {
            left: rest,
            last: kind == LAST_PART,
            read: 0,
            limit,
        })
    }

    /// Appends up to `max` more bytes of the message to `out`, and returns
    /// false once the message has ended.
    async fn read_into<R>(
        &mut self,
        reader: &mut R,
        out: &mut Vec<u8>,
        max: usize,
    ) -> Result<bool, ProtocolError>
    where
        R: AsyncRead + Unpin,
    {
        while self.left == 0 {
            if self.last {
                return Ok(false);
            }
            let (kind, rest) = read_frame_start(reader).await?;
            if kind != PART && kind != LAST_PART {
                return Err(ProtocolError::Invalid(format!(
                    "frame kind {kind} inside a message sent in parts"
                )));
            }
            let joined = self.read + rest;
            if joined > self.limit {
                return Err(ProtocolError::MessageTooLarge {
                    length: joined,
                    limit: self.limit,
                });
            }
            self.last = kind == LAST_PART;
            self.left = rest;
        }
        let count = self.left.min(max);
        read_appending(reader, out, count).await?;
        self.left -= count;
        self.read += count;
        Ok(true)
    }

    /// The next piece of the message, at most `max` bytes, or `None` once it
    /// has ended.
    pub(crate) async fn next_piece<R>(
        &mut self,
        reader: &mut R,
        max: usize,
    ) -> Result<Option<Bytes>, ProtocolError>
    where
        R: AsyncRead + Unpin,
    {
        let mut piece = Vec::new();
        if self.read_into(reader, &mut piece, max).await? {
            Ok(Some(Bytes::from(piece)))
        } else {
            Ok(None)
        }
    }
}

pub(crate) fn decode_ready(payload: &[u8]) -> Result<ReadyFrame, ProtocolError> {
    decode_ready_kind(payload, READY, "READY")
}

/// The READY of a prefork parent (`php.prefork`). A script that answers a
/// plain READY instead does not know how to fork its workers, and is told so.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn decode_zygote_ready(payload: &[u8]) -> Result<ReadyFrame, ProtocolError> {
    if payload.first() == Some(&READY) {
        return Err(ProtocolError::Invalid(
            "php.prefork is on but the worker script answered READY; it must call \
             hamster_ready() from the protocol.php shipped with this version"
                .to_owned(),
        ));
    }
    decode_ready_kind(payload, ZYGOTE_READY, "ZYGOTE_READY")
}

fn decode_ready_kind(payload: &[u8], kind: u8, name: &str) -> Result<ReadyFrame, ProtocolError> {
    let mut decoder = Decoder::new(payload);
    decoder.expect_kind(kind, name)?;
    let version = decoder.u16()?;
    if version != PROTOCOL_VERSION {
        return Err(ProtocolError::Invalid(format!(
            "unsupported {name} protocol version {version}"
        )));
    }
    let pid = decoder.u32()?;
    if pid == 0 {
        return Err(ProtocolError::Invalid(format!("{name} PID is zero")));
    }
    decoder.finish()?;
    Ok(ReadyFrame { pid })
}

/// Asks a prefork parent to fork a worker that connects to `socket`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn encode_fork(socket: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    let length = u16::try_from(socket.len())
        .map_err(|_| ProtocolError::Invalid("FORK socket path is too long".to_owned()))?;
    let mut output = Vec::with_capacity(3 + socket.len());
    output.push(FORK);
    push_u16(&mut output, length);
    output.extend_from_slice(socket);
    Ok(output)
}

/// The PID of the worker a prefork parent forked, or `None` when its fork failed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn decode_forked(payload: &[u8]) -> Result<Option<u32>, ProtocolError> {
    let mut decoder = Decoder::new(payload);
    decoder.expect_kind(FORKED, "FORKED")?;
    let pid = decoder.u32()?;
    decoder.finish()?;
    Ok((pid != 0).then_some(pid))
}

/// Bodies up to this size are copied into the frame's head, so the whole
/// frame reaches the pipe in one write. Larger ones are written from the
/// request's own buffer instead of being copied a second time.
///
/// On Windows each write on a Tokio child pipe is a blocking-pool round trip,
/// which costs more than copying a small body. A large body is the opposite
/// case: a second buffer of that size is a fresh allocation whose pages are
/// faulted in on every request. The boundary matches the 64 KiB pipe buffer.
const INLINE_BODY_LIMIT: usize = 64 * 1024;

/// A REQUEST frame ready for the pipe: the length prefix and every field up to
/// and including the body length in `head`, then the body bytes that were not
/// copied into it. Written back to back, the parts are exactly the bytes of
/// one length-prefixed frame; the split is invisible to the worker.
pub(crate) struct RequestFrame<'a> {
    head: Vec<u8>,
    body: &'a [u8],
}

impl RequestFrame<'_> {
    fn parts(&self) -> [&[u8]; 2] {
        [&self.head, self.body]
    }

    /// Bytes this frame puts on the pipe, length prefix included.
    pub(crate) fn wire_len(&self) -> usize {
        self.head.len() + self.body.len()
    }
}

pub(crate) fn encode_request_frame(
    request_id: u64,
    request: &WorkerRequest,
) -> Result<RequestFrame<'_>, ProtocolError> {
    if request.headers.len() > MAX_HEADERS {
        return Err(ProtocolError::Invalid(format!(
            "request has {} headers; maximum is {MAX_HEADERS}",
            request.headers.len()
        )));
    }
    let inline = request.body.len() <= INLINE_BODY_LIMIT;
    let method = request.method.as_str().as_bytes();
    let uri = request_target(&request.target);
    let path = request.target.path().as_bytes();
    let query = request.target.query().unwrap_or_default().as_bytes();
    // Fixed fields: kind, id, version, scheme, two endpoints of at most
    // 1 + 16 + 2 bytes, five length prefixes and the header count.
    let fields = request
        .headers
        .iter()
        .map(|(name, value)| 6 + name.as_str().len() + value.len())
        .sum::<usize>()
        + method.len()
        + uri.len()
        + path.len()
        + query.len()
        + if inline { request.body.len() } else { 0 };
    let mut payload = Vec::with_capacity(4 + 11 + 2 * 19 + 18 + 2 + fields);
    // The length prefix, filled in once the payload length is known.
    payload.extend_from_slice(&[0; 4]);
    payload.push(REQUEST);
    push_u64(&mut payload, request_id);
    payload.push(match request.http_version {
        WorkerHttpVersion::Http10 => HTTP_10,
        WorkerHttpVersion::Http11 => HTTP_11,
        WorkerHttpVersion::Http2 => HTTP_2,
        WorkerHttpVersion::Http3 => HTTP_3,
    });
    payload.push(match request.scheme {
        Scheme::Http => SCHEME_HTTP,
        Scheme::Https => SCHEME_HTTPS,
    });
    push_endpoint(&mut payload, request.peer_addr);
    push_endpoint(&mut payload, request.local_addr);
    push_bytes_u16(&mut payload, method, "method")?;
    push_bytes_u32(&mut payload, uri.as_bytes(), "URI")?;
    push_bytes_u32(&mut payload, path, "path")?;
    push_bytes_u32(&mut payload, query, "query")?;
    push_u16(
        &mut payload,
        u16::try_from(request.headers.len())
            .map_err(|_| ProtocolError::Invalid("too many request headers".to_owned()))?,
    );
    for (name, value) in &request.headers {
        push_bytes_u16(&mut payload, name.as_str().as_bytes(), "header name")?;
        push_bytes_u32(&mut payload, value.as_bytes(), "header value")?;
    }
    let body: &[u8] = if inline {
        push_bytes_u32(&mut payload, &request.body, "body")?;
        &[]
    } else {
        push_u32(
            &mut payload,
            u32::try_from(request.body.len()).map_err(|_| {
                ProtocolError::Invalid(format!("body length {} exceeds u32", request.body.len()))
            })?,
        );
        &request.body
    };
    let length = payload.len() - 4 + body.len();
    if length > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge(length));
    }
    let prefix = u32::try_from(length).map_err(|_| ProtocolError::FrameTooLarge(length))?;
    payload[..4].copy_from_slice(&prefix.to_be_bytes());
    Ok(RequestFrame {
        head: payload,
        body,
    })
}

/// The REQUEST payload without its length prefix, as one buffer.
#[cfg(test)]
pub(crate) fn encode_request(
    request_id: u64,
    request: &WorkerRequest,
) -> Result<Vec<u8>, ProtocolError> {
    let frame = encode_request_frame(request_id, request)?;
    let mut payload = frame.head[4..].to_vec();
    payload.extend_from_slice(frame.body);
    Ok(payload)
}

fn push_endpoint(output: &mut Vec<u8>, endpoint: SocketAddr) {
    match endpoint.ip() {
        IpAddr::V4(address) => {
            output.push(IPV4);
            output.extend_from_slice(&address.octets());
        }
        IpAddr::V6(address) => {
            output.push(IPV6);
            output.extend_from_slice(&address.octets());
        }
    }
    push_u16(output, endpoint.port());
}

#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn decode_response(payload: &[u8]) -> Result<WorkerResponse, ProtocolError> {
    let mut decoder = Decoder::new(payload);
    decoder.expect_kind(RESPONSE, "RESPONSE")?;
    let (head, body) = decode_response_fields(decoder)?;
    let payload = Bytes::copy_from_slice(payload);
    let body = payload.slice(body);
    Ok(head.with_body(&payload, body))
}

/// Whether the worker has finished its own work for the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResponseCommit {
    /// An ordinary RESPONSE: the worker may take the next request.
    Complete,
    /// RESPONSE_BEFORE_CLEANUP: the response is final, but the worker is busy
    /// until it sends CLEANUP_DONE for the same request.
    CleanupPending,
}

/// Decodes a RESPONSE, or with `allow_before_cleanup` also a
/// RESPONSE_BEFORE_CLEANUP. A worker that sends the early kind without the
/// pool asking for it is a protocol error, so the opt-in cannot be turned on
/// from the PHP side alone.
pub(crate) fn decode_response_commit(
    payload: Vec<u8>,
    allow_before_cleanup: bool,
) -> Result<(WorkerResponse, ResponseCommit), ProtocolError> {
    let mut decoder = Decoder::new(&payload);
    let commit = if allow_before_cleanup && payload.first() == Some(&RESPONSE_BEFORE_CLEANUP) {
        decoder.expect_kind(RESPONSE_BEFORE_CLEANUP, "RESPONSE_BEFORE_CLEANUP")?;
        ResponseCommit::CleanupPending
    } else {
        decoder.expect_kind(RESPONSE, "RESPONSE")?;
        ResponseCommit::Complete
    };
    let (head, body) = decode_response_fields(decoder)?;
    // The body is the payload's tail; keep it in place instead of copying.
    let payload = Bytes::from(payload);
    let body = payload.slice(body);
    Ok((head.with_body(&payload, body), commit))
}

/// A decoded response before its body is attached.
struct ResponseHead {
    request_id: u64,
    status: u16,
    /// Name and value ranges within the payload the head was decoded from.
    headers: Vec<(Range<usize>, Range<usize>)>,
}

impl ResponseHead {
    /// `payload` is the buffer the head was decoded from.
    fn with_body(self, payload: &Bytes, body: Bytes) -> WorkerResponse {
        WorkerResponse {
            request_id: self.request_id,
            status: self.status,
            headers: self
                .headers
                .into_iter()
                .map(|(name, value)| (payload.slice(name), payload.slice(value)))
                .collect(),
            body,
            stream: None,
        }
    }
}

/// Decodes CLEANUP_DONE and returns the request ID it closes.
pub(crate) fn decode_cleanup_done(payload: &[u8]) -> Result<u64, ProtocolError> {
    let mut decoder = Decoder::new(payload);
    decoder.expect_kind(CLEANUP_DONE, "CLEANUP_DONE")?;
    let request_id = decoder.u64()?;
    decoder.finish()?;
    Ok(request_id)
}

fn decode_response_fields(
    mut decoder: Decoder<'_>,
) -> Result<(ResponseHead, Range<usize>), ProtocolError> {
    let (head, length) = decode_response_head(&mut decoder)?;
    decoder.bytes(length)?;
    let end = decoder.position;
    decoder.finish()?;
    Ok((head, end - length..end))
}

/// Decodes a response's fields up to and including its body length.
fn decode_response_head(decoder: &mut Decoder<'_>) -> Result<(ResponseHead, usize), ProtocolError> {
    let request_id = decoder.u64()?;
    let status = decoder.u16()?;
    let header_count = decoder.u16()? as usize;
    if header_count > MAX_HEADERS {
        return Err(ProtocolError::Invalid(format!(
            "response has {header_count} headers; maximum is {MAX_HEADERS}"
        )));
    }
    let mut headers = Vec::with_capacity(header_count);
    for _ in 0..header_count {
        let name = decoder.range_u16()?;
        let value = decoder.range_u32()?;
        headers.push((name, value));
    }
    let length = decoder.u32()? as usize;
    Ok((
        ResponseHead {
            request_id,
            status,
            headers,
        },
        length,
    ))
}

/// What follows a STREAM_HEAD.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StreamFrame {
    Chunk(Bytes),
    /// A chunk in the worker's stream ring, at this position and length.
    Shared {
        position: u64,
        length: u64,
    },
    /// PROTOTYPE: the worker asks to write the body to the client itself.
    DirectWanted,
    /// It wrote this many bytes and has closed its copy of the socket.
    DirectDone(u64),
    End,
}

/// Reads the next frame of a streamed response for `request_id`: a
/// STREAM_CHUNK, whose data is a view into the frame, or STREAM_END.
/// Anything else, or another request's ID, is a protocol error.
pub(crate) async fn read_stream_frame<R>(
    reader: &mut R,
    request_id: u64,
) -> Result<StreamFrame, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let (kind, rest) = read_frame_start(reader).await?;
    if ![STREAM_CHUNK, STREAM_END, STREAM_CHUNK_SHARED, 20, 21].contains(&kind) {
        return Err(ProtocolError::Invalid(format!(
            "expected STREAM_CHUNK or STREAM_END, received {kind}"
        )));
    }
    let mut payload = Vec::with_capacity(rest + 1);
    payload.push(kind);
    read_appending(reader, &mut payload, rest).await?;
    let mut decoder = Decoder::new(&payload);
    decoder.position = 1;
    let id = decoder.u64()?;
    if id != request_id {
        return Err(ProtocolError::Invalid(format!(
            "stream frame for request {id} during request {request_id}"
        )));
    }
    if kind == STREAM_END {
        decoder.finish()?;
        return Ok(StreamFrame::End);
    }
    if kind == 20 {
        decoder.finish()?;
        return Ok(StreamFrame::DirectWanted);
    }
    if kind == 21 {
        let bytes = decoder.u64()?;
        decoder.finish()?;
        return Ok(StreamFrame::DirectDone(bytes));
    }
    if kind == STREAM_CHUNK_SHARED {
        let position = decoder.u64()?;
        let length = u64::from(decoder.u32()?);
        decoder.finish()?;
        return Ok(StreamFrame::Shared { position, length });
    }
    let start = decoder.position;
    Ok(StreamFrame::Chunk(Bytes::from(payload).slice(start..)))
}

pub(crate) fn encode_cancel(request_id: u64) -> [u8; 9] {
    let mut frame = [0_u8; 9];
    frame[0] = CANCEL;
    frame[1..].copy_from_slice(&request_id.to_be_bytes());
    frame
}

pub(crate) fn encode_shutdown() -> [u8; 1] {
    [SHUTDOWN]
}

pub(crate) fn decode_shutdown_ack(payload: &[u8]) -> Result<(), ProtocolError> {
    let mut decoder = Decoder::new(payload);
    decoder.expect_kind(SHUTDOWN_ACK, "SHUTDOWN_ACK")?;
    decoder.finish()
}

fn push_u16(output: &mut Vec<u8>, value: u16) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_u32(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_u64(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_bytes_u16(output: &mut Vec<u8>, value: &[u8], field: &str) -> Result<(), ProtocolError> {
    let length = u16::try_from(value.len()).map_err(|_| {
        ProtocolError::Invalid(format!("{field} length {} exceeds u16", value.len()))
    })?;
    push_u16(output, length);
    output.extend_from_slice(value);
    Ok(())
}

fn push_bytes_u32(output: &mut Vec<u8>, value: &[u8], field: &str) -> Result<(), ProtocolError> {
    let length = u32::try_from(value.len()).map_err(|_| {
        ProtocolError::Invalid(format!("{field} length {} exceeds u32", value.len()))
    })?;
    push_u32(output, length);
    output.extend_from_slice(value);
    Ok(())
}

struct Decoder<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> Decoder<'a> {
    const fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    fn expect_kind(&mut self, expected: u8, name: &str) -> Result<(), ProtocolError> {
        let actual = self.bytes(1)?[0];
        if actual != expected {
            return Err(ProtocolError::Invalid(format!(
                "expected {name} frame kind {expected}, received {actual}"
            )));
        }
        Ok(())
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, ProtocolError> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    /// Where the next u16-prefixed field lies in the input, consumed.
    fn range_u16(&mut self) -> Result<Range<usize>, ProtocolError> {
        let length = self.u16()? as usize;
        let start = self.position;
        self.bytes(length)?;
        Ok(start..start + length)
    }

    /// Where the next u32-prefixed field lies in the input, consumed.
    fn range_u32(&mut self) -> Result<Range<usize>, ProtocolError> {
        let length = self.u32()? as usize;
        let start = self.position;
        self.bytes(length)?;
        Ok(start..start + length)
    }

    fn bytes_u16(&mut self) -> Result<&'a [u8], ProtocolError> {
        let length = self.u16()? as usize;
        self.bytes(length)
    }

    fn bytes_u32(&mut self) -> Result<&'a [u8], ProtocolError> {
        let length = self.u32()? as usize;
        self.bytes(length)
    }

    fn bytes(&mut self, length: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self.position.checked_add(length).ok_or_else(|| {
            ProtocolError::Invalid("field length overflows address space".to_owned())
        })?;
        let value = self.input.get(self.position..end).ok_or_else(|| {
            ProtocolError::Invalid(format!(
                "truncated payload at byte {} while reading {length} bytes",
                self.position
            ))
        })?;
        self.position = end;
        Ok(value)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtocolError> {
        self.bytes(N)?
            .try_into()
            .map_err(|_| ProtocolError::Invalid("invalid integer width".to_owned()))
    }

    fn finish(self) -> Result<(), ProtocolError> {
        if self.position == self.input.len() {
            Ok(())
        } else {
            Err(ProtocolError::Invalid(format!(
                "{} trailing payload bytes",
                self.input.len() - self.position
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn decode_endpoint(decoder: &mut Decoder<'_>) -> SocketAddr {
        let family = decoder.bytes(1).unwrap()[0];
        let address = match family {
            IPV4 => IpAddr::V4(Ipv4Addr::from(decoder.array::<4>().unwrap())),
            IPV6 => IpAddr::V6(Ipv6Addr::from(decoder.array::<16>().unwrap())),
            _ => panic!("unexpected endpoint family"),
        };
        SocketAddr::new(address, decoder.u16().unwrap())
    }

    #[test]
    fn a_prefork_parent_announces_itself_with_its_own_ready_kind() {
        let mut frame = vec![ZYGOTE_READY];
        frame.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        frame.extend_from_slice(&4242u32.to_be_bytes());
        assert_eq!(decode_zygote_ready(&frame).unwrap().pid, 4242);

        // A script written for plain pipes cannot fork, so the error has to
        // name the call that fixes it rather than a bare kind mismatch.
        frame[0] = READY;
        let error = decode_zygote_ready(&frame).unwrap_err().to_string();
        assert!(error.contains("hamster_ready()"), "{error}");

        frame[0] = ZYGOTE_READY;
        frame[1..3].copy_from_slice(&(PROTOCOL_VERSION + 1).to_be_bytes());
        assert!(decode_zygote_ready(&frame).is_err());

        let mut zero = vec![ZYGOTE_READY];
        zero.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        zero.extend_from_slice(&0u32.to_be_bytes());
        assert!(decode_zygote_ready(&zero).is_err());
        // A plain worker must not accept the parent's announcement either.
        let mut parent = vec![ZYGOTE_READY];
        parent.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        parent.extend_from_slice(&7u32.to_be_bytes());
        assert!(decode_ready(&parent).is_err());
    }

    #[test]
    fn fork_requests_carry_the_socket_path_and_answers_carry_the_pid() {
        assert_eq!(
            encode_fork(b"/tmp/w1.sock").unwrap(),
            [&[FORK, 0, 12][..], b"/tmp/w1.sock"].concat()
        );
        assert!(encode_fork(&vec![b'a'; usize::from(u16::MAX) + 1]).is_err());

        assert_eq!(
            decode_forked(&[FORKED, 0, 0, 0x10, 0x92]).unwrap(),
            Some(4242)
        );
        assert_eq!(decode_forked(&[FORKED, 0, 0, 0, 0]).unwrap(), None);
        assert!(decode_forked(&[FORKED, 0, 0, 1]).is_err());
        assert!(decode_forked(&[FORKED, 0, 0, 0, 1, 9]).is_err());
        assert!(decode_forked(&[READY, 0, 0, 0, 1]).is_err());
    }

    fn sample_request() -> WorkerRequest {
        WorkerRequest {
            http_version: WorkerHttpVersion::Http10,
            scheme: Scheme::Https,
            peer_addr: "127.0.0.2:43210".parse().unwrap(),
            local_addr: "[2001:db8::1]:8080".parse().unwrap(),
            method: Method::POST,
            target: Uri::from_static("/echo?q=a%0Ab"),
            headers: {
                let mut headers = HeaderMap::new();
                headers.append("x-repeat", hyper::header::HeaderValue::from_static("one"));
                // A tab and obs-text: the widest a header value can be.
                headers.append(
                    "x-repeat",
                    hyper::header::HeaderValue::from_bytes(b"two\t\xffthree").unwrap(),
                );
                headers
            },
            body: vec![0, 10, 13, 255],
        }
    }

    #[test]
    fn request_target_matches_the_formatted_uri_it_replaces() {
        // Before targets were borrowed, the frame carried `Uri::to_string()`.
        for target in [
            "/",
            "/a/b?c=d",
            "/a?",
            "/a?b?c",
            "/%E2%9C%93?q=%20",
            "*",
            "http://example.com",
            "http://example.com/a?b",
            "https://user@example.com:8443/x",
            "example.com:443",
        ] {
            let uri: Uri = target.parse().unwrap();
            assert_eq!(request_target(&uri), uri.to_string(), "{target}");
        }
        assert!(matches!(
            request_target(&Uri::from_static("/a?b")),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn request_encoding_is_binary_safe_and_preserves_repeated_headers() {
        let request = sample_request();
        let encoded = encode_request(7, &request).unwrap();
        let mut decoder = Decoder::new(&encoded);
        decoder.expect_kind(REQUEST, "REQUEST").unwrap();
        assert_eq!(decoder.u64().unwrap(), 7);
        assert_eq!(decoder.bytes(1).unwrap(), [HTTP_10]);
        assert_eq!(decoder.bytes(1).unwrap(), [SCHEME_HTTPS]);
        assert_eq!(decode_endpoint(&mut decoder), request.peer_addr);
        assert_eq!(decode_endpoint(&mut decoder), request.local_addr);
        assert_eq!(decoder.bytes_u16().unwrap(), b"POST");
        assert_eq!(decoder.bytes_u32().unwrap(), b"/echo?q=a%0Ab");
        assert_eq!(decoder.bytes_u32().unwrap(), b"/echo");
        assert_eq!(decoder.bytes_u32().unwrap(), b"q=a%0Ab");
        let header_count = decoder.u16().unwrap();
        assert_eq!(header_count, 2);
        for expected in [&b"one"[..], b"two\t\xffthree"] {
            assert_eq!(decoder.bytes_u16().unwrap(), b"x-repeat");
            assert_eq!(decoder.bytes_u32().unwrap(), expected);
        }
        assert_eq!(decoder.bytes_u32().unwrap(), request.body);
        decoder.finish().unwrap();
        assert!(encoded.windows(4).any(|bytes| bytes == [0, 10, 13, 255]));
    }

    #[test]
    fn request_frame_is_one_length_prefixed_frame_whether_or_not_the_body_is_copied() {
        // Either side of the inline limit, the bytes on the pipe must be
        // exactly what `read_frame` expects: a prefix giving the length of the
        // rest, then the payload. Only where the body comes from may differ.
        for size in [
            0,
            1,
            INLINE_BODY_LIMIT - 1,
            INLINE_BODY_LIMIT,
            INLINE_BODY_LIMIT + 1,
            1024 * 1024,
        ] {
            let request = WorkerRequest {
                body: (0..size).map(|index| index as u8).collect(),
                ..sample_request()
            };
            let frame = encode_request_frame(9, &request).unwrap();
            let wire = frame.parts().concat();
            let length = u32::from_be_bytes(wire[..4].try_into().unwrap()) as usize;
            assert_eq!(length, wire.len() - 4, "body {size}");
            assert_eq!(
                wire[4..],
                encode_request(9, &request).unwrap(),
                "body {size}"
            );

            let mut decoder = Decoder::new(&wire[4..]);
            decoder.expect_kind(REQUEST, "REQUEST").unwrap();
            assert_eq!(decoder.u64().unwrap(), 9);
            decoder.bytes(2).unwrap();
            decode_endpoint(&mut decoder);
            decode_endpoint(&mut decoder);
            decoder.bytes_u16().unwrap();
            for _ in 0..3 {
                decoder.bytes_u32().unwrap();
            }
            for _ in 0..decoder.u16().unwrap() {
                decoder.bytes_u16().unwrap();
                decoder.bytes_u32().unwrap();
            }
            assert_eq!(decoder.bytes_u32().unwrap(), request.body, "body {size}");
            decoder.finish().unwrap();

            if size > INLINE_BODY_LIMIT {
                // The large body is not copied a second time.
                assert!(frame.head.len() < 1024, "body {size}");
                assert_eq!(frame.body.as_ptr(), request.body.as_ptr());
            } else {
                // A small frame leaves in a single write.
                assert!(frame.body.is_empty(), "body {size}");
            }
        }
    }

    fn framed(kind: u8, piece: &[u8]) -> Vec<u8> {
        let mut frame = u32::try_from(piece.len() + 1)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        frame.push(kind);
        frame.extend_from_slice(piece);
        frame
    }

    /// What [`read_response`] and the pieces after it gave.
    struct Read {
        response: WorkerResponse,
        commit: ResponseCommit,
        /// Whether the body came in pieces after the head.
        streamed: bool,
        piece_lengths: Vec<usize>,
        body: Vec<u8>,
    }

    /// Reads a response and, when it came in parts, all of its body, as the
    /// worker task does.
    async fn read_all<R>(reader: &mut R, limit: usize, allow: bool) -> Result<Read, ProtocolError>
    where
        R: AsyncRead + Unpin,
    {
        match read_response(reader, limit, allow).await? {
            ResponseStart::Whole(response, commit) => {
                let body = response.body.to_vec();
                Ok(Read {
                    response,
                    commit,
                    streamed: false,
                    piece_lengths: Vec::new(),
                    body,
                })
            }
            ResponseStart::Parts {
                head,
                commit,
                first,
                body_length,
                mut rest,
            } => {
                let mut body = first.to_vec();
                let mut piece_lengths = vec![first.len()];
                while let Some(piece) = rest.next_piece(reader, 128 * 1024).await? {
                    piece_lengths.push(piece.len());
                    body.extend_from_slice(&piece);
                }
                if body.len() != body_length {
                    return Err(ProtocolError::Invalid(format!(
                        "parts end {} bytes into a {body_length}-byte body",
                        body.len()
                    )));
                }
                Ok(Read {
                    response: head,
                    commit,
                    streamed: true,
                    piece_lengths,
                    body,
                })
            }
            ResponseStart::Stream { .. } => {
                Err(ProtocolError::Invalid("unexpected stream".to_owned()))
            }
            ResponseStart::Shared { .. } => {
                Err(ProtocolError::Invalid("unexpected shared body".to_owned()))
            }
        }
    }

    fn stream_frame(kind: u8, id: u64, data: &[u8]) -> Vec<u8> {
        let mut payload = id.to_be_bytes().to_vec();
        payload.extend_from_slice(data);
        framed(kind, &payload)
    }

    #[tokio::test]
    async fn a_stream_is_its_head_with_first_bytes_then_chunks_until_its_end() {
        let mut head = large_response(6, 7);
        head[0] = STREAM_HEAD;
        let mut wire = framed(head[0], &head[1..]);
        wire.extend(stream_frame(STREAM_CHUNK, 6, b"data: 1\n\n"));
        wire.extend(stream_frame(STREAM_CHUNK, 6, b""));
        wire.extend(stream_frame(STREAM_END, 6, b""));
        let mut reader = &wire[..];

        let ResponseStart::Stream { head, first } =
            read_response(&mut reader, 1 << 20, false).await.unwrap()
        else {
            panic!("a STREAM_HEAD starts a stream");
        };
        assert_eq!((head.request_id, head.status), (6, 200));
        assert!(head.body.is_empty());
        assert_eq!(&first[..], &(0..7).map(|i| i as u8).collect::<Vec<_>>()[..]);
        assert_eq!(
            read_stream_frame(&mut reader, 6).await.unwrap(),
            StreamFrame::Chunk(Bytes::from_static(b"data: 1\n\n"))
        );
        assert_eq!(
            read_stream_frame(&mut reader, 6).await.unwrap(),
            StreamFrame::Chunk(Bytes::new())
        );
        assert_eq!(
            read_stream_frame(&mut reader, 6).await.unwrap(),
            StreamFrame::End
        );
        assert!(reader.is_empty());
    }

    #[tokio::test]
    async fn a_stream_frame_for_another_request_or_of_another_kind_is_an_error() {
        let wire = stream_frame(STREAM_CHUNK, 7, b"x");
        assert!(read_stream_frame(&mut &wire[..], 6).await.is_err());
        let wire = framed(RESPONSE, &large_response(6, 1)[1..]);
        assert!(read_stream_frame(&mut &wire[..], 6).await.is_err());
        let wire = stream_frame(STREAM_END, 6, b"extra");
        assert!(read_stream_frame(&mut &wire[..], 6).await.is_err());
        assert_eq!(encode_cancel(0x0102), [CANCEL, 0, 0, 0, 0, 0, 0, 1, 2]);
    }

    #[tokio::test]
    async fn a_shared_response_is_its_head_and_the_length_of_its_body() {
        let mut payload = large_response(3, 0);
        payload.truncate(payload.len() - 4);
        payload.extend_from_slice(&200_000_u32.to_be_bytes());
        payload[0] = RESPONSE_SHARED;
        let wire = framed(payload[0], &payload[1..]);
        let ResponseStart::Shared {
            head,
            commit,
            length,
        } = read_response(&mut &wire[..], 1 << 20, false).await.unwrap()
        else {
            panic!("RESPONSE_SHARED is a shared response");
        };
        assert_eq!((head.request_id, head.status, length), (3, 200, 200_000));
        assert!(head.body.is_empty());
        assert_eq!(commit, ResponseCommit::Complete);
        assert!(matches!(
            read_response(&mut &wire[..], 100_000, false).await,
            Err(ProtocolError::MessageTooLarge { .. })
        ));

        payload[0] = RESPONSE_SHARED_BEFORE_CLEANUP;
        let wire = framed(payload[0], &payload[1..]);
        assert!(read_response(&mut &wire[..], 1 << 20, false).await.is_err());
        let Ok(ResponseStart::Shared { commit, .. }) =
            read_response(&mut &wire[..], 1 << 20, true).await
        else {
            panic!("allowed before cleanup");
        };
        assert_eq!(commit, ResponseCommit::CleanupPending);

        // A body inside the frame is not a shared response.
        let mut payload = large_response(3, 5);
        payload[0] = RESPONSE_SHARED;
        let wire = framed(payload[0], &payload[1..]);
        assert!(read_response(&mut &wire[..], 1 << 20, false).await.is_err());
    }

    fn large_response(id: u64, body_len: usize) -> Vec<u8> {
        let mut response = vec![RESPONSE];
        push_u64(&mut response, id);
        push_u16(&mut response, 200);
        push_u16(&mut response, 1);
        push_u16(&mut response, 12);
        response.extend_from_slice(b"content-type");
        push_u32(&mut response, 9);
        response.extend_from_slice(b"text/html");
        push_u32(&mut response, u32::try_from(body_len).unwrap());
        response.extend((0..body_len).map(|i| (i % 251) as u8));
        response
    }

    fn in_parts(payload: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        let mut chunks = payload.chunks(MAX_FRAME_LEN - 1).peekable();
        while let Some(chunk) = chunks.next() {
            let kind = if chunks.peek().is_some() {
                PART
            } else {
                LAST_PART
            };
            wire.extend(framed(kind, chunk));
        }
        wire
    }

    #[tokio::test]
    async fn a_response_sent_in_parts_comes_as_its_head_then_its_body_in_pieces() {
        let body_len = MAX_FRAME_LEN * 2 + 12_345;
        let payload = large_response(5, body_len);
        let mut wire = in_parts(&payload);
        // An ordinary frame after it is read as its own message.
        wire.extend(framed(CLEANUP_DONE, &7_u64.to_be_bytes()));
        let mut reader = &wire[..];

        let read = read_all(&mut reader, 512 << 20, false).await.unwrap();
        assert!(read.streamed);
        assert_eq!(read.commit, ResponseCommit::Complete);
        assert_eq!(read.response.request_id, 5);
        assert_eq!(read.response.status, 200);
        assert_eq!(
            read.response.headers,
            [(
                Bytes::from_static(b"content-type"),
                Bytes::from_static(b"text/html")
            )]
        );
        assert!(read.response.body.is_empty());
        assert!(read.body == payload[payload.len() - body_len..]);
        // Only the head's first read and bounded pieces are ever held.
        assert!(read.piece_lengths[0] < HEAD_CHUNK);
        assert!(
            read.piece_lengths[1..]
                .iter()
                .all(|&n| n > 0 && n <= 128 * 1024)
        );

        let next = read_frame(&mut reader).await.unwrap();
        assert_eq!(decode_cleanup_done(&next).unwrap(), 7);
    }

    #[tokio::test]
    async fn a_response_in_one_frame_is_read_whole_and_its_body_is_not_copied() {
        let payload = large_response(9, 1000);
        let wire = framed(payload[0], &payload[1..]);
        let read = read_all(&mut &wire[..], 1 << 20, false).await.unwrap();
        assert!(!read.streamed);
        assert_eq!(read.response.request_id, 9);
        assert_eq!(read.body, payload[payload.len() - 1000..]);

        let body_at = payload.len() - 1000;
        let base = payload.as_ptr();
        let (response, _) = decode_response_commit(payload, false).unwrap();
        assert_eq!(
            response.body.as_ptr(),
            base.wrapping_add(body_at),
            "the body must be a view into the received payload"
        );
    }

    #[tokio::test]
    async fn a_response_before_cleanup_in_parts_is_accepted_only_when_asked_for() {
        let mut payload = large_response(4, MAX_FRAME_LEN + 10);
        payload[0] = RESPONSE_BEFORE_CLEANUP;
        let wire = in_parts(&payload);
        let read = read_all(&mut &wire[..], 512 << 20, true).await.unwrap();
        assert!(read.streamed);
        assert_eq!(read.commit, ResponseCommit::CleanupPending);
        assert!(matches!(
            read_all(&mut &wire[..], 512 << 20, false).await,
            Err(ProtocolError::Invalid(message)) if message.contains("expected RESPONSE")
        ));
    }

    #[tokio::test]
    async fn a_message_in_parts_fails_past_its_limit_or_with_a_foreign_frame() {
        // A head that declares more than the limit is refused before its body
        // is read, even when the parts that would carry it never come.
        let payload = large_response(1, MAX_FRAME_LEN * 3);
        let wire = in_parts(&payload);
        let first_part = MAX_FRAME_LEN + 4;
        assert!(matches!(
            read_response(&mut &wire[..first_part], MAX_FRAME_LEN * 2, false).await,
            Err(ProtocolError::MessageTooLarge { limit, .. }) if limit == MAX_FRAME_LEN * 2
        ));
        // So is a first part longer than the limit, before it is read.
        assert!(matches!(
            read_response(&mut &framed(PART, &[1; 100])[..4 + 1], 50, false).await,
            Err(ProtocolError::MessageTooLarge {
                length: 100,
                limit: 50
            })
        ));
        // And parts that run past the limit, whatever the head says.
        let mut claims_less = large_response(1, 10);
        let at = claims_less.len() - 14;
        claims_less[at..at + 4].copy_from_slice(&2_u32.to_be_bytes());
        let mut wire = framed(PART, &claims_less[..30]);
        wire.extend(framed(PART, &[0; 100]));
        assert!(matches!(
            read_all(&mut &wire[..], 120, false).await,
            Err(ProtocolError::MessageTooLarge { limit: 120, .. })
        ));

        let mut wire = framed(PART, &large_response(1, 10)[..30]);
        wire.extend(framed(RESPONSE, &[2; 10]));
        assert!(matches!(
            read_all(&mut &wire[..], 1000, false).await,
            Err(ProtocolError::Invalid(message)) if message.contains("inside a message")
        ));

        assert!(matches!(
            read_response(&mut &framed(LAST_PART, &[])[..], 1000, false).await,
            Err(ProtocolError::Invalid(message)) if message.contains("empty")
        ));
        assert!(matches!(
            read_response(&mut &framed(LAST_PART, &[CLEANUP_DONE; 9])[..], 1000, false).await,
            Err(ProtocolError::Invalid(message)) if message.contains("expected RESPONSE")
        ));
    }

    #[tokio::test]
    async fn parts_that_disagree_with_the_declared_length_are_an_error() {
        // A head that claims more than the parts carry: the body ends short.
        let mut claims_more = large_response(1, 10);
        let at = claims_more.len() - 14;
        claims_more[at..at + 4].copy_from_slice(&100_u32.to_be_bytes());
        assert!(matches!(
            read_all(&mut &framed(LAST_PART, &claims_more)[..], 1000, false).await,
            Err(ProtocolError::Invalid(message)) if message.contains("parts end")
        ));

        // A head that claims less than one read already holds.
        let mut claims_less = large_response(1, 10);
        let at = claims_less.len() - 14;
        claims_less[at..at + 4].copy_from_slice(&2_u32.to_be_bytes());
        assert!(matches!(
            read_all(&mut &framed(LAST_PART, &claims_less)[..], 1000, false).await,
            Err(ProtocolError::Invalid(message)) if message.contains("more than")
        ));

        // A head that is never whole is decoded as a whole message and fails.
        let short = large_response(1, 10);
        assert!(
            read_all(&mut &framed(LAST_PART, &short[..12])[..], 1000, false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_message_cut_short_inside_a_part_is_an_error() {
        let wire = in_parts(&large_response(3, MAX_FRAME_LEN + 10));
        for cut in [3, 5, 100, MAX_FRAME_LEN + 2, wire.len() - 1] {
            assert!(
                matches!(
                    read_all(&mut &wire[..cut], 512 << 20, false).await,
                    Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
                ),
                "cut at {cut}"
            );
        }
        assert!(matches!(
            read_response(&mut &[0, 0, 0, 0, RESPONSE][..], 100, false).await,
            Err(ProtocolError::Invalid(message)) if message == "empty frame"
        ));
        let frame = framed(CLEANUP_DONE, &7_u64.to_be_bytes());
        assert!(matches!(
            read_response(&mut &frame[..frame.len() - 1], 100, false).await,
            Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn request_frame_refuses_a_payload_over_the_frame_limit() {
        let request = WorkerRequest {
            body: vec![0; MAX_FRAME_LEN],
            ..sample_request()
        };
        assert!(matches!(
            encode_request_frame(1, &request),
            Err(ProtocolError::FrameTooLarge(length)) if length > MAX_FRAME_LEN
        ));
    }

    #[tokio::test]
    async fn split_request_frame_write_counts_bytes_across_both_parts() {
        let request = WorkerRequest {
            body: vec![7; INLINE_BODY_LIMIT + 1],
            ..sample_request()
        };
        let frame = encode_request_frame(3, &request).unwrap();
        let head = frame.head.len();

        // Failing inside the body still reports the whole head as handed over,
        // so the transaction is classified as possibly started.
        let error = write_request_frame_tracked(&mut FailingWriter { accept: head + 5 }, &frame)
            .await
            .expect_err("a writer that fails inside the body must fail");
        assert_eq!(error.transferred, head + 5);

        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let read = tokio::spawn(async move { read_frame(&mut reader).await.unwrap() });
        write_request_frame_tracked(&mut writer, &frame)
            .await
            .unwrap();
        assert_eq!(read.await.unwrap(), encode_request(3, &request).unwrap());
    }

    #[test]
    fn ready_rejects_every_version_except_v3() {
        // Version 2 is refused like any other: a v2 worker would read the
        // scheme byte as an address family and fail mid-request instead.
        for version in [0_u16, 1, 2, 4, u16::MAX] {
            let mut ready = vec![READY];
            push_u16(&mut ready, version);
            push_u32(&mut ready, 123);
            let error = decode_ready(&ready).expect_err("version mismatch must fail");
            assert!(error.to_string().contains(&format!("version {version}")));
        }

        let mut ready = vec![READY];
        push_u16(&mut ready, PROTOCOL_VERSION);
        push_u32(&mut ready, 123);
        assert_eq!(decode_ready(&ready).unwrap().pid, 123);
    }

    #[test]
    fn response_decoder_rejects_truncation_and_trailing_bytes() {
        let mut response = vec![RESPONSE];
        push_u64(&mut response, 1);
        push_u16(&mut response, 200);
        push_u16(&mut response, 0);
        push_u32(&mut response, 4);
        response.extend_from_slice(b"abc");
        assert!(decode_response(&response).is_err());

        response.push(b'd');
        response.push(0);
        assert!(decode_response(&response).is_err());
    }

    fn response_payload(kind: u8, id: u64) -> Vec<u8> {
        let mut response = vec![kind];
        push_u64(&mut response, id);
        push_u16(&mut response, 200);
        push_u16(&mut response, 0);
        push_u32(&mut response, 2);
        response.extend_from_slice(b"ok");
        response
    }

    #[test]
    fn response_before_cleanup_is_accepted_only_when_the_pool_asked_for_it() {
        let early = response_payload(RESPONSE_BEFORE_CLEANUP, 9);
        let (response, commit) = decode_response_commit(early.clone(), true).unwrap();
        assert_eq!(
            (response.request_id, commit),
            (9, ResponseCommit::CleanupPending)
        );
        assert_eq!(response.body, &b"ok"[..]);
        assert!(decode_response_commit(early.clone(), false).is_err());
        assert!(decode_response(&early).is_err());

        let ordinary = response_payload(RESPONSE, 9);
        for allowed in [false, true] {
            assert_eq!(
                decode_response_commit(ordinary.clone(), allowed).unwrap().1,
                ResponseCommit::Complete
            );
        }
    }

    #[test]
    fn cleanup_done_carries_exactly_one_request_id() {
        let mut done = vec![CLEANUP_DONE];
        push_u64(&mut done, 42);
        assert_eq!(decode_cleanup_done(&done).unwrap(), 42);
        assert!(decode_cleanup_done(&done[..5]).is_err());
        done.push(0);
        assert!(decode_cleanup_done(&done).is_err());
        assert!(decode_cleanup_done(&response_payload(RESPONSE, 42)).is_err());
    }

    #[tokio::test]
    async fn frame_reader_rejects_oversized_and_truncated_frames() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer
            .write_all(&((MAX_FRAME_LEN as u32) + 1).to_be_bytes())
            .await
            .unwrap();
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(ProtocolError::FrameTooLarge(_))
        ));

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&5_u32.to_be_bytes()).await.unwrap();
        writer.write_all(b"ab").await.unwrap();
        drop(writer);
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(ProtocolError::Io(_))
        ));
    }

    /// A writer that accepts a fixed number of bytes and then fails, so a
    /// partial frame write can be observed without a real pipe.
    struct FailingWriter {
        accept: usize,
    }

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            buffer: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            if self.accept == 0 {
                return std::task::Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
            }
            let written = buffer.len().min(self.accept);
            self.accept -= written;
            std::task::Poll::Ready(Ok(written))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn frame_write_reports_whether_any_byte_reached_the_peer() {
        // Nothing was transferred, so the peer provably never saw this frame.
        let error = write_frame_tracked(&mut FailingWriter { accept: 0 }, b"payload")
            .await
            .expect_err("a writer that refuses everything must fail");
        assert_eq!(error.transferred, 0);

        // The length prefix went out, so the peer may already have started
        // reading. This is exactly the case that must never be retried.
        let error = write_frame_tracked(&mut FailingWriter { accept: 4 }, b"payload")
            .await
            .expect_err("a writer that fails mid-frame must fail");
        assert_eq!(error.transferred, 4);

        let error = write_frame_tracked(&mut FailingWriter { accept: 6 }, b"payload")
            .await
            .expect_err("a writer that fails inside the payload must fail");
        assert_eq!(error.transferred, 6);

        let (mut writer, mut reader) = tokio::io::duplex(64);
        write_frame_tracked(&mut writer, b"payload").await.unwrap();
        assert_eq!(read_frame(&mut reader).await.unwrap(), b"payload");
    }
}
