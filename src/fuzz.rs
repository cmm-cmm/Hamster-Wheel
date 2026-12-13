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
}

/// Reads FastCGI records from a byte stream and parses a CGI response head.
///
/// Both come from the FastCGI backend.
pub fn fastcgi_response(data: &[u8]) {
    let mut reader = fastcgi::RecordReader::new(data);
    let mut context = Context::from_waker(Waker::noop());
    // A `&[u8]` reader never returns Pending, so every poll completes.
    while let Poll::Ready(Ok(Some(_))) = reader.poll_record(&mut context) {}

    if let Some(end) = fastcgi::head_end(data) {
        assert!(end <= data.len());
        let _ = fastcgi::parse_head(&data[..end]);
    }
    let _ = fastcgi::parse_head(data);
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
}

/// Serves `data` as the bytes of one cleartext HTTP/1.1 connection.
pub fn http1_connection(data: &[u8]) {
    check_containment(&serve(Bytes::copy_from_slice(data), false));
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
    check_containment(&serve(Bytes::from(input), true));
}

/// Content that must never reach a client: a file outside the document root
/// (reachable only through `..` or the `link` symlink) and PHP source, which
/// a static location refuses to serve.
const ESCAPED: &[u8] = b"ESCAPED-7f3a9c2e";
const PHP_SOURCE: &[u8] = b"PHPSOURCE-51b2d0aa";

fn check_containment(output: &[u8]) {
    for secret in [ESCAPED, PHP_SOURCE] {
        assert!(
            !output.windows(secret.len()).any(|window| window == secret),
            "served {}",
            String::from_utf8_lossy(secret)
        );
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
/// a symlink out of the root), a denied prefix and a not-found location.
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

        for target in [
            "/link/escaped.txt",
            "/../outside/escaped.txt",
            "/secret.php",
        ] {
            let refused = http1(&format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n"));
            assert!(!refused.starts_with("HTTP/1.1 200"), "{target}: {refused}");
        }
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
}
