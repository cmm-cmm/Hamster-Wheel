//! Path resolution on real directories, and the protocol against a scripted
//! FastCGI server behind a real Hamster listener. `tests/php_cgi.rs` runs the
//! same handler against `php-cgi` itself.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};

use super::{
    BEGIN_REQUEST, END_REQUEST, FastCgiAddress, FastCgiBackend, FastCgiConfig, KEEP_CONN, PARAMS,
    RecordReader, STDERR, STDIN, STDOUT, Target, record, resolve,
};
use crate::{
    config::HttpLimits,
    router::{Handler, HostRouter, LocationRouter, VirtualHost},
    server::serve_with_router,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A document root that removes itself.
struct Root {
    path: PathBuf,
}

impl Root {
    fn new(files: &[(&str, &str)]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hamster-fastcgi-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        for (name, content) in files {
            let file = path.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        std::fs::create_dir_all(&path).unwrap();
        Self {
            path: std::fs::canonicalize(&path).unwrap(),
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn target(root: &Root, uri_path: &str) -> Target {
    resolve(&root.path, "index.php", uri_path).unwrap()
}

fn script_of(target: Target) -> (String, String) {
    match target {
        Target::Script(script) => (script.script_name.clone(), script.path_info.clone()),
        other => panic!("expected a script, got {other:?}"),
    }
}

fn is_static(target: &Target) -> bool {
    matches!(target, Target::Static { .. })
}

// ----- Path resolution ------------------------------------------------------

#[test]
fn scripts_path_info_and_the_front_controller_resolve_as_a_php_server_would() {
    let root = Root::new(&[
        ("index.php", "front"),
        ("app.php", "app"),
        ("style.css", "css"),
        ("sub/index.php", "sub"),
        ("docs/index.html", "docs"),
    ]);
    assert_eq!(
        script_of(target(&root, "/")),
        ("/index.php".into(), String::new())
    );
    assert_eq!(
        script_of(target(&root, "/app.php")),
        ("/app.php".into(), String::new())
    );
    assert_eq!(
        script_of(target(&root, "/app.php/extra/path")),
        ("/app.php".into(), "/extra/path".into())
    );
    // A route the front controller owns.
    assert_eq!(
        script_of(target(&root, "/blog/2026/post")),
        ("/index.php".into(), String::new())
    );
    assert_eq!(
        script_of(target(&root, "/sub/")),
        ("/sub/index.php".into(), String::new())
    );
    assert!(is_static(&target(&root, "/docs/")));
    assert!(is_static(&target(&root, "/style.css")));
    // A named script that does not exist is not handed to the front controller.
    assert!(matches!(target(&root, "/missing.php"), Target::NotFound));
    assert!(matches!(
        target(&root, "/missing.php/extra"),
        Target::NotFound
    ));
}

#[test]
fn without_a_front_controller_an_unknown_path_is_not_found() {
    let root = Root::new(&[("style.css", "css")]);
    assert!(matches!(target(&root, "/anything"), Target::NotFound));
    assert!(matches!(target(&root, "/"), Target::NotFound));
}

#[test]
fn traversal_encoded_separators_nul_and_bad_encoding_are_refused() {
    let root = Root::new(&[("index.php", "front")]);
    for path in [
        "/../secret.php",
        "/%2e%2e/secret.php",
        "/a%2fb.php",
        "/a%5cb.php",
        "/a%00.php",
    ] {
        assert!(matches!(target(&root, path), Target::Forbidden), "{path}");
    }
    assert!(matches!(target(&root, "/%zz"), Target::BadRequest));
}

#[cfg(windows)]
#[test]
fn a_script_is_never_served_as_its_source_under_any_windows_spelling() {
    let root = Root::new(&[("index.php", "<?php secret"), ("app.php", "<?php app")]);
    for path in ["/APP.PHP", "/app.PHP"] {
        assert_eq!(
            script_of(target(&root, path)).0,
            "/app.php",
            "{path} runs the file the filesystem opens, named as it is stored"
        );
    }
    // The canonical root is a verbatim `\\?\` path, so Windows does not strip
    // trailing dots or spaces beneath it: these name no file and go to the
    // front controller. What matters is that none is served as source.
    for path in ["/app.php.", "/app.php%20", "/app.php.%20.", "/index.php."] {
        let resolved = target(&root, path);
        assert!(!is_static(&resolved), "{path} would send PHP source");
        assert_eq!(script_of(resolved).0, "/index.php", "{path}");
    }
    // Stream syntax is refused before the filesystem sees it.
    assert!(matches!(
        target(&root, "/app.php::$DATA"),
        Target::Forbidden
    ));
}

#[cfg(windows)]
#[test]
fn a_junction_out_of_the_root_is_forbidden_for_scripts_and_files() {
    let root = Root::new(&[("index.php", "front")]);
    let outside = Root::new(&[("secret.php", "<?php"), ("secret.txt", "secret")]);
    let link = root.path.join("linked");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&outside.path)
        .output()
        .unwrap();
    assert!(status.status.success(), "create junction: {status:?}");
    for path in [
        "/linked/secret.php",
        "/linked/secret.txt",
        "/linked/secret.php/info",
    ] {
        assert!(matches!(target(&root, path), Target::Forbidden), "{path}");
    }
    std::fs::remove_dir(&link).unwrap();
}

// ----- Protocol against a scripted server ----------------------------------

#[derive(Debug, Default)]
struct Received {
    params: HashMap<String, String>,
    stdin: Vec<u8>,
}

fn decode_params(bytes: &[u8]) -> HashMap<String, String> {
    fn length(bytes: &[u8], at: &mut usize) -> usize {
        if bytes[*at] < 128 {
            *at += 1;
            usize::from(bytes[*at - 1])
        } else {
            let value = u32::from_be_bytes(bytes[*at..*at + 4].try_into().unwrap()) & 0x7fff_ffff;
            *at += 4;
            value as usize
        }
    }
    let mut params = HashMap::new();
    let mut at = 0;
    while at < bytes.len() {
        let name_length = length(bytes, &mut at);
        let value_length = length(bytes, &mut at);
        let name = String::from_utf8(bytes[at..at + name_length].to_vec()).unwrap();
        at += name_length;
        let value = String::from_utf8(bytes[at..at + value_length].to_vec()).unwrap();
        at += value_length;
        params.insert(name, value);
    }
    params
}

/// Reads BEGIN_REQUEST and PARAMS, and STDIN too when asked.
async fn receive(stream: &mut TcpStream, read_stdin: bool) -> Received {
    let mut reader = RecordReader::new(stream);
    let begin = reader.next().await.unwrap().unwrap();
    assert_eq!(begin.kind, BEGIN_REQUEST);
    assert_eq!(
        &begin.content[..3],
        &[0, 1, 0],
        "responder role, no keep-conn"
    );
    let mut params = Vec::new();
    loop {
        let record = reader.next().await.unwrap().unwrap();
        assert_eq!(record.kind, PARAMS);
        if record.content.is_empty() {
            break;
        }
        params.extend_from_slice(&record.content);
    }
    let mut received = Received {
        params: decode_params(&params),
        stdin: Vec::new(),
    };
    if read_stdin {
        loop {
            let record = reader.next().await.unwrap().unwrap();
            assert_eq!(record.kind, STDIN);
            if record.content.is_empty() {
                break;
            }
            received.stdin.extend_from_slice(&record.content);
        }
    }
    received
}

fn records(parts: &[(u8, &[u8])], end: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (kind, content) in parts {
        for chunk in content.chunks(super::MAX_CONTENT) {
            record(*kind, chunk, &mut out);
        }
    }
    if end {
        record(END_REQUEST, &[0, 0, 0, 0, 0, 0, 0, 0], &mut out);
    }
    out
}

struct Server {
    address: SocketAddr,
    backend: Arc<FastCgiBackend>,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
    _root: Root,
}

impl Server {
    async fn start(servers: Vec<SocketAddr>, tweak: impl FnOnce(&mut FastCgiConfig)) -> Self {
        let root = Root::new(&[
            ("index.php", "front"),
            ("app.php", "app"),
            ("style.css", "body { color: red }"),
        ]);
        let mut config = FastCgiConfig {
            label: Arc::from("localhost/"),
            document_root: root.path.clone(),
            index: "index.php".to_owned(),
            servers: servers.into_iter().map(FastCgiAddress::from).collect(),
            concurrency: 1,
            connect_timeout: Duration::from_secs(5),
            response_timeout: Duration::from_secs(5),
            keep_connections: false,
            resolve_cache: Duration::ZERO,
        };
        tweak(&mut config);
        let backend = FastCgiBackend::new(config);
        let locations = Arc::new(
            LocationRouter::new(Vec::new(), Handler::fastcgi(Arc::clone(&backend))).unwrap(),
        );
        let router =
            HostRouter::new(vec![VirtualHost::new("localhost", locations).unwrap()]).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let limits = HttpLimits::for_test(
            64,
            Duration::from_secs(10),
            Duration::from_secs(10),
            64 * 1024,
        );
        let (shutdown, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_with_router(
            listener,
            Arc::new(router),
            limits,
            async {
                let _ = shutdown_rx.await;
            },
        ));
        Self {
            address,
            backend,
            shutdown: Some(shutdown),
            task,
            _root: root,
        }
    }

    async fn stop(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = tokio::time::timeout(Duration::from_secs(10), &mut self.task).await;
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    complete: bool,
}

impl Reply {
    fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

/// Sends a whole request and reads to EOF; `complete` is false when a
/// chunked body ended without its terminating chunk.
async fn exchange(address: SocketAddr, request: &[u8]) -> Reply {
    parse_reply(&raw_exchange(address, request).await)
}

async fn raw_exchange(address: SocketAddr, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut bytes = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut bytes))
        .await
        .expect("a reply within fifteen seconds");
    bytes
}

fn parse_reply(bytes: &[u8]) -> Reply {
    let end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no head in {:?}", String::from_utf8_lossy(bytes)));
    let head = std::str::from_utf8(&bytes[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let raw = &bytes[end + 4..];
    let chunked = headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("transfer-encoding") && value == "chunked");
    let (body, complete) = if chunked {
        dechunk(raw)
    } else {
        (raw.to_vec(), true)
    };
    Reply {
        status,
        headers,
        body,
        complete,
    }
}

fn dechunk(mut raw: &[u8]) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    loop {
        let Some(line) = raw.windows(2).position(|window| window == b"\r\n") else {
            return (body, false);
        };
        let size =
            usize::from_str_radix(std::str::from_utf8(&raw[..line]).unwrap().trim(), 16).unwrap();
        raw = &raw[line + 2..];
        if size == 0 {
            return (body, true);
        }
        if raw.len() < size + 2 {
            body.extend_from_slice(&raw[..raw.len().min(size)]);
            return (body, false);
        }
        body.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

async fn fake() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

#[tokio::test]
async fn cgi_variables_and_the_body_reach_the_backend_and_the_response_streams_back() {
    let (listener, backend_address) = fake().await;
    let server = Server::start(vec![backend_address], |_| {}).await;
    let body = vec![b'x'; 200_000];
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let received = receive(&mut stream, true).await;
        let reply = records(
            &[
                (STDOUT, b"Status: 201 Created\r\nSet-Cookie: a=1\r\n"),
                (STDERR, b"PHP Notice: something\n"),
                (
                    STDOUT,
                    b"Set-Cookie: b=2\r\nContent-Type: text/plain\r\nContent-Length: 99\r\nConnection: close\r\n\r\nhel",
                ),
                (STDOUT, b"lo"),
            ],
            true,
        );
        stream.write_all(&reply).await.unwrap();
        received
    });

    let mut request = format!(
        "POST /app.php/extra/path?x=1&y=%20 HTTP/1.1\r\nHost: localhost:8443\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nCookie: c=1\r\nCookie: d=2\r\nX-Repeat: one\r\nX-Repeat: two\r\nProxy: http://evil.test\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let reply = exchange(server.address, &request).await;
    let received = backend.await.unwrap();
    let param = |name: &str| received.params.get(name).map(String::as_str);

    assert_eq!(reply.status, 201);
    assert_eq!(reply.body, b"hello");
    assert!(reply.complete);
    assert_eq!(reply.all("set-cookie"), ["a=1", "b=2"]);
    assert_eq!(reply.all("content-type"), ["text/plain"]);
    // The backend claimed 99 bytes. Its length is never trusted; a response
    // that arrived whole is sent with the length Hamster actually counted.
    assert_eq!(
        reply.all("content-length"),
        ["5"],
        "the backend's length is not trusted"
    );

    assert_eq!(received.stdin, body);
    assert_eq!(param("REQUEST_METHOD"), Some("POST"));
    assert_eq!(param("REQUEST_URI"), Some("/app.php/extra/path?x=1&y=%20"));
    assert_eq!(param("QUERY_STRING"), Some("x=1&y=%20"));
    assert_eq!(param("SCRIPT_NAME"), Some("/app.php"));
    assert_eq!(param("PATH_INFO"), Some("/extra/path"));
    assert!(param("SCRIPT_FILENAME").unwrap().ends_with("app.php"));
    assert!(
        !param("SCRIPT_FILENAME").unwrap().starts_with(r"\\?\"),
        "PHP gets a plain path"
    );
    assert!(!param("DOCUMENT_ROOT").unwrap().starts_with(r"\\?\"));
    assert_eq!(param("CONTENT_LENGTH"), Some("200000"));
    assert_eq!(param("CONTENT_TYPE"), Some("application/octet-stream"));
    assert_eq!(param("HTTP_COOKIE"), Some("c=1; d=2"));
    assert_eq!(param("HTTP_X_REPEAT"), Some("one, two"));
    assert_eq!(param("HTTP_PROXY"), None, "httpoxy");
    assert_eq!(param("SERVER_NAME"), Some("localhost"));
    assert_eq!(param("HTTP_HOST"), Some("localhost:8443"));
    assert_eq!(param("REMOTE_ADDR"), Some("127.0.0.1"));
    assert_eq!(param("SERVER_PROTOCOL"), Some("HTTP/1.1"));
    assert_eq!(param("REQUEST_SCHEME"), Some("http"));
    assert_eq!(param("HTTPS"), None);
    assert_eq!(param("REDIRECT_STATUS"), Some("200"));
    assert_eq!(param("GATEWAY_INTERFACE"), Some("CGI/1.1"));
    server.stop().await;
}

async fn one_reply(listener: TcpListener, reply: Vec<u8>) {
    let (mut stream, _) = listener.accept().await.unwrap();
    receive(&mut stream, true).await;
    stream.write_all(&reply).await.unwrap();
}

const GET: &[u8] = b"GET /app.php HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

#[tokio::test]
async fn a_location_without_status_redirects_and_a_malformed_head_is_a_bad_gateway() {
    for (reply, status) in [
        (
            records(&[(STDOUT, b"Location: /elsewhere\r\n\r\n")], true),
            302,
        ),
        (
            records(&[(STDOUT, b"Content-Type: text/plain\n\nlf only")], true),
            200,
        ),
        (records(&[], true), 502),
        (
            records(&[(STDOUT, b"not a header line\r\n\r\n")], true),
            502,
        ),
        (records(&[(STDOUT, b"Status: 99x\r\n\r\n")], true), 502),
        (
            records(&[(STDOUT, b"Content-Type: text/plain\r\n")], true),
            502,
        ),
    ] {
        let (listener, address) = fake().await;
        let server = Server::start(vec![address], |_| {}).await;
        let backend = tokio::spawn(one_reply(listener, reply));
        let answer = exchange(server.address, GET).await;
        backend.await.unwrap();
        assert_eq!(answer.status, status, "{answer:?}");
        server.stop().await;
    }
}

#[tokio::test]
async fn a_head_larger_than_the_limit_is_a_bad_gateway() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |_| {}).await;
    let mut head = Vec::new();
    while head.len() <= super::MAX_RESPONSE_HEAD {
        head.extend_from_slice(b"X-Filler: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
    }
    let backend = tokio::spawn(one_reply(listener, records(&[(STDOUT, &head)], true)));
    let answer = exchange(server.address, GET).await;
    assert_eq!(answer.status, 502);
    backend.await.unwrap();
    assert_eq!(server.backend.snapshot().backend_failures, 1);
    server.stop().await;
}

#[tokio::test]
async fn a_silent_backend_is_a_gateway_timeout_and_frees_its_slot() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |config| {
        config.response_timeout = Duration::from_millis(500);
    })
    .await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, true).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(stream);
    });
    let started = Instant::now();
    let answer = exchange(server.address, GET).await;
    assert_eq!(answer.status, 504);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let snapshot = server.backend.snapshot();
    assert_eq!((snapshot.timeouts, snapshot.active_exchanges), (1, 0));
    backend.abort();
    server.stop().await;
}

#[tokio::test]
async fn shutdown_waits_for_a_started_silent_exchange_to_time_out_without_replay() {
    let (listener, address) = fake().await;
    let mut server = Server::start(vec![address], |config| {
        config.response_timeout = Duration::from_millis(400);
    })
    .await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, true).await;
        started_tx.send(()).unwrap();
        let _ = release_rx.await;
        assert!(
            tokio::time::timeout(Duration::from_millis(150), listener.accept())
                .await
                .is_err(),
            "a possibly executed request was replayed"
        );
    });
    let http = tokio::spawn(exchange(server.address, GET));
    started_rx.await.unwrap();

    let shutdown_started = Instant::now();
    server.shutdown.take().unwrap().send(()).unwrap();
    assert_eq!(http.await.unwrap().status, 504);
    tokio::time::timeout(Duration::from_secs(5), &mut server.task)
        .await
        .expect("server shutdown must converge after the response deadline")
        .unwrap()
        .unwrap();
    let shutdown_elapsed = shutdown_started.elapsed();
    assert_eq!(server.backend.snapshot().active_exchanges, 0);
    release_tx.send(()).unwrap();
    backend.await.unwrap();
    println!("silent endpoint: graceful shutdown completed in {shutdown_elapsed:?}");
}

#[test]
fn unicode_path_segments_never_panic_during_php_script_detection() {
    let root = Root::new(&[
        ("index.php", "front"),
        ("éabc", "ordinary"),
        ("é.php", "script"),
    ]);
    assert!(is_static(&target(&root, "/%C3%A9abc")));
    assert_eq!(script_of(target(&root, "/%C3%A9.php")).0, "/é.php");
}

#[tokio::test]
async fn a_started_request_is_not_replayed_to_another_endpoint_after_timeout() {
    let (first, first_address) = fake().await;
    let (second, second_address) = fake().await;
    let server = Server::start(vec![first_address, second_address], |config| {
        config.response_timeout = Duration::from_millis(250);
    })
    .await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = first.accept().await.unwrap();
        // This marks that the first endpoint received the complete request.
        receive(&mut stream, true).await;
        std::future::pending::<()>().await;
    });
    assert_eq!(exchange(server.address, GET).await.status, 504);
    // No second endpoint may see a request that may already have executed.
    assert!(
        tokio::time::timeout(Duration::from_millis(250), second.accept())
            .await
            .is_err()
    );
    assert_eq!(server.backend.snapshot().timeouts, 1);
    backend.abort();
    server.stop().await;
}

#[tokio::test]
async fn a_started_request_is_not_replayed_after_backend_disconnect() {
    let (first, first_address) = fake().await;
    let (second, second_address) = fake().await;
    let server = Server::start(vec![first_address, second_address], |_| {}).await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = first.accept().await.unwrap();
        receive(&mut stream, true).await;
        // The backend may already have committed a side effect. Closing now
        // cannot authorize a second execution on the other endpoint.
    });
    assert_eq!(exchange(server.address, GET).await.status, 502);
    backend.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), second.accept())
            .await
            .is_err()
    );
    assert_eq!(server.backend.snapshot().backend_failures, 1);
    let fresh = tokio::spawn(one_reply(
        second,
        records(&[(STDOUT, b"Status: 200 OK\r\n\r\nfresh")], true),
    ));
    let answer = exchange(server.address, GET).await;
    assert_eq!(
        (answer.status, answer.body.as_slice()),
        (200, &b"fresh"[..])
    );
    fresh.await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn a_stall_after_the_head_ends_the_body_at_the_response_timeout() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |config| {
        config.response_timeout = Duration::from_millis(500);
    })
    .await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, true).await;
        stream
            .write_all(&records(
                &[(STDOUT, b"Content-Type: text/plain\r\n\r\npartial")],
                false,
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(stream);
    });
    let answer = exchange(server.address, GET).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, b"partial");
    assert!(
        !answer.complete,
        "a stalled response must not look complete"
    );
    assert_eq!(server.backend.snapshot().active_exchanges, 0);
    backend.abort();
    server.stop().await;
}

#[tokio::test]
async fn a_backend_that_closes_mid_body_never_produces_a_complete_response() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |_| {}).await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, true).await;
        stream
            .write_all(&records(
                &[(STDOUT, b"Content-Type: text/plain\r\n\r\nhalf")],
                false,
            ))
            .await
            .unwrap();
    });
    let raw = raw_exchange(server.address, GET).await;
    backend.await.unwrap();
    // A close that has already arrived with the head is seen before anything
    // reaches the client, which then gets a 502. A later close fails the body
    // after commit: Hyper closes the connection and may not flush what it had
    // buffered, so the client can see nothing at all. Whatever it sees, a
    // response never looks complete.
    if !raw.is_empty() {
        let answer = parse_reply(&raw);
        if answer.status != 502 {
            assert_eq!(answer.status, 200);
            assert!(b"half".starts_with(&answer.body));
            assert!(!answer.complete);
        }
    }
    assert_eq!(server.backend.snapshot().backend_failures, 1);
    server.stop().await;
}

#[tokio::test]
async fn a_refused_connection_moves_to_the_next_server_and_all_refused_is_a_bad_gateway() {
    let dead = crate::test_ports::unused_outside_dynamic_range();
    let (listener, live) = fake().await;
    let server = Server::start(vec![dead, live], |_| {}).await;
    let backend = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            receive(&mut stream, true).await;
            stream
                .write_all(&records(&[(STDOUT, b"Status: 200 OK\r\n\r\nlive")], true))
                .await
                .unwrap();
        }
    });
    for _ in 0..3 {
        let answer = exchange(server.address, GET).await;
        assert_eq!((answer.status, answer.body.as_slice()), (200, &b"live"[..]));
    }
    backend.await.unwrap();
    assert!(server.backend.snapshot().connect_failures >= 1);
    server.stop().await;

    let server = Server::start(vec![dead], |_| {}).await;
    let answer = exchange(server.address, GET).await;
    assert_eq!(answer.status, 502);
    assert_eq!(server.backend.snapshot().active_exchanges, 0);
    server.stop().await;
}

#[tokio::test]
async fn operator_managed_endpoint_recovers_without_restarting_hamster() {
    let address = crate::test_ports::unused_outside_dynamic_range();
    let server = Server::start(vec![address], |_| {}).await;

    // A FastCGI endpoint is operator-owned: its absence must not prevent the
    // HTTP listener from starting, and a refused connect must not poison the
    // configured endpoint for later requests.
    assert_eq!(exchange(server.address, GET).await.status, 502);
    assert_eq!(server.backend.snapshot().active_exchanges, 0);

    let listener = TcpListener::bind(address).await.unwrap();
    let backend = tokio::spawn(one_reply(
        listener,
        records(&[(STDOUT, b"Status: 200 OK\r\n\r\nrecovered")], true),
    ));
    let answer = exchange(server.address, GET).await;
    assert_eq!(
        (answer.status, answer.body.as_slice()),
        (200, &b"recovered"[..])
    );
    backend.await.unwrap();
    assert_eq!(server.backend.snapshot().active_exchanges, 0);
    server.stop().await;
}

#[tokio::test]
async fn slots_bound_concurrency_and_a_request_that_cannot_get_one_is_refused() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |config| {
        config.connect_timeout = Duration::from_millis(500);
    })
    .await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, true).await;
        started_tx.send(()).unwrap();
        release_rx.await.unwrap();
        stream
            .write_all(&records(&[(STDOUT, b"Status: 200 OK\r\n\r\nslow")], true))
            .await
            .unwrap();
        // The refused request never reaches the backend.
        tokio::time::timeout(Duration::from_millis(500), listener.accept())
            .await
            .is_err()
    });
    let address = server.address;
    let holder = tokio::spawn(async move { exchange(address, GET).await });
    started_rx.await.unwrap();
    let refused = exchange(server.address, GET).await;
    assert_eq!(refused.status, 503);
    assert_eq!(refused.body, b"FastCGI Busy");
    release_tx.send(()).unwrap();
    assert_eq!(holder.await.unwrap().body, b"slow");
    assert!(backend.await.unwrap(), "only one exchange at a time");
    assert_eq!(server.backend.snapshot().busy_refusals, 1);
    server.stop().await;
}

#[cfg(windows)]
#[tokio::test]
async fn canceled_blocking_connect_keeps_its_slot_until_the_attempt_exits() {
    let root = Root::new(&[("index.php", "front")]);
    let backend = FastCgiBackend::new(FastCgiConfig {
        label: Arc::from("test/"),
        document_root: root.path.clone(),
        index: "index.php".to_owned(),
        servers: vec![FastCgiAddress::Tcp("127.0.0.1:32000".parse().unwrap())],
        concurrency: 1,
        connect_timeout: Duration::from_secs(1),
        response_timeout: Duration::from_secs(1),
        keep_connections: false,
        resolve_cache: Duration::ZERO,
    });
    let permit = Arc::clone(&backend.slots).acquire_owned().await.unwrap();
    backend
        .counters
        .active_exchanges
        .fetch_add(1, AtomicOrdering::AcqRel);
    let server = backend.claim_server(&[]).unwrap();
    let attempt = super::ConnectAttempt::new(
        &backend,
        server,
        super::ExchangePermit {
            backend: Arc::clone(&backend),
            _permit: permit,
        },
    );
    let claim = Arc::new(std::sync::Mutex::new(Some(attempt)));
    let worker_claim = Arc::clone(&claim);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = oneshot::channel();
    let pending = super::PendingConnect {
        claim,
        task: tokio::task::spawn_blocking(move || {
            let attempt = worker_claim.lock().unwrap().take().unwrap();
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(attempt);
            finished_tx.send(()).unwrap();
            None
        }),
    };
    started_rx.await.unwrap();
    drop(pending); // The closure has taken ownership, so abort cannot release it early.
    assert_eq!(backend.slots.available_permits(), 0);
    assert_eq!(backend.in_flight[0].load(AtomicOrdering::Acquire), 1);
    assert_eq!(backend.snapshot().active_exchanges, 1);
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), finished_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backend.slots.available_permits(), 1);
    assert_eq!(backend.in_flight[0].load(AtomicOrdering::Acquire), 0);
    assert_eq!(backend.snapshot().active_exchanges, 0);
}

#[cfg(windows)]
#[test]
fn queued_connect_timeout_and_cancellation_release_slots_before_blocking_pool_recovers() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.await.unwrap();

        let (listener, address) = fake().await;
        let root = Root::new(&[("index.php", "front")]);
        let backend = FastCgiBackend::new(FastCgiConfig {
            label: Arc::from("queued-connect/"),
            document_root: root.path.clone(),
            index: "index.php".to_owned(),
            servers: vec![FastCgiAddress::Tcp(address)],
            concurrency: 1,
            connect_timeout: Duration::from_millis(100),
            response_timeout: Duration::from_secs(1),
            keep_connections: false,
            resolve_cache: Duration::ZERO,
        });
        let permit = Arc::clone(&backend.slots).acquire_owned().await.unwrap();
        backend
            .counters
            .active_exchanges
            .fetch_add(1, AtomicOrdering::AcqRel);
        let server = backend.claim_server(&[]).unwrap();
        let attempt = super::ConnectAttempt::new(
            &backend,
            server,
            super::ExchangePermit {
                backend: Arc::clone(&backend),
                _permit: permit,
            },
        );
        let started = Instant::now();
        let outcome = super::connect_tcp(&backend, address, attempt).await;
        let waiter_elapsed = started.elapsed();
        assert!(matches!(outcome, super::ConnectOutcome::Detached(_)));

        // The queued closure has not started. A canceled waiter must revoke
        // it and release the claim without waiting for unrelated blockers.
        let timed_out_reclaimed = tokio::time::timeout(
            Duration::from_millis(250),
            Arc::clone(&backend.slots).acquire_owned(),
        )
        .await;
        let timeout_reclaim_elapsed = started.elapsed();
        assert_eq!(backend.blocking_connect_slots.available_permits(), 0);
        let Ok(permit) = timed_out_reclaimed else {
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            panic!("a timed-out queued connect retained the slot behind the blocker");
        };
        drop(permit);

        let permit = Arc::clone(&backend.slots).acquire_owned().await.unwrap();
        backend
            .counters
            .active_exchanges
            .fetch_add(1, AtomicOrdering::AcqRel);
        let server = backend.claim_server(&[]).unwrap();
        let attempt = super::ConnectAttempt::new(
            &backend,
            server,
            super::ExchangePermit {
                backend: Arc::clone(&backend),
                _permit: permit,
            },
        );
        let fallback_started = Instant::now();
        let fallback = super::connect_tcp(&backend, address, attempt).await;
        let fallback_elapsed = fallback_started.elapsed();
        assert!(
            !matches!(fallback, super::ConnectOutcome::Detached(_)),
            "a full blocking-connect queue must use cancellable async I/O"
        );
        drop(fallback);
        release_tx.send(()).unwrap();
        blocker.await.unwrap();
        println!(
            "queued connect: timeout waiter={waiter_elapsed:?}, timeout reclaim={timeout_reclaim_elapsed:?}, async fallback={fallback_elapsed:?}, reclaimed_before_blocker_release=true"
        );
        assert_eq!(backend.snapshot().active_exchanges, 0);
        assert_eq!(backend.in_flight[0].load(AtomicOrdering::Acquire), 0);
        let blocking_permit = tokio::time::timeout(
            Duration::from_secs(1),
            Arc::clone(&backend.blocking_connect_slots).acquire_owned(),
        )
        .await
        .expect("queued closure must eventually release its queue capacity")
        .unwrap();
        drop(blocking_permit);

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_second_tx, release_second_rx) = std::sync::mpsc::channel();
        let second_blocker = tokio::task::spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            release_second_rx.recv().unwrap();
        });
        entered_rx.await.unwrap();
        let permit = Arc::clone(&backend.slots).acquire_owned().await.unwrap();
        backend
            .counters
            .active_exchanges
            .fetch_add(1, AtomicOrdering::AcqRel);
        let server = backend.claim_server(&[]).unwrap();
        let attempt = super::ConnectAttempt::new(
            &backend,
            server,
            super::ExchangePermit {
                backend: Arc::clone(&backend),
                _permit: permit,
            },
        );
        let queued_canceled_at = Instant::now();
        let mut waiting = Box::pin(super::connect_tcp(&backend, address, attempt));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(waiting.as_mut(), &mut context).is_pending());
        assert_eq!(backend.blocking_connect_slots.available_permits(), 0);
        drop(waiting); // A client cancels before the queued closure can start.
        let queued_cancel_reclaimed = tokio::time::timeout(
            Duration::from_millis(250),
            Arc::clone(&backend.slots).acquire_owned(),
        )
        .await;
        let queued_cancel_elapsed = queued_canceled_at.elapsed();
        release_second_tx.send(()).unwrap();
        second_blocker.await.unwrap();
        println!(
            "queued cancellation reclaimed={queued_cancel_elapsed:?}, before_blocker_release={}",
            queued_cancel_reclaimed.is_ok()
        );
        assert!(queued_cancel_reclaimed.is_ok());
        drop(queued_cancel_reclaimed.unwrap());
        assert_eq!(backend.snapshot().active_exchanges, 0);
        assert_eq!(backend.in_flight[0].load(AtomicOrdering::Acquire), 0);

        // An async fallback can complete a TCP handshake just as its HTTP
        // waiter disappears. A connection is harmless; no FastCGI frame may
        // follow cancellation, including from the queued blocking closures.
        if let Ok(Ok((mut stream, _))) =
            tokio::time::timeout(Duration::from_millis(100), listener.accept()).await
        {
            let mut byte = [0];
            let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut byte))
                .await
                .expect("canceled connection must close")
                .unwrap();
            assert_eq!(read, 0, "a FastCGI frame arrived after cancellation");
        }
    });
}

#[tokio::test]
async fn a_chunked_request_body_needs_a_length() {
    let server = Server::start(
        vec![crate::test_ports::unused_outside_dynamic_range()],
        |_| {},
    )
    .await;
    let answer = exchange(
        server.address,
        b"POST /app.php HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 411);
    server.stop().await;
}

/// A script may answer, and even finish, before reading its input. The body
/// is written by its own task, so neither side waits for the other.
#[tokio::test]
async fn a_backend_that_answers_before_reading_its_input_does_not_deadlock() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |_| {}).await;
    let response = vec![b'r'; 1024 * 1024];
    let expected = response.clone();
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, false).await;
        let mut head = b"Content-Type: application/octet-stream\r\n\r\n".to_vec();
        head.extend_from_slice(&response);
        stream
            .write_all(&records(&[(STDOUT, &head)], true))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
    });
    let body = vec![b'x'; 4 * 1024 * 1024];
    let mut request = format!(
        "POST /app.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let answer = exchange(server.address, &request).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, expected);
    assert!(answer.complete);
    backend.await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn head_requests_get_the_script_head_without_a_body() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |_| {}).await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let received = receive(&mut stream, true).await;
        stream
            .write_all(&records(&[(STDOUT, b"X-Script: yes\r\n\r\nbody")], true))
            .await
            .unwrap();
        received
    });
    let answer = exchange(
        server.address,
        b"HEAD /app.php HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(backend.await.unwrap().params["REQUEST_METHOD"], "HEAD");
    assert_eq!(answer.status, 200);
    assert_eq!(answer.all("x-script"), ["yes"]);
    assert!(answer.body.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn static_files_are_served_without_the_backend() {
    let server = Server::start(
        vec![crate::test_ports::unused_outside_dynamic_range()],
        |_| {},
    )
    .await;
    let answer = exchange(
        server.address,
        b"GET /style.css HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, b"body { color: red }");
    assert!(answer.all("content-type")[0].starts_with("text/css"));
    // The same validators and ranges as the static handler.
    let etag = answer.all("etag")[0].to_owned();
    let request = format!(
        "GET /style.css HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
    );
    let revalidated = exchange(server.address, request.as_bytes()).await;
    assert_eq!(revalidated.status, 304);
    assert!(revalidated.body.is_empty());
    let ranged = exchange(
        server.address,
        b"GET /style.css HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(ranged.status, 206);
    assert_eq!(ranged.body, b"body");
    assert_eq!(ranged.all("content-range"), ["bytes 0-3/19"]);
    let refused = exchange(
        server.address,
        b"POST /style.css HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(refused.status, 405);
    let snapshot = server.backend.snapshot();
    assert_eq!((snapshot.static_files, snapshot.scripts), (4, 0));
    assert_eq!(
        snapshot.connect_failures, 0,
        "the backend was never contacted"
    );
    server.stop().await;
}

#[test]
fn backend_paths_drop_the_verbatim_prefix() {
    assert_eq!(
        super::display_path(Path::new(r"\\?\C:\www\app")),
        r"C:\www\app"
    );
    assert_eq!(
        super::display_path(Path::new(r"\\?\UNC\server\share\app")),
        r"\\server\share\app"
    );
    assert_eq!(super::display_path(Path::new("/srv/app")), "/srv/app");
}

// ----- Kept connections -----------------------------------------------------

/// Reads one kept-connection request from a reader that persists across the
/// connection's exchanges: BEGIN_REQUEST must ask for FCGI_KEEP_CONN.
async fn receive_kept<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut RecordReader<R>,
    read_stdin: bool,
) -> Received {
    let begin = reader.next().await.unwrap().unwrap();
    assert_eq!(begin.kind, BEGIN_REQUEST);
    assert_eq!(
        &begin.content[..3],
        &[0, 1, KEEP_CONN],
        "responder role, keep-conn"
    );
    let mut params = Vec::new();
    loop {
        let record = reader.next().await.unwrap().unwrap();
        assert_eq!(record.kind, PARAMS);
        if record.content.is_empty() {
            break;
        }
        params.extend_from_slice(&record.content);
    }
    let mut received = Received {
        params: decode_params(&params),
        stdin: Vec::new(),
    };
    if read_stdin {
        loop {
            let record = reader.next().await.unwrap().unwrap();
            assert_eq!(record.kind, STDIN);
            if record.content.is_empty() {
                break;
            }
            received.stdin.extend_from_slice(&record.content);
        }
    }
    received
}

fn keep(config: &mut FastCgiConfig) {
    config.keep_connections = true;
}

fn ok_reply(body: &[u8]) -> Vec<u8> {
    let mut head = b"Content-Type: text/plain\r\n\r\n".to_vec();
    head.extend_from_slice(body);
    records(&[(STDOUT, &head)], true)
}

#[tokio::test]
async fn kept_connections_carry_consecutive_requests_and_their_bodies() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], keep).await;
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.split();
        let mut reader = RecordReader::new(read);
        let mut bodies = Vec::new();
        for round in 0..3_u8 {
            let received = receive_kept(&mut reader, true).await;
            bodies.push(received.stdin);
            write.write_all(&ok_reply(&[b'0' + round])).await.unwrap();
        }
        let second = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        (bodies, second.is_err())
    });

    let get = exchange(server.address, GET).await;
    let post = exchange(
        server.address,
        b"POST /app.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    )
    .await;
    let again = exchange(server.address, GET).await;
    let (bodies, no_second_connection) = backend.await.unwrap();

    assert_eq!((get.status, get.body.as_slice()), (200, &b"0"[..]));
    assert_eq!((post.status, post.body.as_slice()), (200, &b"1"[..]));
    assert_eq!((again.status, again.body.as_slice()), (200, &b"2"[..]));
    assert_eq!(bodies, [b"".to_vec(), b"hello".to_vec(), b"".to_vec()]);
    assert!(no_second_connection);
    let snapshot = server.backend.snapshot();
    assert_eq!(
        (snapshot.connections_opened, snapshot.connections_reused),
        (1, 2)
    );
    server.stop().await;
}

#[tokio::test]
async fn a_kept_connection_the_backend_closed_while_idle_is_replaced() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], keep).await;
    let backend = tokio::spawn(async move {
        for round in 0..2_u8 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = RecordReader::new(&mut stream);
            receive_kept(&mut reader, true).await;
            drop(reader);
            stream.write_all(&ok_reply(&[b'0' + round])).await.unwrap();
            // Closing after the answer leaves Hamster an idle connection
            // that is already dead when the next request arrives.
        }
    });

    let first = exchange(server.address, GET).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let second = exchange(server.address, GET).await;
    backend.await.unwrap();

    assert_eq!((first.status, first.body.as_slice()), (200, &b"0"[..]));
    assert_eq!((second.status, second.body.as_slice()), (200, &b"1"[..]));
    let snapshot = server.backend.snapshot();
    assert_eq!(
        (snapshot.connections_opened, snapshot.connections_reused),
        (2, 0)
    );
    assert_eq!(snapshot.backend_failures, 0);
    server.stop().await;
}

#[tokio::test]
async fn a_connection_is_not_kept_when_its_request_body_was_not_all_sent() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], keep).await;
    let backend = tokio::spawn(async move {
        // The first script answers without reading its input, so the body
        // writer is still sending when END_REQUEST arrives.
        let (mut first, _) = listener.accept().await.unwrap();
        let mut reader = RecordReader::new(&mut first);
        receive_kept(&mut reader, false).await;
        drop(reader);
        first.write_all(&ok_reply(b"early")).await.unwrap();
        let (mut second, _) = listener.accept().await.unwrap();
        let mut reader = RecordReader::new(&mut second);
        receive_kept(&mut reader, true).await;
        drop(reader);
        second.write_all(&ok_reply(b"fresh")).await.unwrap();
        drop(first);
    });

    let body = vec![b'x'; 4 * 1024 * 1024];
    let mut request = format!(
        "POST /app.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let early = exchange(server.address, &request).await;
    let fresh = exchange(server.address, GET).await;
    backend.await.unwrap();

    assert_eq!((early.status, early.body.as_slice()), (200, &b"early"[..]));
    assert_eq!((fresh.status, fresh.body.as_slice()), (200, &b"fresh"[..]));
    let snapshot = server.backend.snapshot();
    assert_eq!(
        (snapshot.connections_opened, snapshot.connections_reused),
        (2, 0)
    );
    server.stop().await;
}

#[tokio::test]
async fn bytes_after_end_request_keep_the_connection_from_being_reused() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], keep).await;
    let backend = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let mut reader = RecordReader::new(&mut first);
        receive_kept(&mut reader, true).await;
        drop(reader);
        let mut reply = ok_reply(b"one");
        record(STDOUT, b"stray", &mut reply);
        first.write_all(&reply).await.unwrap();
        let (mut second, _) = listener.accept().await.unwrap();
        let mut reader = RecordReader::new(&mut second);
        receive_kept(&mut reader, true).await;
        drop(reader);
        second.write_all(&ok_reply(b"two")).await.unwrap();
        drop(first);
    });

    let one = exchange(server.address, GET).await;
    let two = exchange(server.address, GET).await;
    backend.await.unwrap();

    assert_eq!((one.status, one.body.as_slice()), (200, &b"one"[..]));
    assert_eq!((two.status, two.body.as_slice()), (200, &b"two"[..]));
    assert_eq!(server.backend.snapshot().connections_opened, 2);
    server.stop().await;
}

#[tokio::test]
async fn without_keep_connections_every_exchange_opens_its_own_connection() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |_| {}).await;
    let backend = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            receive(&mut stream, true).await;
            stream.write_all(&ok_reply(b"x")).await.unwrap();
        }
    });
    assert_eq!(exchange(server.address, GET).await.status, 200);
    assert_eq!(exchange(server.address, GET).await.status, 200);
    backend.await.unwrap();
    let snapshot = server.backend.snapshot();
    assert_eq!(
        (snapshot.connections_opened, snapshot.connections_reused),
        (2, 0)
    );
    server.stop().await;
}

// ----- Resolution cache -----------------------------------------------------

async fn answer_scripts(listener: TcpListener, count: usize) {
    for _ in 0..count {
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream, true).await;
        stream.write_all(&ok_reply(b"ran")).await.unwrap();
    }
}

#[tokio::test]
async fn a_script_resolution_is_reused_only_until_resolve_cache_expires() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |config| {
        config.resolve_cache = Duration::from_millis(500);
    })
    .await;
    let backend = tokio::spawn(answer_scripts(listener, 2));

    assert_eq!(exchange(server.address, GET).await.status, 200);
    std::fs::remove_file(server._root.path.join("app.php")).unwrap();
    // Within the cache period the script that was found is still run; PHP
    // itself would report the missing file.
    assert_eq!(exchange(server.address, GET).await.status, 200);
    tokio::time::sleep(Duration::from_millis(600)).await;
    // Once it expires, the path is resolved again and the backend is not
    // contacted for a script that no longer exists.
    assert_eq!(exchange(server.address, GET).await.status, 404);
    backend.await.unwrap();

    let snapshot = server.backend.snapshot();
    assert_eq!((snapshot.scripts, snapshot.resolutions_reused), (2, 1));
    server.stop().await;
}

#[tokio::test]
async fn without_resolve_cache_every_request_resolves_afresh() {
    let (listener, address) = fake().await;
    let server = Server::start(vec![address], |_| {}).await;
    let backend = tokio::spawn(answer_scripts(listener, 1));

    assert_eq!(exchange(server.address, GET).await.status, 200);
    std::fs::remove_file(server._root.path.join("app.php")).unwrap();
    assert_eq!(exchange(server.address, GET).await.status, 404);
    backend.await.unwrap();

    assert_eq!(server.backend.snapshot().resolutions_reused, 0);
    server.stop().await;
}

#[test]
fn the_resolution_cache_stays_bounded_whatever_paths_clients_send() {
    let root = Root::new(&[("index.php", "front")]);
    let backend = FastCgiBackend::new(FastCgiConfig {
        label: Arc::from("bounded/"),
        document_root: root.path.clone(),
        index: "index.php".to_owned(),
        servers: vec![FastCgiAddress::Tcp("127.0.0.1:9".parse().unwrap())],
        concurrency: 1,
        connect_timeout: Duration::from_secs(1),
        response_timeout: Duration::from_secs(1),
        keep_connections: true,
        resolve_cache: Duration::from_secs(60),
    });
    let Target::Script(script) = target(&root, "/") else {
        panic!("the front controller");
    };
    for request in 0..super::RESOLVE_CACHE_ENTRIES + 10 {
        backend.remember_script(&format!("/{request}"), &script);
        assert!(backend.resolved.lock().unwrap().len() <= super::RESOLVE_CACHE_ENTRIES);
    }
    assert!(
        backend.cached_script("/0").is_none(),
        "the full cache was dropped"
    );
    assert!(
        backend
            .cached_script(&format!("/{}", super::RESOLVE_CACHE_ENTRIES + 9))
            .is_some()
    );
}

/// A Unix domain socket under a fresh temporary directory, removed on drop.
#[cfg(unix)]
struct SocketDir(PathBuf);

#[cfg(unix)]
impl SocketDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "hamster-fcgi-sock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("fpm.sock")
    }
}

#[cfg(unix)]
impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_unix_socket_server_keeps_its_connection_and_replaces_one_closed_while_idle() {
    let directory = SocketDir::new();
    let path = directory.socket();
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let unix = FastCgiAddress::Unix(path.clone());
    let server = Server::start(Vec::new(), |config| {
        keep(config);
        config.servers = vec![unix];
    })
    .await;
    let backend = tokio::spawn(async move {
        // Two exchanges on one connection, which then closes while idle;
        // the third exchange must open a new one rather than fail.
        let (mut stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.split();
        let mut reader = RecordReader::new(read);
        let mut bodies = Vec::new();
        for round in 0..2_u8 {
            bodies.push(receive_kept(&mut reader, true).await.stdin);
            write.write_all(&ok_reply(&[b'0' + round])).await.unwrap();
        }
        drop(reader);
        drop(stream);
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut reader = RecordReader::new(&mut stream);
        bodies.push(receive_kept(&mut reader, true).await.stdin);
        drop(reader);
        stream.write_all(&ok_reply(b"2")).await.unwrap();
        bodies
    });

    let get = exchange(server.address, GET).await;
    let post = exchange(
        server.address,
        b"POST /app.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let again = exchange(server.address, GET).await;
    let bodies = backend.await.unwrap();

    assert_eq!((get.status, get.body.as_slice()), (200, &b"0"[..]));
    assert_eq!((post.status, post.body.as_slice()), (200, &b"1"[..]));
    assert_eq!((again.status, again.body.as_slice()), (200, &b"2"[..]));
    assert_eq!(bodies, [b"".to_vec(), b"hello".to_vec(), b"".to_vec()]);
    let snapshot = server.backend.snapshot();
    assert_eq!(
        (snapshot.connections_opened, snapshot.connections_reused),
        (2, 1)
    );
    assert_eq!(snapshot.backend_failures, 0);
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_missing_unix_socket_moves_to_the_next_server() {
    let directory = SocketDir::new();
    let missing = FastCgiAddress::Unix(directory.socket());
    let (listener, address) = fake().await;
    let server = Server::start(Vec::new(), |config| {
        config.servers = vec![missing, FastCgiAddress::Tcp(address)];
    })
    .await;
    tokio::spawn(one_reply(listener, ok_reply(b"tcp")));

    let reply = exchange(server.address, GET).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, &b"tcp"[..]));
    let snapshot = server.backend.snapshot();
    assert_eq!(snapshot.connect_failures, 1);
    server.stop().await;
}

/// Hands out its bytes `step` at a time, as a backend's writes may arrive.
struct Trickle {
    data: Vec<u8>,
    at: usize,
    step: usize,
}

impl tokio::io::AsyncRead for Trickle {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let end = (self.at + self.step)
            .min(self.data.len())
            .min(self.at + buf.remaining());
        let at = self.at;
        buf.put_slice(&self.data[at..end]);
        self.at = end;
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn records_come_out_whole_however_the_bytes_arrive() {
    let contents: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"x".to_vec(),
        (0..100_u8).collect(),
        (0..40_000_u32).map(|value| (value % 251) as u8).collect(),
        b"Status: 200\r\n\r\n".to_vec(),
    ];
    let mut bytes = Vec::new();
    for content in &contents {
        record(STDOUT, content, &mut bytes);
    }
    // A record with padding, which the reader drops.
    bytes.extend_from_slice(&[1, STDERR, 0, 1, 0, 3, 5, 0, b'a', b'b', b'c', 0, 0, 0, 0, 0]);
    record(END_REQUEST, &[0; 8], &mut bytes);

    for step in [1, 7, 8, 9, 4096, 16 * 1024, 70_000] {
        let mut reader = RecordReader::new(Trickle {
            data: bytes.clone(),
            at: 0,
            step,
        });
        for content in &contents {
            let next = reader.next().await.unwrap().unwrap();
            assert_eq!(next.kind, STDOUT, "step {step}");
            assert_eq!(&next.content[..], &content[..], "step {step}");
        }
        let padded = reader.next().await.unwrap().unwrap();
        assert_eq!((padded.kind, &padded.content[..]), (STDERR, &b"abc"[..]));
        assert_eq!(reader.next().await.unwrap().unwrap().kind, END_REQUEST);
        assert!(reader.next().await.unwrap().is_none(), "step {step}");
    }

    let mut cut = RecordReader::new(Trickle {
        data: bytes[..bytes.len() - 3].to_vec(),
        at: 0,
        step: 5,
    });
    let error = loop {
        match cut.next().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("a cut stream ended cleanly"),
            Err(error) => break error,
        }
    };
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
}

// ----- Parameters and heads against the earlier implementation --------------

/// The parameter block as `cgi_params` built it until 2026-12-19, kept as the
/// reference the allocation-free version must reproduce byte for byte.
fn reference_cgi_params<B>(
    document_root: &str,
    request: &hyper::Request<B>,
    connection: crate::transport::ConnectionInfo,
    filename: &Path,
    script_name: &str,
    path_info: &str,
) -> Vec<u8> {
    use hyper::header;
    let transport = connection.transport();
    let uri = request.uri();
    let request_uri = uri
        .path_and_query()
        .map_or_else(|| uri.path().to_owned(), |value| value.as_str().to_owned());
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let server_name = host
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map_or(host, |(name, _)| name);
    let protocol = match request.version() {
        hyper::Version::HTTP_10 => "HTTP/1.0",
        hyper::Version::HTTP_2 => "HTTP/2.0",
        _ => "HTTP/1.1",
    };
    let https = connection.scheme().as_str() == "https";

    let mut out = Vec::new();
    let mut add =
        |name: &str, value: &str| super::name_value(name.as_bytes(), value.as_bytes(), &mut out);
    add("GATEWAY_INTERFACE", "CGI/1.1");
    add("SERVER_SOFTWARE", crate::config::SERVER_NAME);
    add("SERVER_PROTOCOL", protocol);
    add("REQUEST_METHOD", request.method().as_str());
    add("REQUEST_URI", &request_uri);
    add("QUERY_STRING", uri.query().unwrap_or_default());
    add("DOCUMENT_ROOT", document_root);
    add("SCRIPT_FILENAME", &super::display_path(filename));
    add("SCRIPT_NAME", script_name);
    if !path_info.is_empty() {
        add("PATH_INFO", path_info);
        add(
            "PATH_TRANSLATED",
            &format!(
                "{}{}",
                document_root,
                path_info.replace('/', std::path::MAIN_SEPARATOR_STR)
            ),
        );
    }
    add("REMOTE_ADDR", &transport.peer_addr().ip().to_string());
    add("REMOTE_PORT", &transport.peer_addr().port().to_string());
    add("SERVER_ADDR", &transport.local_addr().ip().to_string());
    add("SERVER_PORT", &transport.local_addr().port().to_string());
    add("SERVER_NAME", server_name);
    add("REQUEST_SCHEME", connection.scheme().as_str());
    if https {
        add("HTTPS", "on");
    }
    add("REDIRECT_STATUS", "200");
    if let Some(value) = request.headers().get(header::CONTENT_TYPE) {
        add("CONTENT_TYPE", &String::from_utf8_lossy(value.as_bytes()));
    }
    if let Some(value) = request.headers().get(header::CONTENT_LENGTH) {
        add("CONTENT_LENGTH", &String::from_utf8_lossy(value.as_bytes()));
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    for (name, value) in request.headers() {
        if name == header::CONTENT_TYPE
            || name == header::CONTENT_LENGTH
            || name.as_str() == "proxy"
        {
            continue;
        }
        let variable = format!(
            "HTTP_{}",
            name.as_str().to_ascii_uppercase().replace('-', "_")
        );
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match fields
            .iter_mut()
            .find(|(existing, _)| *existing == variable)
        {
            Some((_, joined)) => {
                joined.push_str(if name == header::COOKIE { "; " } else { ", " });
                joined.push_str(&value);
            }
            None => fields.push((variable, value)),
        }
    }
    for (name, value) in &fields {
        add(name, value);
    }
    out
}

fn connection(
    peer: &str,
    local: &str,
    scheme: crate::transport::Scheme,
) -> crate::transport::ConnectionInfo {
    crate::transport::ConnectionInfo::new(
        crate::transport::TransportInfo::new(peer.parse().unwrap(), local.parse().unwrap()),
        scheme,
    )
}

fn parameter_request(
    target: &str,
    version: hyper::Version,
    headers: &[(&str, &[u8])],
) -> hyper::Request<()> {
    let mut request = hyper::Request::builder()
        .method("POST")
        .uri(target)
        .version(version)
        .body(())
        .unwrap();
    for (name, value) in headers {
        request.headers_mut().append(
            hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            hyper::header::HeaderValue::from_bytes(value).unwrap(),
        );
    }
    request
}

/// Request target, headers, expected `PATH_INFO`, version and connection.
type ParameterCase<'a> = (
    &'a str,
    &'a [(&'a str, &'a [u8])],
    &'a str,
    hyper::Version,
    crate::transport::ConnectionInfo,
);

#[test]
fn parameters_are_byte_for_byte_what_the_earlier_builder_wrote() {
    use crate::transport::Scheme;
    let root = Path::new("/srv/app");
    let long = vec![b'v'; 300];
    let browser: &[(&str, &[u8])] = &[
        ("host", b"example.test:8443"),
        ("user-agent", b"Mozilla/5.0 (X11; Linux x86_64)"),
        ("accept", b"text/html,application/xhtml+xml;q=0.9,*/*;q=0.8"),
        ("accept-language", b"en-US,en;q=0.9,vi;q=0.8"),
        ("accept-encoding", b"gzip, deflate, br, zstd"),
        ("cookie", b"a=1"),
        ("cookie", b"b=2"),
        ("x-repeat", b"one"),
        ("x-repeat", b"two"),
        ("x-repeat", b"three"),
        ("content-type", b"application/x-www-form-urlencoded"),
        ("content-length", b"12"),
        ("proxy", b"http://evil.test"),
        ("x-latin", b"caf\xe9 cr\xe8me"),
        ("x-long", &long),
        ("x-tab", b"a\tb"),
    ];
    let underscores: &[(&str, &[u8])] = &[
        ("host", b"localhost"),
        ("x-a", b"dash"),
        ("x_a", b"underscore"),
        ("cookie", b"c=3"),
        ("x-b", b"one"),
        ("x-b", b"two"),
    ];
    let cases: [ParameterCase<'_>; 5] = [
        (
            "/app.php/extra/path?x=1&y=%20",
            browser,
            "/extra/path",
            hyper::Version::HTTP_11,
            connection("127.0.0.1:50123", "127.0.0.1:8080", Scheme::Http),
        ),
        (
            "/index.php",
            browser,
            "",
            hyper::Version::HTTP_2,
            connection(
                "[2001:db8::7]:443",
                "[::ffff:192.0.2.1]:8443",
                Scheme::Https,
            ),
        ),
        (
            "/",
            underscores,
            "",
            hyper::Version::HTTP_10,
            connection("10.255.0.9:1", "0.0.0.0:65535", Scheme::Http),
        ),
        (
            "/index.php?q",
            &[],
            "",
            hyper::Version::HTTP_11,
            connection("192.168.100.200:8", "[::1]:80", Scheme::Https),
        ),
        (
            "/a.php/b/c",
            underscores,
            "/b/c",
            hyper::Version::HTTP_11,
            connection("1.2.3.4:5", "[fe80::1]:9", Scheme::Http),
        ),
    ];
    for (target, headers, path_info, version, info) in cases {
        let request = parameter_request(target, version, headers);
        let rest: Vec<std::borrow::Cow<'_, str>> = path_info
            .split('/')
            .skip(1)
            .map(std::borrow::Cow::Borrowed)
            .collect();
        let Target::Script(script) = super::script(root, root.join("app.php"), &rest) else {
            panic!("a script");
        };
        let mut written = Vec::new();
        super::cgi_params("/srv/app", &request, info, &script, &mut written);
        let expected = reference_cgi_params(
            "/srv/app",
            &request,
            info,
            &script.filename,
            &script.script_name,
            &script.path_info,
        );
        assert_eq!(
            decode_params(&written),
            decode_params(&expected),
            "{target}"
        );
        assert_eq!(
            written, expected,
            "{target}: the same bytes in the same order"
        );
    }
}

#[test]
fn a_parameter_block_longer_than_a_record_is_split_into_records() {
    let root = Root::new(&[("index.php", "front")]);
    let backend = FastCgiBackend::new(FastCgiConfig {
        label: Arc::from("test/"),
        document_root: root.path.clone(),
        index: "index.php".to_owned(),
        servers: vec![FastCgiAddress::from(SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            9,
        )))],
        concurrency: 1,
        connect_timeout: Duration::from_secs(5),
        response_timeout: Duration::from_secs(5),
        keep_connections: true,
        resolve_cache: Duration::ZERO,
    });
    let Target::Script(script) = target(&root, "/") else {
        panic!("a script");
    };
    let info = connection("127.0.0.1:1", "127.0.0.1:2", crate::transport::Scheme::Http);
    for (size, has_body) in [(10, false), (70_000, true), (200_000, false)] {
        let value = vec![b'x'; size];
        let request = parameter_request("/", hyper::Version::HTTP_11, &[("x-big", &value)]);
        let preamble = super::preamble(&backend, &request, info, &script, has_body);
        let mut expected = Vec::new();
        super::cgi_params(
            &backend.document_root_param,
            &request,
            info,
            &script,
            &mut expected,
        );

        let mut at = 0;
        let mut records = Vec::new();
        while at < preamble.len() {
            let header = &preamble[at..at + 8];
            let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
            assert_eq!(header[6], 0, "no padding");
            records.push((header[1], preamble[at + 8..at + 8 + length].to_vec()));
            at += 8 + length;
        }
        assert_eq!(at, preamble.len());
        assert_eq!(records[0].0, BEGIN_REQUEST);
        assert_eq!(records[0].1[2], KEEP_CONN);
        let params: Vec<_> = records[1..]
            .iter()
            .take_while(|(kind, _)| *kind == PARAMS)
            .collect();
        assert!(params.iter().all(|(_, content)| content.len() <= 65_535));
        assert!(params.last().unwrap().1.is_empty(), "the stream ends empty");
        assert_eq!(
            params
                .iter()
                .filter(|(_, content)| content.is_empty())
                .count(),
            1
        );
        let joined: Vec<u8> = params
            .iter()
            .flat_map(|(_, content)| content.clone())
            .collect();
        assert_eq!(joined, expected, "{size}");
        let after = &records[1 + params.len()..];
        if has_body {
            assert!(after.is_empty(), "the body brings its own STDIN");
        } else {
            assert_eq!(after, [(STDIN, Vec::new())], "an empty body ends at once");
        }
    }
}

/// The blank line search as it was written until 2026-12-19.
fn reference_head_end(head: &[u8]) -> Option<usize> {
    let crlf = head
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4);
    let lf = head
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|at| at + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[test]
fn the_head_ends_where_the_earlier_search_found_it() {
    // Every string of up to 8 bytes over the alphabet that matters, and a
    // long pseudo-random sample of longer ones.
    let alphabet = *b"\r\na:";
    for length in 0..=8_u32 {
        for mut code in 0..4_usize.pow(length) {
            let mut head = Vec::new();
            for _ in 0..length {
                head.push(alphabet[code % 4]);
                code /= 4;
            }
            assert_eq!(
                super::head_end(&head),
                reference_head_end(&head),
                "{head:?}"
            );
        }
    }
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for _ in 0..20_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let length = (state % 64) as usize;
        let head: Vec<u8> = (0..length)
            .map(|index| alphabet[((state >> (index % 60)) % 4) as usize])
            .collect();
        assert_eq!(
            super::head_end(&head),
            reference_head_end(&head),
            "{head:?}"
        );
    }
}

#[test]
fn parse_head_rejects_non_final_statuses_and_strips_proxy_connection() {
    for bad in [
        "Status: 100 Continue\r\nContent-Type: text/plain\r\n",
        "Status: 101 Switching Protocols\r\nContent-Type: text/plain\r\n",
        "Status: 103 Early Hints\r\nContent-Type: text/plain\r\n",
        "Status: 600 Custom\r\nContent-Type: text/plain\r\n",
        "Status: 2000 OK\r\nContent-Type: text/plain\r\n",
    ] {
        assert!(
            super::parse_head(&bytes::Bytes::from_static(bad.as_bytes())).is_err(),
            "expected error for {bad:?}"
        );
    }

    let good = bytes::Bytes::from_static(
        b"Status: 200 OK\r\nProxy-Connection: keep-alive\r\nConnection: close\r\nContent-Type: text/plain\r\n",
    );
    let response = super::parse_head(&good).expect("valid 200 response");
    assert_eq!(response.status(), hyper::StatusCode::OK);
    assert!(response.headers().get("proxy-connection").is_none());
    assert!(response.headers().get(hyper::header::CONNECTION).is_none());
}
