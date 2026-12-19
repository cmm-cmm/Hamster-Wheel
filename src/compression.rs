//! Runtime response compression for a location that sets `compress`
//! (doc/COMPRESSION.md).
//!
//! Off unless configured. When on, a response is compressed only if the
//! client's `Accept-Encoding` allows one of the location's encodings, its
//! media type is textual, it is large enough, and nothing about it says it
//! must be sent as is: an existing `Content-Encoding`, a `Content-Range`,
//! `Cache-Control: no-transform`, or a status without content.
//!
//! A buffered body (PHP worker responses, short responses) is compressed in
//! one pass and keeps an exact `Content-Length`. A streaming body (static
//! files, FastCGI, the reverse proxy) is compressed frame by frame, each
//! frame flushed so the client receives what the backend has produced, and
//! is sent without `Content-Length`.
//!
//! A static location may also keep what it compressed (`compress_cache`): a
//! whole-file response carries its file's [`FileVersion`], and the copy
//! compressed for that version and encoding is reused until the file changes
//! or the bounded cache evicts it.

use std::{
    collections::HashMap,
    io::{self, Write},
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::{
    HeaderMap, Method, StatusCode,
    body::{Body, Frame, SizeHint},
    header::{
        ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
        CONTENT_TYPE, ETAG, HeaderValue, VARY,
    },
};

use crate::{
    content_coding::{Encoding, Precompressed},
    handler::{HandlerResponse, simple_response},
    response_body::ResponseBody,
    static_files::FileVersion,
};

/// The smallest body compressed when the length is known in advance.
pub const DEFAULT_MIN_LENGTH: u64 = 512;

/// `compress_cache` when a static location with `compress` leaves it out.
pub const DEFAULT_CACHE_BYTES: u64 = 8 * 1024 * 1024;
/// Largest `compress_cache`.
pub const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest file whose compressed copy is kept. A larger one is compressed as
/// it streams, every time, as without a cache.
pub const CACHE_FILE_LIMIT: u64 = 1024 * 1024;

/// Compressed copies of a static location's files, by file version and
/// encoding, at most `capacity` bytes of compressed output in all.
///
/// A copy is found only for the exact version it was made from, so a file
/// that changes is compressed afresh and its old copy simply ages out. When a
/// new copy does not fit, the least recently used copies leave first. A copy
/// larger than a quarter of the capacity is not kept.
#[derive(Debug)]
pub struct CompressCache {
    capacity: usize,
    state: Mutex<CacheState>,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<(FileVersion, Encoding), CacheEntry>,
    used: usize,
    clock: u64,
}

#[derive(Debug)]
struct CacheEntry {
    body: Bytes,
    used_at: u64,
}

impl CompressCache {
    pub fn new(capacity: u64) -> Self {
        Self {
            capacity: usize::try_from(capacity).unwrap_or(usize::MAX),
            state: Mutex::new(CacheState::default()),
        }
    }

    fn get(&self, key: &(FileVersion, Encoding)) -> Option<Bytes> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.clock += 1;
        let now = state.clock;
        let entry = state.entries.get_mut(key)?;
        entry.used_at = now;
        Some(entry.body.clone())
    }

    fn insert(&self, key: (FileVersion, Encoding), body: Bytes) {
        if body.len() > self.capacity / 4 {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(previous) = state.entries.remove(&key) {
            state.used -= previous.body.len();
        }
        while state.used + body.len() > self.capacity {
            let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used_at)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(evicted) = state.entries.remove(&oldest) {
                state.used -= evicted.body.len();
            }
        }
        state.clock += 1;
        let used_at = state.clock;
        state.used += body.len();
        state.entries.insert(key, CacheEntry { body, used_at });
    }

    /// Bytes of compressed output held, for tests.
    #[cfg(test)]
    fn used(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .used
    }
}

/// gzip level: zlib's scale, 1 (fast) to 9 (small).
const GZIP_LEVEL: u32 = 5;
/// zstd level 3 is the library's own default.
const ZSTD_LEVEL: i32 = 3;
/// Brotli quality 4 and a 4 MiB window: the usual choice for content that is
/// compressed on every request rather than once ahead of time.
const BROTLI_QUALITY: u32 = 4;
const BROTLI_WINDOW: u32 = 22;
/// Brotli's internal staging buffer.
const BROTLI_BUFFER: usize = 4_096;

/// A location's compression settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compression {
    encodings: Precompressed,
    min_length: u64,
}

impl Compression {
    /// `None` when `encodings` is empty, repeats one, or has more than three.
    pub fn new(encodings: &[Encoding], min_length: u64) -> Option<Self> {
        let encodings = Precompressed::new(encodings)?;
        if encodings.is_empty() {
            return None;
        }
        Some(Self {
            encodings,
            min_length,
        })
    }

    /// What the request allows, decided before the request is consumed.
    pub(crate) fn negotiate(self, method: &Method, headers: &HeaderMap) -> Negotiated {
        Negotiated {
            encoding: self.encodings.candidates(headers).next(),
            head: method == Method::HEAD,
            min_length: self.min_length,
        }
    }
}

/// The outcome of content negotiation for one request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Negotiated {
    encoding: Option<Encoding>,
    head: bool,
    min_length: u64,
}

impl Negotiated {
    /// Compresses `response` if every condition holds; otherwise returns it
    /// unchanged apart from `Vary`.
    pub(crate) async fn apply(
        self,
        response: HandlerResponse,
        cache: Option<&CompressCache>,
    ) -> HandlerResponse {
        let (mut parts, body) = response.into_parts();
        if !compressible_status(parts.status)
            || parts.headers.contains_key(CONTENT_ENCODING)
            || parts.headers.contains_key(CONTENT_RANGE)
            || !compressible_type(&parts.headers)
        {
            return HandlerResponse::from_parts(parts, body);
        }
        // The representation now depends on Accept-Encoding whether or not
        // this request gets it compressed, so caches must key on it.
        add_vary(&mut parts.headers);
        if no_transform(&parts.headers) {
            return HandlerResponse::from_parts(parts, body);
        }
        let Some(encoding) = self.encoding else {
            return HandlerResponse::from_parts(parts, body);
        };
        let known = declared_length(&parts.headers).or_else(|| body.size_hint().exact());
        if known.is_some_and(|length| length < self.min_length) {
            return HandlerResponse::from_parts(parts, body);
        }

        parts
            .headers
            .insert(CONTENT_ENCODING, HeaderValue::from_static(encoding.token()));
        // A compressed representation has its own bytes: byte ranges of the
        // identity form do not apply, and a strong validator would claim
        // byte equality. A weak one still answers If-None-Match.
        parts.headers.remove(ACCEPT_RANGES);
        weaken_etag(&mut parts.headers);

        if self.head {
            parts.headers.remove(CONTENT_LENGTH);
            return HandlerResponse::from_parts(parts, body);
        }
        if let Some(cache) = cache
            && let Some(version) = parts.extensions.get::<FileVersion>().copied()
            && known.is_some_and(|length| length <= CACHE_FILE_LIMIT)
        {
            let key = (version, encoding);
            let compressed = match cache.get(&key) {
                // The file's own body is dropped unread.
                Some(compressed) => compressed,
                None => {
                    let plain = match body.collect().await {
                        Ok(collected) => collected.to_bytes(),
                        // The file failed while being read; nothing is sent
                        // yet, so the client gets an error, not a short body.
                        Err(_) => {
                            return simple_response(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Internal Server Error",
                            );
                        }
                    };
                    match compress_all(encoding, &plain) {
                        Ok(compressed) => {
                            cache.insert(key, compressed.clone());
                            compressed
                        }
                        Err(_) => {
                            restore_identity(&mut parts.headers, plain.len());
                            return HandlerResponse::from_parts(
                                parts,
                                ResponseBody::buffered(plain),
                            );
                        }
                    }
                }
            };
            parts
                .headers
                .insert(CONTENT_LENGTH, HeaderValue::from(compressed.len()));
            return HandlerResponse::from_parts(parts, ResponseBody::buffered(compressed));
        }
        match body {
            ResponseBody::Buffered(full) => {
                let plain = match full.collect().await {
                    Ok(collected) => collected.to_bytes(),
                    Err(error) => match error {},
                };
                match compress_all(encoding, &plain) {
                    Ok(compressed) => {
                        parts
                            .headers
                            .insert(CONTENT_LENGTH, HeaderValue::from(compressed.len()));
                        HandlerResponse::from_parts(parts, ResponseBody::buffered(compressed))
                    }
                    Err(_) => {
                        // An encoder over memory cannot fail; if it ever did,
                        // the identity body is still correct to send.
                        restore_identity(&mut parts.headers, plain.len());
                        HandlerResponse::from_parts(parts, ResponseBody::buffered(plain))
                    }
                }
            }
            streaming => {
                parts.headers.remove(CONTENT_LENGTH);
                HandlerResponse::from_parts(
                    parts,
                    ResponseBody::compressed(CompressBody::new(streaming, encoding)),
                )
            }
        }
    }
}

fn compressible_status(status: StatusCode) -> bool {
    !(status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        ))
}

/// Textual media types, where compression pays. Images, video, archives and
/// fonts in compressed formats are already compressed.
fn compressible_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    kind == "text"
        || subtype.ends_with("+json")
        || subtype.ends_with("+xml")
        || matches!(
            essence.as_str(),
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/xml"
                | "application/wasm"
                | "application/x-ndjson"
        )
}

fn no_transform(headers: &HeaderMap) -> bool {
    headers.get_all(CACHE_CONTROL).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(',')
                .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"))
        })
    })
}

fn add_vary(headers: &mut HeaderMap) {
    let present = headers.get_all(VARY).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(',').any(|name| {
                let name = name.trim();
                name == "*" || name.eq_ignore_ascii_case("accept-encoding")
            })
        })
    });
    if !present {
        headers.append(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse().ok())
}

fn weaken_etag(headers: &mut HeaderMap) {
    let Some(value) = headers.get(ETAG) else {
        return;
    };
    if value.as_bytes().starts_with(b"W/") {
        return;
    }
    let mut weak = Vec::with_capacity(value.len() + 2);
    weak.extend_from_slice(b"W/");
    weak.extend_from_slice(value.as_bytes());
    match HeaderValue::from_bytes(&weak) {
        Ok(weak) => {
            headers.insert(ETAG, weak);
        }
        Err(_) => {
            headers.remove(ETAG);
        }
    }
}

fn restore_identity(headers: &mut HeaderMap, length: usize) {
    headers.remove(CONTENT_ENCODING);
    headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
}

/// One-pass compression of a complete body.
pub(crate) fn compress_all(encoding: Encoding, plain: &[u8]) -> io::Result<Bytes> {
    let mut encoder = Encoder::new(encoding, plain.len() / 2)?;
    encoder.write_all(plain)?;
    encoder.finish().map(Bytes::from)
}

enum Encoder {
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
    Zstd(zstd::stream::write::Encoder<'static, Vec<u8>>),
    Brotli(Box<brotli::CompressorWriter<Vec<u8>>>),
}

impl Encoder {
    fn new(encoding: Encoding, capacity: usize) -> io::Result<Self> {
        let output = Vec::with_capacity(capacity);
        Ok(match encoding {
            Encoding::Gzip => Self::Gzip(flate2::write::GzEncoder::new(
                output,
                flate2::Compression::new(GZIP_LEVEL),
            )),
            Encoding::Zstd => Self::Zstd(zstd::stream::write::Encoder::new(output, ZSTD_LEVEL)?),
            Encoding::Brotli => Self::Brotli(Box::new(brotli::CompressorWriter::new(
                output,
                BROTLI_BUFFER,
                BROTLI_QUALITY,
                BROTLI_WINDOW,
            ))),
        })
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Self::Gzip(encoder) => encoder.write_all(data),
            Self::Zstd(encoder) => encoder.write_all(data),
            Self::Brotli(encoder) => encoder.write_all(data),
        }
    }

    /// Emits everything written so far as a complete, decodable prefix.
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Gzip(encoder) => encoder.flush(),
            Self::Zstd(encoder) => encoder.flush(),
            Self::Brotli(encoder) => encoder.flush(),
        }
    }

    /// The bytes produced since the last call.
    fn take_output(&mut self) -> Vec<u8> {
        match self {
            Self::Gzip(encoder) => std::mem::take(encoder.get_mut()),
            Self::Zstd(encoder) => std::mem::take(encoder.get_mut()),
            Self::Brotli(encoder) => std::mem::take(encoder.get_mut()),
        }
    }

    fn finish(self) -> io::Result<Vec<u8>> {
        match self {
            Self::Gzip(encoder) => encoder.finish(),
            Self::Zstd(encoder) => encoder.finish(),
            Self::Brotli(encoder) => Ok(encoder.into_inner()),
        }
    }
}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Gzip(_) => "Encoder::Gzip",
            Self::Zstd(_) => "Encoder::Zstd",
            Self::Brotli(_) => "Encoder::Brotli",
        })
    }
}

/// A streaming body compressed frame by frame.
#[derive(Debug)]
pub(crate) struct CompressBody {
    inner: Box<ResponseBody>,
    encoder: Option<Encoder>,
    /// Trailers held back until the compressed stream is finished.
    trailers: Option<HeaderMap>,
    done: bool,
}

impl CompressBody {
    fn new(inner: ResponseBody, encoding: Encoding) -> Self {
        let (encoder, done) = match Encoder::new(encoding, 0) {
            Ok(encoder) => (Some(encoder), false),
            Err(_) => (None, true),
        };
        Self {
            inner: Box::new(inner),
            encoder,
            trailers: None,
            done,
        }
    }

    fn fail(&mut self, error: io::Error) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        self.encoder = None;
        self.trailers = None;
        self.done = true;
        Poll::Ready(Some(Err(error)))
    }

    /// Finishes the stream: the encoder's last bytes, then any trailers.
    fn finish(&mut self) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        if let Some(encoder) = self.encoder.take() {
            match encoder.finish() {
                Ok(tail) if !tail.is_empty() => {
                    return Poll::Ready(Some(Ok(Frame::data(Bytes::from(tail)))));
                }
                Ok(_) => {}
                Err(error) => return self.fail(error),
            }
        }
        self.done = true;
        Poll::Ready(
            self.trailers
                .take()
                .map(|trailers| Ok(Frame::trailers(trailers))),
        )
    }
}

impl Body for CompressBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        if this.encoder.is_none() || this.trailers.is_some() {
            return this.finish();
        }
        loop {
            match Pin::new(this.inner.as_mut()).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return this.finish(),
                Poll::Ready(Some(Err(error))) => return this.fail(error),
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => {
                        let Some(encoder) = this.encoder.as_mut() else {
                            return this.finish();
                        };
                        if let Err(error) = encoder.write_all(&data).and_then(|()| encoder.flush())
                        {
                            return this.fail(error);
                        }
                        let output = encoder.take_output();
                        if !output.is_empty() {
                            return Poll::Ready(Some(Ok(Frame::data(Bytes::from(output)))));
                        }
                    }
                    Err(frame) => {
                        if let Ok(trailers) = frame.into_trailers() {
                            this.trailers = Some(trailers);
                            return this.finish();
                        }
                    }
                },
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use http_body_util::BodyExt;
    use hyper::{Response, header::ACCEPT_ENCODING};

    use super::*;

    fn decode(encoding: Encoding, compressed: &[u8]) -> Vec<u8> {
        let mut plain = Vec::new();
        match encoding {
            Encoding::Gzip => {
                flate2::read::GzDecoder::new(compressed)
                    .read_to_end(&mut plain)
                    .expect("gzip decodes");
            }
            Encoding::Zstd => {
                zstd::stream::read::Decoder::new(compressed)
                    .expect("zstd decoder")
                    .read_to_end(&mut plain)
                    .expect("zstd decodes");
            }
            Encoding::Brotli => {
                brotli::Decompressor::new(compressed, 4_096)
                    .read_to_end(&mut plain)
                    .expect("brotli decodes");
            }
        }
        plain
    }

    fn settings() -> Compression {
        Compression::new(
            &[Encoding::Zstd, Encoding::Brotli, Encoding::Gzip],
            DEFAULT_MIN_LENGTH,
        )
        .expect("valid settings")
    }

    fn request(accept: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(accept) = accept {
            headers.insert(ACCEPT_ENCODING, HeaderValue::from_str(accept).unwrap());
        }
        headers
    }

    fn html(body: &str) -> HandlerResponse {
        Response::builder()
            .header(CONTENT_TYPE, "text/html; charset=UTF-8")
            .header(CONTENT_LENGTH, body.len())
            .body(ResponseBody::buffered(Bytes::from(body.to_owned())))
            .unwrap()
    }

    fn page() -> String {
        "<p>Hamster Wheel serves this paragraph again and again.</p>\n".repeat(64)
    }

    async fn run(
        accept: Option<&str>,
        method: Method,
        response: HandlerResponse,
    ) -> (hyper::http::response::Parts, Bytes) {
        let negotiated = settings().negotiate(&method, &request(accept));
        let (parts, body) = negotiated.apply(response, None).await.into_parts();
        let bytes = body.collect().await.expect("body").to_bytes();
        (parts, bytes)
    }

    #[tokio::test]
    async fn buffered_bodies_round_trip_in_every_encoding() {
        for (accept, encoding) in [
            ("gzip", Encoding::Gzip),
            ("br", Encoding::Brotli),
            ("zstd", Encoding::Zstd),
            ("gzip, br, zstd", Encoding::Zstd),
            ("gzip;q=1, br;q=0.5", Encoding::Gzip),
        ] {
            let (parts, bytes) = run(Some(accept), Method::GET, html(&page())).await;
            assert_eq!(
                parts.headers[CONTENT_ENCODING],
                encoding.token(),
                "{accept}"
            );
            assert_eq!(parts.headers[VARY], "Accept-Encoding");
            assert_eq!(
                parts.headers[CONTENT_LENGTH],
                bytes.len().to_string().as_str(),
                "{accept}"
            );
            assert!(bytes.len() < page().len() / 4, "{accept}: {}", bytes.len());
            assert_eq!(decode(encoding, &bytes), page().as_bytes(), "{accept}");
        }
    }

    #[tokio::test]
    async fn identity_when_the_client_accepts_none_of_the_encodings() {
        for accept in [None, Some("identity"), Some("deflate"), Some("gzip;q=0")] {
            let (parts, bytes) = run(accept, Method::GET, html(&page())).await;
            assert!(!parts.headers.contains_key(CONTENT_ENCODING), "{accept:?}");
            assert_eq!(parts.headers[VARY], "Accept-Encoding", "{accept:?}");
            assert_eq!(bytes, page().as_bytes());
        }
    }

    #[tokio::test]
    async fn small_binary_partial_and_encoded_responses_pass_through() {
        let (parts, _) = run(Some("gzip"), Method::GET, html("<p>short</p>")).await;
        assert!(!parts.headers.contains_key(CONTENT_ENCODING));

        let mut image = html(&page());
        image
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
        let (parts, _) = run(Some("gzip"), Method::GET, image).await;
        assert!(!parts.headers.contains_key(CONTENT_ENCODING));
        assert!(!parts.headers.contains_key(VARY));

        let mut partial = html(&page());
        *partial.status_mut() = StatusCode::PARTIAL_CONTENT;
        let (parts, _) = run(Some("gzip"), Method::GET, partial).await;
        assert!(!parts.headers.contains_key(CONTENT_ENCODING));

        let mut encoded = html(&page());
        encoded
            .headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
        let (parts, bytes) = run(Some("gzip"), Method::GET, encoded).await;
        assert_eq!(parts.headers[CONTENT_ENCODING], "br");
        assert_eq!(bytes, page().as_bytes());

        let mut no_transform = html(&page());
        no_transform.headers_mut().insert(
            CACHE_CONTROL,
            HeaderValue::from_static("public, no-transform"),
        );
        let (parts, _) = run(Some("gzip"), Method::GET, no_transform).await;
        assert!(!parts.headers.contains_key(CONTENT_ENCODING));
    }

    #[tokio::test]
    async fn validators_and_ranges_follow_the_compressed_representation() {
        let mut response = html(&page());
        response
            .headers_mut()
            .insert(ETAG, HeaderValue::from_static("\"abc\""));
        response
            .headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("Origin"));
        let (parts, _) = run(Some("gzip"), Method::GET, response).await;
        assert_eq!(parts.headers[ETAG], "W/\"abc\"");
        assert!(!parts.headers.contains_key(ACCEPT_RANGES));
        let vary: Vec<_> = parts.headers.get_all(VARY).iter().collect();
        assert_eq!(vary, ["Origin", "Accept-Encoding"]);
    }

    #[tokio::test]
    async fn head_announces_the_encoding_without_a_length() {
        let (parts, _) = run(Some("gzip"), Method::HEAD, html(&page())).await;
        assert_eq!(parts.headers[CONTENT_ENCODING], "gzip");
        assert!(!parts.headers.contains_key(CONTENT_LENGTH));
    }

    #[tokio::test]
    async fn streaming_bodies_flush_each_frame_and_carry_trailers() {
        for encoding in [Encoding::Gzip, Encoding::Brotli, Encoding::Zstd] {
            let chunks = ["first chunk of text ", "second chunk of text ", "third"];
            let mut trailers = HeaderMap::new();
            trailers.insert("x-done", HeaderValue::from_static("yes"));
            let frames: Vec<Result<Frame<Bytes>, io::Error>> = chunks
                .iter()
                .map(|chunk| Ok(Frame::data(Bytes::from_static(chunk.as_bytes()))))
                .chain(std::iter::once(Ok(Frame::trailers(trailers))))
                .collect();
            let inner = ResponseBody::test_frames(frames);
            let mut body = CompressBody::new(inner, encoding);

            // The first chunk is decodable on its own, before the stream ends.
            let first = body.frame().await.expect("frame").expect("ok");
            let first = first.into_data().expect("data");
            let mut prefix = Vec::new();
            match encoding {
                Encoding::Gzip => {
                    let mut decoder = flate2::write::GzDecoder::new(Vec::new());
                    decoder.write_all(&first).unwrap();
                    decoder.flush().unwrap();
                    prefix = decoder.get_ref().clone();
                }
                Encoding::Zstd => {
                    let mut decoder = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
                    decoder.write_all(&first).unwrap();
                    decoder.flush().unwrap();
                    prefix = decoder.get_ref().clone();
                }
                Encoding::Brotli => {
                    let mut decoder = brotli::DecompressorWriter::new(Vec::new(), 4_096);
                    decoder.write_all(&first).unwrap();
                    decoder.flush().unwrap();
                    prefix.extend_from_slice(decoder.get_ref());
                }
            }
            assert_eq!(prefix, chunks[0].as_bytes(), "{encoding:?}");

            let mut all = first.to_vec();
            let mut saw_trailers = false;
            while let Some(frame) = body.frame().await {
                let frame = frame.expect("ok");
                if frame.is_trailers() {
                    saw_trailers = true;
                    assert!(body.frame().await.is_none());
                    break;
                }
                assert!(!saw_trailers);
                all.extend_from_slice(&frame.into_data().expect("data"));
            }
            assert!(saw_trailers, "{encoding:?}");
            assert_eq!(
                decode(encoding, &all),
                chunks.concat().as_bytes(),
                "{encoding:?}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_length_responses_are_compressed_as_streams() {
        let frames: Vec<Result<Frame<Bytes>, io::Error>> =
            vec![Ok(Frame::data(Bytes::from(page())))];
        let response = Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(ResponseBody::test_frames(frames))
            .unwrap();
        let (parts, bytes) = run(Some("br"), Method::GET, response).await;
        assert_eq!(parts.headers[CONTENT_ENCODING], "br");
        assert!(!parts.headers.contains_key(CONTENT_LENGTH));
        assert_eq!(decode(Encoding::Brotli, &bytes), page().as_bytes());
    }

    #[test]
    fn media_types() {
        for (value, expected) in [
            ("text/html; charset=utf-8", true),
            ("TEXT/CSS", true),
            ("application/json", true),
            ("application/problem+json", true),
            ("image/svg+xml", true),
            ("application/javascript", true),
            ("image/png", false),
            ("application/octet-stream", false),
            ("application/zip", false),
            ("nonsense", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(value));
            assert_eq!(compressible_type(&headers), expected, "{value}");
        }
        assert!(!compressible_type(&HeaderMap::new()));
    }

    #[test]
    fn settings_reject_empty_and_repeated_lists() {
        assert!(Compression::new(&[], 0).is_none());
        assert!(Compression::new(&[Encoding::Gzip, Encoding::Gzip], 0).is_none());
    }

    fn versioned(body: &str, inode: u64) -> HandlerResponse {
        let mut response = html(body);
        response
            .extensions_mut()
            .insert(FileVersion::for_test(inode));
        response
    }

    async fn served(response: HandlerResponse, cache: &CompressCache) -> (HeaderMap, Vec<u8>) {
        let negotiated = settings().negotiate(&Method::GET, &request(Some("zstd")));
        let (parts, body) = negotiated.apply(response, Some(cache)).await.into_parts();
        let compressed = body.collect().await.unwrap().to_bytes();
        (parts.headers, compressed.to_vec())
    }

    #[tokio::test]
    async fn a_file_version_is_compressed_once_and_its_copy_reused() {
        let cache = CompressCache::new(DEFAULT_CACHE_BYTES);
        let first = page();
        let (headers, compressed) = served(versioned(&first, 1), &cache).await;
        assert_eq!(headers[CONTENT_ENCODING], "zstd");
        assert_eq!(headers[CONTENT_LENGTH], compressed.len().to_string());
        assert_eq!(decode(Encoding::Zstd, &compressed), first.as_bytes());
        assert_eq!(cache.used(), compressed.len());

        // The same version again: the cached copy is sent, whatever the body
        // handed over says, so the body was not compressed a second time.
        let other = first.replace("again", "AGAIN");
        let (headers, again) = served(versioned(&other, 1), &cache).await;
        assert_eq!(again, compressed);
        assert_eq!(headers[CONTENT_LENGTH], compressed.len().to_string());

        // Another version of the file is compressed from its own body.
        let (_, changed) = served(versioned(&other, 2), &cache).await;
        assert_eq!(decode(Encoding::Zstd, &changed), other.as_bytes());

        // A response without a version (any handler but a static one with a
        // cache) is compressed every time and never cached.
        let used = cache.used();
        let (_, plain) = served(html(&first), &cache).await;
        assert_eq!(decode(Encoding::Zstd, &plain), first.as_bytes());
        assert_eq!(cache.used(), used);
    }

    #[test]
    fn the_cache_keeps_to_its_capacity_and_drops_the_least_recent_first() {
        let cache = CompressCache::new(400);
        let key = |inode| (FileVersion::for_test(inode), Encoding::Gzip);
        cache.insert(key(1), Bytes::from(vec![1; 100]));
        cache.insert(key(2), Bytes::from(vec![2; 100]));
        cache.insert(key(3), Bytes::from(vec![3; 100]));
        assert!(cache.get(&key(1)).is_some(), "touch 1, so 2 is the oldest");
        cache.insert(key(4), Bytes::from(vec![4; 100]));
        assert_eq!(cache.used(), 400);
        cache.insert(key(5), Bytes::from(vec![5; 100]));
        assert_eq!(cache.used(), 400);
        assert!(cache.get(&key(2)).is_none(), "the least recently used left");
        assert!(cache.get(&key(1)).is_some());
        // More than a quarter of the capacity is never kept.
        cache.insert(key(6), Bytes::from(vec![6; 101]));
        assert!(cache.get(&key(6)).is_none());
        assert_eq!(cache.used(), 400);
        // The same key replaces its copy and its size.
        cache.insert(key(5), Bytes::from(vec![5; 10]));
        assert_eq!(cache.used(), 310);
    }
}
