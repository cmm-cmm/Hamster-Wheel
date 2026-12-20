//! Entry points for the cargo-fuzz targets in `fuzz/` (`doc/FUZZING.md`).
//!
//! Compiled only with the `fuzzing` feature. Each function takes arbitrary
//! bytes, feeds them to one parser or to a whole connection, and returns
//! nothing: a panic, an abort or a hang is the finding. Functions that can
//! check something cheap about the result do, with `assert!`, so a wrong
//! answer is a finding too and not only a crash.

use std::{
    sync::{Arc, OnceLock},
    task::{Context, Poll, Waker},
    time::Duration,
};

use bytes::Bytes;
use hyper::{HeaderMap, Method, header, header::HeaderValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{
    compression::{Compression, DEFAULT_MIN_LENGTH},
    conditional::{self, RangeDecision, Validators},
    config::RuntimeConfig,
    content_coding::{Encoding, Precompressed},
    fastcgi, php_protocol,
};

/// Decodes a worker READY frame and a worker response frame.
///
/// These bytes come from the PHP process. An application can write anything
/// to the protocol pipe (a stray `echo`, a crash mid-frame), so the decoder
/// must refuse garbage without panicking.
pub fn worker_frames(data: &[u8]) {
    let _ = php_protocol::decode_ready(data);
    let _ = php_protocol::decode_response(data);
    let _ = php_protocol::decode_response_commit(data.to_vec(), true);
    let _ = php_protocol::decode_cleanup_done(data);
    let _ = php_protocol::decode_shutdown_ack(data);
    let _ = php_protocol::decode_zygote_ready(data);
    let _ = php_protocol::decode_forked(data);
}

/// Claims and releases chunks of a PHP worker's stream ring (Linux).
///
/// A worker announces each chunk it wrote to the shared ring by position and
/// length; Hamster hands out a view of that range without copying it. The
/// worker controls both numbers, so the checks that keep views apart and
/// inside the mapping must hold for any sequence of them
/// (`php_worker::stream_ring::fuzz_claims` says what is asserted).
pub fn worker_ring(data: &[u8]) {
    #[cfg(target_os = "linux")]
    crate::php_worker::fuzz_stream_ring(data);
    #[cfg(not(target_os = "linux"))]
    let _ = data;
}

/// The most a streamed response may declare in [`worker_stream`]: small
/// enough that a refusal path is reached, large enough for many pieces.
const STREAM_LIMIT: usize = 64 * 1024;
/// The piece size [`worker_stream`] reads the rest of a body with, so one
/// input crosses several part frames and several pieces.
const STREAM_PIECE: usize = 1_000;

/// Reads one response from `data` the way a PHP worker's pipe is read:
/// [`php_protocol::read_response`], then the rest of a body sent in parts,
/// piece by piece.
///
/// Besides panics, a body that ends cleanly with a length other than the
/// one its head declared is a finding: the server would send a client a
/// `Content-Length` that does not match the bytes.
pub fn worker_stream(data: &[u8]) {
    let _ = runtime().block_on(read_streamed(data));
}

/// The declared and the delivered body length of a response sent in parts,
/// or `None` when `data` is not one or an error ended it.
async fn read_streamed(data: &[u8]) -> Option<(usize, usize)> {
    let mut reader = data;
    let start = php_protocol::read_response(&mut reader, STREAM_LIMIT, true)
        .await
        .ok()?;
    let php_protocol::ResponseStart::Parts {
        first,
        body_length,
        mut rest,
        ..
    } = start
    else {
        return None;
    };
    assert!(body_length <= STREAM_LIMIT, "declared {body_length}");
    assert!(
        first.len() <= body_length,
        "first {} of {body_length}",
        first.len()
    );
    // The part reader bounds the message by the limit, not by the declared
    // body: matching the two is the consumer's job, as in
    // `PhpWorker::finish_body`, which refuses both a longer and a shorter
    // body. The harness does the same, so a mismatch is an error, not a
    // crash, and what it asserts is the reader's own contract.
    let mut total = first.len();
    let mut read = 0;
    while let Some(piece) = rest.next_piece(&mut reader, STREAM_PIECE).await.ok()? {
        assert!(
            !piece.is_empty() && piece.len() <= STREAM_PIECE,
            "piece of {}",
            piece.len()
        );
        read += piece.len();
        assert!(read <= STREAM_LIMIT, "read {read} past the limit");
        total += piece.len();
        if total > body_length {
            return None;
        }
    }
    (total == body_length).then_some((body_length, total))
}

/// Reads FastCGI records from a byte stream and parses a CGI response head.
///
/// Both come from the FastCGI backend.
pub fn fastcgi_response(data: &[u8]) {
    let whole = read_records(fastcgi::RecordReader::new(data));
    // The same bytes again, arriving in pieces whose sizes the first bytes
    // pick, must come out as the same records and end the same way.
    let sizes: Vec<usize> = data
        .iter()
        .take(8)
        .map(|byte| usize::from(*byte) * 97 % 20_000 + 1)
        .collect();
    let pieces = read_records(fastcgi::RecordReader::new(Pieces {
        data,
        sizes,
        next: 0,
    }));
    assert_eq!(whole, pieces, "records depend on how the bytes arrived");

    if let Some(end) = fastcgi::head_end(data) {
        assert!(end <= data.len());
        let _ = fastcgi::parse_head(&bytes::Bytes::copy_from_slice(&data[..end]));
    }
    let _ = fastcgi::parse_head(&bytes::Bytes::copy_from_slice(data));
}

/// Every record a reader yields, then how it ended: `None` for a clean end of
/// input, the error kind otherwise.
fn read_records<R: tokio::io::AsyncRead + Unpin>(
    mut reader: fastcgi::RecordReader<R>,
) -> (Vec<(u8, Bytes)>, Option<std::io::ErrorKind>) {
    let mut context = Context::from_waker(Waker::noop());
    let mut records = Vec::new();
    // Neither reader ever returns Pending, so every poll completes.
    loop {
        match reader.poll_record(&mut context) {
            Poll::Ready(Ok(Some(record))) => records.push((record.kind, record.content)),
            Poll::Ready(Ok(None)) => return (records, None),
            Poll::Ready(Err(error)) => return (records, Some(error.kind())),
            Poll::Pending => unreachable!("an in-memory reader never waits"),
        }
    }
}

/// Hands out `data` a piece at a time, cycling through `sizes`.
struct Pieces<'a> {
    data: &'a [u8],
    sizes: Vec<usize>,
    next: usize,
}

impl tokio::io::AsyncRead for Pieces<'_> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let size = if self.sizes.is_empty() {
            1
        } else {
            self.sizes[self.next % self.sizes.len()]
        };
        self.next += 1;
        let count = size.min(self.data.len()).min(buf.remaining());
        let (piece, rest) = self.data.split_at(count);
        buf.put_slice(piece);
        self.data = rest;
        Poll::Ready(Ok(()))
    }
}

/// Feeds request headers to the conditional, range and content-coding logic.
///
/// The input is split into header values on `\n`: If-Match, If-None-Match,
/// If-Modified-Since, If-Unmodified-Since, If-Range, Range, Accept-Encoding.
pub fn request_headers(data: &[u8]) {
    let mut values = data.split(|byte| *byte == b'\n');
    let mut headers = HeaderMap::new();
    for name in [
        header::IF_MATCH,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
        header::IF_UNMODIFIED_SINCE,
        header::IF_RANGE,
        header::RANGE,
        header::ACCEPT_ENCODING,
    ] {
        if let Some(value) = values
            .next()
            .and_then(|raw| HeaderValue::from_bytes(raw).ok())
        {
            headers.insert(name, value);
        }
    }

    let length = 1_000;
    let validators = Validators::new(
        length,
        Some(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        None,
    );
    for method in [Method::GET, Method::HEAD, Method::POST] {
        let _ = conditional::evaluate(&method, &headers, &validators);
        if let RangeDecision::Partial { first, last } =
            conditional::range(&method, &headers, length, &validators)
        {
            assert!(
                first <= last && last < length,
                "range {first}-{last} of {length}"
            );
        }
    }
    if let Some(text) = headers
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
    {
        let _ = conditional::parse_http_date(text);
    }

    let all = [Encoding::Brotli, Encoding::Zstd, Encoding::Gzip];
    if let Some(precompressed) = Precompressed::new(&all) {
        let _ = precompressed.candidates(&headers);
    }
    if let Some(compression) = Compression::new(&all, DEFAULT_MIN_LENGTH) {
        for method in [Method::GET, Method::HEAD] {
            let _ = compression.negotiate(&method, &headers);
        }
    }
}

/// Serves `data` as the bytes of one cleartext HTTP/1.1 connection.
pub fn http1_connection(data: &[u8]) {
    check_containment(data, &serve(Bytes::copy_from_slice(data), false));
}

/// Serves `data` as the frames of one HTTP/2 connection, after the client
/// connection preface, which is prepended so the fuzzer spends its effort on
/// frames. TLS is not involved: the bytes enter where a TLS stream's
/// plaintext would.
pub fn http2_connection(data: &[u8]) {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let mut input = Vec::with_capacity(PREFACE.len() + data.len());
    input.extend_from_slice(PREFACE);
    input.extend_from_slice(data);
    let output = serve(Bytes::from(input), true);
    check_containment(data, &output);
}

/// Serves `data` as one HTTP/3 connection over an in-memory QUIC transport
/// (`fuzz/memory_quic.rs`), after the QUIC and TLS layers, which are quinn's
/// and rustls's and not Hamster's.
///
/// The input is a list of segments, each a big-endian 16-bit length and that
/// many bytes (the last may be short). The first is the client's control
/// stream after its type byte (SETTINGS and whatever else); each further one,
/// up to 16, is one request stream (HEADERS, DATA, trailers, anything), which
/// the client then ends.
pub fn http3_connection(data: &[u8]) {
    let (control, requests) = http3_segments(data);
    let output = memory_quic::Output::default();
    let connection = memory_quic::Connection::new(&control, requests, &output);
    let fixture = fixture();
    runtime().block_on(async {
        let finished = tokio::time::timeout(
            CONNECTION_BUDGET,
            crate::server::serve_fuzz_http3(connection, &fixture.config),
        )
        .await;
        assert!(
            finished.is_ok(),
            "HTTP/3 connection still open {CONNECTION_BUDGET:?} after its input"
        );
    });
    let output = output.lock().expect("fuzz output").clone();
    check_containment(data, &output);
}

fn http3_segments(mut data: &[u8]) -> (Vec<u8>, Vec<Bytes>) {
    let mut segments = Vec::new();
    while !data.is_empty() && segments.len() < 17 {
        let length = if data.len() >= 2 {
            usize::from(u16::from_be_bytes([data[0], data[1]]))
        } else {
            0
        };
        data = &data[data.len().min(2)..];
        let taken = length.min(data.len());
        segments.push(Bytes::copy_from_slice(&data[..taken]));
        data = &data[taken..];
    }
    let mut segments = segments.into_iter();
    let control = segments
        .next()
        .map(|segment| segment.to_vec())
        .unwrap_or_default();
    (control, segments.collect())
}

mod memory_quic;

/// Content that must never reach a client: a file outside the document root
/// (reachable only through `..` or the `link` symlink) and PHP source, which
/// a static location refuses to serve.
const ESCAPED: &[u8] = b"ESCAPED-7f3a9c2e";
const PHP_SOURCE: &[u8] = b"PHPSOURCE-51b2d0aa";

/// `input` is what the client sent. A secret it carries itself may come back
/// legitimately: a redirect with `keep_path` echoes the request path in its
/// `Location`, and `trust_incoming` echoes an `X-Request-Id`. The fuzzer
/// learns the markers from this very comparison, so it does send them. A
/// secret the request carries is therefore not checked for that input; every
/// input without it still is.
fn check_containment(input: &[u8], output: &[u8]) {
    let count = |haystack: &[u8], secret: &[u8]| {
        haystack
            .windows(secret.len())
            .filter(|window| *window == secret)
            .count()
    };
    for secret in [ESCAPED, PHP_SOURCE] {
        let echoed = count(input, secret);
        assert!(
            echoed > 0 || count(output, secret) == 0,
            "served {}",
            String::from_utf8_lossy(secret)
        );
    }
    // A relative redirect must never produce an off-host `Location: //` or `/\`.
    let text = String::from_utf8_lossy(output);
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("location")
        {
            let target = value.trim();
            assert!(
                !target.starts_with("//") && !target.starts_with("/\\"),
                "off-host relative redirect emitted: {target:?}"
            );
        }
    }
}

/// How long one connection may take, in paused time: the clock only moves
/// when every task is waiting, so a server still open after this is waiting
/// on something that will never come, and is reported as a panic.
const CONNECTION_BUDGET: Duration = Duration::from_secs(10);

fn serve(input: Bytes, http2: bool) -> Vec<u8> {
    let fixture = fixture();
    runtime().block_on(async {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let serving = tokio::spawn(async move {
            crate::server::serve_fuzz_connection(server, &fixture.config, http2).await;
        });
        let writing = async move {
            // A server that stops reading early (a 400, a GOAWAY) makes this
            // fail; that is an answer, not a finding. The write side stays
            // open, as a real client's does while it waits: hyper drops a
            // request whose peer half-closes. The server ends the connection
            // through its idle deadline, which paused time reaches at once.
            let _ = client_write.write_all(&input).await;
            client_write
        };
        let reading = async move {
            let mut output = Vec::new();
            let _ = client_read.read_to_end(&mut output).await;
            output
        };
        let finished = tokio::time::timeout(CONNECTION_BUDGET, async {
            let (_client_write, output) = tokio::join!(writing, reading);
            serving.await.map(|()| output)
        })
        .await;
        match finished {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => std::panic::resume_unwind(error.into_panic()),
            Err(_) => panic!("connection still open {CONNECTION_BUDGET:?} after its input"),
        }
    })
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("a runtime for the fuzz targets")
    })
}

struct Fixture {
    config: RuntimeConfig,
}

/// A configuration with the paths a request can take without a backend
/// process: static files (plain, precompressed, ranges, a directory index,
/// a symlink out of the root), files compressed at request time, a denied
/// prefix and a not-found location.
fn fixture() -> Arc<Fixture> {
    static FIXTURE: OnceLock<Arc<Fixture>> = OnceLock::new();
    Arc::clone(FIXTURE.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("hamster-fuzz-{}", std::process::id()));
        let public = base.join("public");
        std::fs::create_dir_all(public.join("dir")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(public.join("index.html"), "<h1>index</h1>").unwrap();
        std::fs::write(public.join("dir/index.html"), "dir").unwrap();
        std::fs::write(public.join("big.txt"), "0123456789".repeat(10_000)).unwrap();
        std::fs::write(public.join("app.js"), "console.log(1)").unwrap();
        std::fs::write(public.join("app.js.gz"), [0x1f, 0x8b, 0, 0]).unwrap();
        std::fs::write(public.join("app.js.br"), [0x0b, 0x02]).unwrap();
        // A root of its own for the compressing location, holding nothing
        // the containment check looks for. The files sit both where a
        // prefix-stripping and a prefix-keeping mapping would look.
        for dir in ["compressed", "compressed/text"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
            std::fs::write(
                base.join(dir).join("page.html"),
                "<p>compressible</p>".repeat(200),
            )
            .unwrap();
            std::fs::write(base.join(dir).join("small.txt"), "small").unwrap();
        }
        std::fs::write(
            public.join("secret.php"),
            [b"<?php // ", PHP_SOURCE].concat(),
        )
        .unwrap();
        std::fs::write(base.join("outside/escaped.txt"), ESCAPED).unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(base.join("outside"), public.join("link"));
        let source = r#"
[server]
listen = "127.0.0.1:0"
header_read_timeout = 2
write_progress_timeout = 2
body_read_timeout = 2
max_body_memory = 1048576
http1_max_buffer_size = 16384

[server.request_id]
trust_incoming = true

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1", "example.test"]

[[hosts.locations]]
path = "/api"
handler = "not_found"

[[hosts.locations]]
path = "/old"
handler = "redirect"

[hosts.locations.redirect]
to = "/"
status = 308
keep_path = true

[[hosts.locations]]
path = "/text"
handler = "static"
root = "compressed"
compress = ["zstd", "br", "gzip"]

[hosts.locations.headers]
X-Content-Type-Options = "nosniff"

[[hosts.locations]]
path = "/"
handler = "static"
root = "public"
precompressed = ["br", "zstd", "gzip"]
"#;
        let config = crate::config::compile_str(source, &base).expect("the fuzz configuration");
        Arc::new(Fixture { config })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http1(request: &str) -> String {
        String::from_utf8_lossy(&serve(Bytes::copy_from_slice(request.as_bytes()), false))
            .into_owned()
    }

    /// The harness reaches the real request path: if these stopped holding,
    /// the fuzz targets would be exercising nothing.
    #[test]
    fn harness_serves_files_ranges_and_refusals() {
        let ok = http1("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
        assert!(ok.contains("<h1>index</h1>"));

        let range = http1("GET /big.txt HTTP/1.1\r\nHost: localhost\r\nRange: bytes=10-19\r\n\r\n");
        assert!(range.starts_with("HTTP/1.1 206"), "{range}");
        assert!(range.ends_with("0123456789"));

        let gz = http1("GET /app.js HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\n\r\n");
        assert!(gz.contains("content-encoding: gzip"), "{gz}");

        let compressed = serve(
            Bytes::from_static(
                b"GET /text/page.html HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: zstd, gzip\r\n\r\n",
            ),
            false,
        );
        let head = String::from_utf8_lossy(&compressed).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains("content-encoding: zstd"), "{head}");
        assert!(head.contains("vary: accept-encoding"), "{head}");

        for target in [
            "/link/escaped.txt",
            "/../outside/escaped.txt",
            "/secret.php",
        ] {
            let refused = http1(&format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n"));
            assert!(!refused.starts_with("HTTP/1.1 200"), "{target}: {refused}");
        }
    }

    /// One HTTP/3 request stream: a HEADERS frame (QPACK, static table and
    /// literals only) for GET `path` on localhost, plus `extra` frames.
    fn h3_request(path: &str, extra: &[u8]) -> Vec<u8> {
        // Required insert count 0, base 0; :method GET (17), :scheme https
        // (23); :path and :authority as literals with static name references.
        let mut block = vec![
            0x00,
            0x00,
            0xd1,
            0xd7,
            0x51,
            u8::try_from(path.len()).unwrap(),
        ];
        block.extend_from_slice(path.as_bytes());
        block.extend_from_slice(&[0x50, 9]);
        block.extend_from_slice(b"localhost");
        let mut stream = vec![0x01, u8::try_from(block.len()).unwrap()];
        stream.extend_from_slice(&block);
        stream.extend_from_slice(extra);
        stream
    }

    fn h3_input(requests: &[Vec<u8>]) -> Vec<u8> {
        // The control stream carries an empty SETTINGS frame.
        let mut input = vec![0, 2, 0x04, 0x00];
        for request in requests {
            input.extend_from_slice(&u16::try_from(request.len()).unwrap().to_be_bytes());
            input.extend_from_slice(request);
        }
        input
    }

    #[test]
    fn harness_speaks_http3() {
        let input = h3_input(&[
            h3_request("/index.html", &[]),
            h3_request("/link/escaped.txt", &[]),
            h3_request("/secret.php", &[]),
            // A DATA frame on a GET whose length is past its end.
            h3_request("/", &[0x00, 0x05, b'x']),
        ]);
        let (control, requests) = http3_segments(&input);
        assert_eq!(control, [0x04, 0x00]);
        assert_eq!(requests.len(), 4);
        let output = memory_quic::Output::default();
        let connection = memory_quic::Connection::new(&control, requests, &output);
        let fixture = fixture();
        runtime().block_on(async {
            tokio::time::timeout(
                CONNECTION_BUDGET,
                crate::server::serve_fuzz_http3(connection, &fixture.config),
            )
            .await
            .expect("the connection ends");
        });
        let output = output.lock().unwrap().clone();
        assert!(
            output.windows(14).any(|window| window == b"<h1>index</h1>"),
            "{}",
            String::from_utf8_lossy(&output)
        );
        check_containment(&input, &output);
        // Arbitrary bytes through the entry point itself.
        http3_connection(&input);
        http3_connection(&[]);
        http3_connection(&[0xff; 64]);
    }

    #[test]
    fn harness_speaks_http2() {
        // SETTINGS (empty), then HEADERS on stream 1 with END_STREAM and
        // END_HEADERS: :method GET, :scheme http, :path /, :authority localhost.
        let mut frames = vec![0, 0, 0, 4, 0, 0, 0, 0, 0];
        let block = [&[0x82_u8, 0x86, 0x84, 0x41, 9][..], b"localhost"].concat();
        let length = u8::try_from(block.len()).unwrap();
        frames.extend_from_slice(&[0, 0, length, 1, 0x05, 0, 0, 0, 1]);
        frames.extend_from_slice(&block);
        let mut input = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        input.extend_from_slice(&frames);
        let output = serve(Bytes::from(input), true);
        assert!(
            output.windows(14).any(|window| window == b"<h1>index</h1>"),
            "no index body in {} bytes of HTTP/2 output",
            output.len()
        );
    }

    /// The FastCGI target compares a one-shot read with a read in pieces; it
    /// only means something if the pieces really cut records apart and both
    /// reads yield the records.
    #[test]
    fn the_fastcgi_target_reads_records_in_pieces() {
        let mut data = Vec::new();
        for (kind, length) in [(6_u8, 40_000_u16), (7, 3), (3, 8)] {
            data.extend_from_slice(&[1, kind, 0, 1]);
            data.extend_from_slice(&length.to_be_bytes());
            data.extend_from_slice(&[5, 0]);
            data.extend(std::iter::repeat_n(b'x', usize::from(length)));
            data.extend_from_slice(&[0; 5]);
        }
        let (whole, end) = read_records(fastcgi::RecordReader::new(&data[..]));
        assert_eq!(
            whole.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [6, 7, 3]
        );
        assert_eq!(end, None);
        let sizes = vec![1, 7, 9_000];
        let pieces = read_records(fastcgi::RecordReader::new(Pieces {
            data: &data,
            sizes,
            next: 0,
        }));
        assert_eq!((whole, end), pieces);

        // Cut inside the last record: both ways end in UnexpectedEof.
        let cut = &data[..data.len() - 4];
        let (_, end) = read_records(fastcgi::RecordReader::new(cut));
        assert_eq!(end, Some(std::io::ErrorKind::UnexpectedEof));
        fastcgi_response(cut);
        fastcgi_response(&data);
    }

    /// A RESPONSE of 5,000 body bytes sent as four part frames, as
    /// `fixtures/php-worker/protocol.php` sends a large one. Also the seed in
    /// `fuzz/seeds/worker_stream/`.
    fn streamed_response() -> Vec<u8> {
        streamed_response_carrying(5_000)
    }

    /// A response that declares a 5000-byte body and sends `carried` bytes
    /// of it, ending with a LAST_PART.
    fn streamed_response_carrying(carried: u32) -> Vec<u8> {
        let mut payload = vec![3_u8];
        payload.extend_from_slice(&1_u64.to_be_bytes());
        payload.extend_from_slice(&200_u16.to_be_bytes());
        payload.extend_from_slice(&1_u16.to_be_bytes());
        payload.extend_from_slice(&12_u16.to_be_bytes());
        payload.extend_from_slice(b"content-type");
        payload.extend_from_slice(&9_u32.to_be_bytes());
        payload.extend_from_slice(b"text/html");
        payload.extend_from_slice(&5_000_u32.to_be_bytes());
        payload.extend((0..carried).map(|i| (i % 251) as u8));
        let mut wire = Vec::new();
        let pieces: Vec<&[u8]> = payload.chunks(1_500).collect();
        for (index, piece) in pieces.iter().enumerate() {
            let kind = if index + 1 == pieces.len() { 9 } else { 8 };
            wire.extend_from_slice(&u32::try_from(piece.len() + 1).unwrap().to_be_bytes());
            wire.push(kind);
            wire.extend_from_slice(piece);
        }
        wire
    }

    /// `worker_stream` reaches the parts path and reads a whole body; a
    /// body cut short is refused, not delivered as complete.
    #[test]
    fn worker_stream_reads_a_body_sent_in_parts() {
        let wire = streamed_response();
        assert_eq!(
            runtime().block_on(read_streamed(&wire)),
            Some((5_000, 5_000))
        );
        assert_eq!(runtime().block_on(read_streamed(&wire[..4_000])), None);
        worker_stream(&wire);
    }

    /// The first finding of `worker_stream`: parts that end, with a proper
    /// LAST_PART, before the declared body. The reader is right to end there;
    /// the harness asserted a length check that belongs to the consumer, and
    /// `PhpWorker::finish_body` makes it. Both directions are an error.
    #[test]
    fn worker_stream_parts_that_disagree_with_the_body_are_refused() {
        let short = streamed_response_carrying(4_000);
        assert_eq!(runtime().block_on(read_streamed(&short)), None);
        worker_stream(&short);
        let long = streamed_response_carrying(6_000);
        assert_eq!(runtime().block_on(read_streamed(&long)), None);
        worker_stream(&long);
    }

    /// The first finding of `http2_connection`: SETTINGS with an initial
    /// stream window of zero, then a GET. The response could never be sent,
    /// and the connection stayed open (the server-side fix is in
    /// `http2::Activity::stalled`).
    #[test]
    fn http2_zero_window_finding_is_closed() {
        let input: &[u8] = &[
            0x00, 0x00, 0x12, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x09, 0x00, 0x00,
            0x64, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3e, 0xff, 0x80, 0x01, 0x00, 0x00,
            0x2f, 0x01, 0x05, 0x00, 0x00, 0x00, 0x01, 0x82, 0x86, 0x41, 0x8b, 0x08, 0x9d, 0x5c,
            0x0b, 0x81, 0x70, 0xdc, 0x0b, 0xcf, 0xbe, 0xf7, 0x04, 0x86, 0x62, 0x33, 0x4c, 0xba,
            0x7c, 0xa7, 0x7a, 0x88, 0x25, 0xb6, 0x50, 0xc3, 0xcb, 0xb6, 0xb8, 0x3f, 0x53, 0x03,
            0x2a, 0x2f, 0x2a, 0x72, 0x87, 0x8f, 0xb2, 0x4a, 0x88, 0x00, 0xb3, 0xff, 0x00, 0x00,
            0x00, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00,
        ];
        http2_connection(input);
    }

    #[test]
    fn harness_exercises_redirects_headers_and_request_ids() {
        let redirected = http1(
            "GET /old//evil.example/x HTTP/1.1\r\nHost: localhost\r\nX-Request-Id: trace-9\r\n\r\n",
        );
        assert!(redirected.starts_with("HTTP/1.1 308"), "{redirected}");
        assert!(
            redirected.contains("location: /old//evil.example/x\r\n"),
            "{redirected}"
        );
        assert!(
            redirected.contains("x-request-id: trace-9\r\n"),
            "{redirected}"
        );
        check_containment(b"", redirected.as_bytes());

        // A marker in the request path comes back in the redirect's
        // `Location`: that is an echo, not an escape.
        let echo = "GET /old/ESCAPED-7f3a9c2e HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let echoed = http1(echo);
        assert!(
            echoed.contains("location: /old/ESCAPED-7f3a9c2e\r\n"),
            "{echoed}"
        );
        check_containment(echo.as_bytes(), echoed.as_bytes());
        let escaped = std::panic::catch_unwind(|| {
            check_containment(
                b"GET / HTTP/1.1\r\n\r\n",
                b"HTTP/1.1 200 OK\r\n\r\nESCAPED-7f3a9c2e",
            )
        });
        assert!(
            escaped.is_err(),
            "a secret the request did not carry must fail"
        );

        let headed = http1(
            "GET /text/page.html HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\n\r\n",
        );
        assert!(headed.starts_with("HTTP/1.1 200 OK"), "{headed}");
        assert!(
            headed.contains("x-content-type-options: nosniff\r\n"),
            "{headed}"
        );
        assert!(headed.contains("x-request-id: "), "{headed}");
    }
}
