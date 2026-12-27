//! HTTP/3 over real UDP sockets, with quinn and h3's own client: ALPN `h3`,
//! routing by `:authority`, `Alt-Svc` on the TCP listener, the idle rule,
//! graceful shutdown and the write deadline on a stalled stream.

use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};

use bytes::{Buf, Bytes};
use hyper::{Method, StatusCode};
use tokio::{
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

use super::{Listener, Serving, serve_listeners};
use crate::{
    config::HttpLimits,
    router::{Handler, HostRouter, LocationRouter, VirtualHost},
    tls::{
        TlsListener,
        test_support::{Pki, connect, listener_with_protocols, source},
    },
};

const GUARD: Duration = Duration::from_secs(10);

struct Server {
    tcp: SocketAddr,
    udp: Option<SocketAddr>,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

/// Listens on a free TCP port whose number is free for UDP as well.
///
/// The system picks the number for TCP alone. Windows keeps separate ranges
/// of UDP ports back for itself, 100 or more numbers in a row, so a number
/// that TCP may have can be refused for UDP. The refused listeners stay open
/// until one fits, so that the system has to move on to other numbers.
async fn tcp_listener_with_free_udp_port() -> TcpListener {
    let mut refused = Vec::new();
    for _ in 0..2_000 {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind TLS listener");
        if UdpSocket::bind(socket.local_addr().expect("TLS address")).is_ok() {
            return socket;
        }
        refused.push(socket);
    }
    panic!("no port number is free for both TCP and UDP");
}

impl Server {
    async fn start(
        router: HostRouter,
        limits: HttpLimits,
        tls: impl FnOnce(SocketAddr) -> Arc<TlsListener>,
    ) -> Self {
        let socket = tcp_listener_with_free_udp_port().await;
        let tcp = socket.local_addr().expect("TLS address");
        let tls = tls(tcp);
        if tls.http3() {
            tls.bind_http3(Arc::new(crate::http3::transport(&limits)))
                .expect("bind QUIC endpoint");
        }
        let udp = tls
            .http3_endpoint()
            .map(|endpoint| endpoint.local_addr().expect("UDP address"));
        let (shutdown, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_listeners(
            vec![Listener::tls(socket, tls)],
            Serving::Fixed(Arc::new(router), limits),
            None,
            None,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        Self {
            tcp,
            udp,
            shutdown: Some(shutdown),
            task,
        }
    }

    async fn stop(mut self) -> Duration {
        let started = Instant::now();
        let _ = self.shutdown.take().expect("running").send(());
        timeout(GUARD, &mut self.task)
            .await
            .expect("server stops within the guard")
            .expect("server task")
            .expect("server result");
        started.elapsed()
    }
}

fn limits(header_read_timeout: Duration) -> HttpLimits {
    limits_with(16, header_read_timeout)
}

fn limits_with(max_connections: usize, header_read_timeout: Duration) -> HttpLimits {
    HttpLimits::for_test(
        max_connections,
        header_read_timeout,
        Duration::from_secs(5),
        64 * 1_024,
    )
}

fn router(hosts: Vec<(&str, Handler)>) -> HostRouter {
    HostRouter::new(
        hosts
            .into_iter()
            .map(|(name, handler)| {
                let locations =
                    Arc::new(LocationRouter::new(Vec::new(), handler).expect("valid locations"));
                VirtualHost::new(name, locations).expect("valid host")
            })
            .collect(),
    )
    .expect("valid router")
}

fn tls_with(
    leaf: &crate::tls::test_support::Leaf,
    names: &[&str],
    http3: bool,
) -> impl FnOnce(SocketAddr) -> Arc<TlsListener> {
    let certificates = vec![source(leaf, names, false)];
    move |address| {
        listener_with_protocols(address, Duration::from_secs(5), certificates, true, http3)
    }
}

struct Client {
    _endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    send: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    closed: JoinHandle<h3::error::ConnectionError>,
}

async fn try_h3_client(
    pki: &Pki,
    address: SocketAddr,
    name: &str,
) -> Result<quinn::Connection, quinn::ConnectionError> {
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(pki.client_config(&[crate::tls::H3]))
            .expect("QUIC client crypto");
    let mut endpoint =
        quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).expect("client endpoint");
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    timeout(GUARD, endpoint.connect(address, name).expect("connect"))
        .await
        .expect("an answer within the guard")
}

async fn h3_client(
    pki: &Pki,
    address: SocketAddr,
    name: &str,
    transport: Option<quinn::TransportConfig>,
) -> Client {
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(pki.client_config(&[crate::tls::H3]))
            .expect("QUIC client crypto");
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    if let Some(transport) = transport {
        config.transport_config(Arc::new(transport));
    }
    let mut endpoint =
        quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).expect("client endpoint");
    endpoint.set_default_client_config(config);
    let connection = timeout(GUARD, endpoint.connect(address, name).expect("connect"))
        .await
        .expect("handshake within the guard")
        .expect("QUIC handshake");
    let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(connection.clone()))
        .await
        .expect("h3 client");
    let closed =
        tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    Client {
        _endpoint: endpoint,
        connection,
        send,
        closed,
    }
}

struct Answer {
    status: StatusCode,
    version: hyper::Version,
    headers: hyper::HeaderMap,
    body: Vec<u8>,
}

async fn h3_request(client: &mut Client, method: Method, uri: &str) -> Answer {
    let request = hyper::Request::builder().method(method).uri(uri);
    let mut stream = timeout(
        GUARD,
        client.send.send_request(request.body(()).expect("request")),
    )
    .await
    .expect("request within the guard")
    .expect("request sent");
    stream.finish().await.expect("request finished");
    let response = timeout(GUARD, stream.recv_response())
        .await
        .expect("response within the guard")
        .expect("response head");
    let mut body = Vec::new();
    while let Some(mut chunk) = timeout(GUARD, stream.recv_data())
        .await
        .expect("body within the guard")
        .expect("response body")
    {
        body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }
    Answer {
        status: response.status(),
        version: response.version(),
        headers: response.headers().clone(),
        body,
    }
}

/// One HTTP/1.1 GET on the TCP TLS listener, returning its head.
async fn http1_head(pki: &Pki, address: SocketAddr) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = connect(&pki.client(&[b"http/1.1"]), address, "localhost")
        .await
        .expect("TLS handshake");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("request");
    let mut response = Vec::new();
    let _ = timeout(GUARD, stream.read_to_end(&mut response)).await;
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn http3_serves_requests_with_the_same_authority_rules_as_http2() {
    let pki = Pki::new("h3");
    let leaf = pki.leaf("localhost", &["localhost", "other.test"]);
    let server = Server::start(
        router(vec![
            ("localhost", Handler::simple(StatusCode::OK, "ok")),
            ("other.test", Handler::simple(StatusCode::OK, "other")),
        ]),
        limits(Duration::from_secs(5)),
        tls_with(&leaf, &["localhost", "other.test"], true),
    )
    .await;
    let udp = server.udp.expect("HTTP/3 endpoint");

    // The TCP listener tells clients where HTTP/3 is.
    let head = http1_head(&pki, server.tcp).await;
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("alt-svc: h3=\":{}\"; ma=86400", udp.port())),
        "{head}"
    );

    let mut client = h3_client(&pki, udp, "localhost", None).await;
    // Many requests at once on one connection, each on its own stream.
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let mut send = client.send.clone();
        tasks.push(tokio::spawn(async move {
            let mut stream = send
                .send_request(
                    hyper::Request::get("https://localhost/")
                        .body(())
                        .expect("request"),
                )
                .await
                .expect("request sent");
            stream.finish().await.expect("finished");
            let response = stream.recv_response().await.expect("response");
            let mut body = Vec::new();
            while let Some(mut chunk) = stream.recv_data().await.expect("body") {
                body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
            }
            (response.status(), response.version(), body)
        }));
    }
    for task in tasks {
        let (status, version, body) = timeout(GUARD, task).await.expect("guard").expect("task");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(version, hyper::Version::HTTP_3);
        assert_eq!(body, b"ok");
    }

    let answer = h3_request(&mut client, Method::GET, "https://localhost/").await;
    assert_eq!(
        answer.headers.get(hyper::header::CONTENT_LENGTH).unwrap(),
        "2"
    );
    assert!(answer.headers.contains_key(hyper::header::DATE));
    assert!(!answer.headers.contains_key(hyper::header::ALT_SVC));
    // HEAD keeps the length of the GET and sends no body.
    let answer = h3_request(&mut client, Method::HEAD, "https://localhost/").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.headers.get(hyper::header::CONTENT_LENGTH).unwrap(),
        "2"
    );
    assert!(answer.body.is_empty());
    // `:authority` selects the virtual host, on a connection whose SNI named
    // another name the certificate covers.
    let answer = h3_request(&mut client, Method::GET, "https://other.test/").await;
    assert_eq!(
        (answer.status, answer.body.as_slice()),
        (StatusCode::OK, &b"other"[..])
    );
    // (A Host field that disagrees with `:authority` is refused with 400 by
    // the same router rule as HTTP/2; h3's client will not send one, so that
    // case is covered by the HTTP/2 test and by an independent client in
    // doc/HTTP3.md.)
    // A name the presented certificate does not cover is misdirected.
    let answer = h3_request(&mut client, Method::GET, "https://unknown.test/").await;
    assert_eq!(answer.status, StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(answer.version, hyper::Version::HTTP_3);

    drop(client);
    server.stop().await;
}

#[tokio::test]
async fn without_http3_there_is_no_udp_endpoint_and_no_alt_svc() {
    let pki = Pki::new("h3-off");
    let leaf = pki.leaf("localhost", &["localhost"]);
    let server = Server::start(
        router(vec![("localhost", Handler::simple(StatusCode::OK, "ok"))]),
        limits(Duration::from_secs(5)),
        tls_with(&leaf, &["localhost"], false),
    )
    .await;
    assert!(server.udp.is_none());
    let head = http1_head(&pki, server.tcp).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(!head.to_ascii_lowercase().contains("alt-svc"), "{head}");
    server.stop().await;
}

#[tokio::test]
async fn an_idle_http3_connection_is_closed_and_shutdown_drains_one_in_use() {
    let pki = Pki::new("h3-idle");
    let leaf = pki.leaf("localhost", &["localhost"]);
    let period = Duration::from_millis(300);
    let server = Server::start(
        router(vec![("localhost", Handler::simple(StatusCode::OK, "ok"))]),
        limits(period),
        tls_with(&leaf, &["localhost"], true),
    )
    .await;
    let udp = server.udp.expect("HTTP/3 endpoint");

    // Served once, then left alone: closed after one to two periods.
    let mut idle = h3_client(&pki, udp, "localhost", None).await;
    assert_eq!(
        h3_request(&mut idle, Method::GET, "https://localhost/")
            .await
            .status,
        StatusCode::OK
    );
    let started = Instant::now();
    timeout(GUARD, &mut idle.closed)
        .await
        .expect("closed within the guard")
        .expect("driver");
    let waited = started.elapsed();
    assert!(
        waited >= period / 2 && waited < period * 6,
        "closed after {waited:?}"
    );

    // A connection in use when the server stops is told to go away and the
    // server finishes promptly.
    let mut busy = h3_client(&pki, udp, "localhost", None).await;
    assert_eq!(
        h3_request(&mut busy, Method::GET, "https://localhost/")
            .await
            .status,
        StatusCode::OK
    );
    let took = server.stop().await;
    assert!(took < GUARD, "stopped after {took:?}");
    timeout(GUARD, &mut busy.closed)
        .await
        .expect("client sees the close")
        .expect("driver");
    assert!(busy.connection.close_reason().is_some());
}

#[tokio::test]
async fn a_response_the_client_does_not_read_is_reset_after_the_write_deadline() {
    let pki = Pki::new("h3-stall");
    let leaf = pki.leaf("localhost", &["localhost"]);
    let large: &'static str = Box::leak("x".repeat(4 * 1_024 * 1_024).into_boxed_str());
    let deadline = Duration::from_millis(400);
    let server = Server::start(
        router(vec![("localhost", Handler::simple(StatusCode::OK, large))]),
        limits(Duration::from_secs(5)).with_write_progress_timeout(deadline),
        tls_with(&leaf, &["localhost"], true),
    )
    .await;
    let udp = server.udp.expect("HTTP/3 endpoint");

    // A client that grants a small window and then reads nothing.
    let mut transport = quinn::TransportConfig::default();
    transport
        .stream_receive_window(quinn::VarInt::from_u32(16 * 1_024))
        .receive_window(quinn::VarInt::from_u32(64 * 1_024));
    let mut client = h3_client(&pki, udp, "localhost", Some(transport)).await;
    let mut stream = client
        .send
        .send_request(
            hyper::Request::get("https://localhost/")
                .body(())
                .expect("request"),
        )
        .await
        .expect("request sent");
    stream.finish().await.expect("finished");
    let response = timeout(GUARD, stream.recv_response())
        .await
        .expect("guard")
        .expect("response head");
    assert_eq!(response.status(), StatusCode::OK);
    sleep(deadline * 4).await;

    // The stream was reset short of the body; the connection still serves.
    let mut received = 0_usize;
    let ended = loop {
        match timeout(GUARD, stream.recv_data()).await.expect("guard") {
            Ok(Some(mut chunk)) => received += chunk.copy_to_bytes(chunk.remaining()).len(),
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };
    assert!(ended.is_err(), "the whole body arrived ({received} bytes)");
    assert!(received < large.len());

    let answer = h3_request(&mut client, Method::HEAD, "https://localhost/").await;
    assert_eq!(answer.status, StatusCode::OK);
    drop(client);
    server.stop().await;
}

#[tokio::test]
async fn at_max_connections_a_new_quic_connection_is_refused_at_once() {
    let pki = Pki::new("h3-full");
    let leaf = pki.leaf("localhost", &["localhost"]);
    let server = Server::start(
        router(vec![("localhost", Handler::simple(StatusCode::OK, "ok"))]),
        limits_with(1, Duration::from_secs(5)),
        tls_with(&leaf, &["localhost"], true),
    )
    .await;
    let udp = server.udp.expect("HTTP/3 endpoint");
    let mut first = h3_client(&pki, udp, "localhost", None).await;
    assert_eq!(
        h3_request(&mut first, Method::GET, "https://localhost/")
            .await
            .status,
        StatusCode::OK
    );
    let started = Instant::now();
    let refused = try_h3_client(&pki, udp, "localhost").await;
    assert!(
        matches!(refused, Err(quinn::ConnectionError::ConnectionClosed(ref close))
            if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED),
        "{refused:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "refused after {:?}",
        started.elapsed()
    );
    // The slot is free again once the first connection ends.
    drop(first);
    let mut answered = None;
    for _ in 0..50 {
        if let Ok(connection) = try_h3_client(&pki, udp, "localhost").await {
            answered = Some(connection);
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(answered.is_some(), "the slot was never freed");
    server.stop().await;
}
