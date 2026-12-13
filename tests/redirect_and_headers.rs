//! The `redirect` handler and per-location response headers, over a real
//! socket with a compiled configuration.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use hamster_wheel::{config, server};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

fn site() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "hamster-redirect-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // A static root serves the whole request path beneath it.
    std::fs::create_dir_all(dir.join("public/assets")).unwrap();
    std::fs::write(dir.join("public/assets/page.html"), "<p>".repeat(400)).unwrap();
    dir
}

const CONFIG: &str = r#"
[server]
listen = "127.0.0.1:0"

[[hosts]]
name = "example.test"
aliases = ["alias.test"]

[[hosts.locations]]
path = "/"
handler = "redirect"

[hosts.locations.redirect]
to = "https://{host}"

[[hosts.locations]]
path = "/moved"
handler = "redirect"

[hosts.locations.redirect]
to = "https://www.example.test/new"
status = 301
keep_path = false

[[hosts.locations]]
path = "/assets"
handler = "static"
root = "public"
compress = ["gzip"]

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000; includeSubDomains"
X-Content-Type-Options = "nosniff"
Server = "edge"
"#;

async fn exchange(address: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    let head = response.split("\r\n\r\n").next().unwrap();
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(": ")?;
        key.eq_ignore_ascii_case(name).then_some(value)
    })
}

#[tokio::test]
async fn redirects_and_location_headers_reach_the_client() {
    let dir = site();
    let runtime = config::compile_str(CONFIG, &dir).unwrap();
    assert_eq!(
        runtime.redirects(),
        [
            (
                "example.test/".to_owned(),
                "308 https://{host} +path".to_owned()
            ),
            (
                "example.test/moved".to_owned(),
                "301 https://www.example.test/new".to_owned()
            ),
        ]
    );
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server::serve_with_router(
        listener,
        runtime.router_arc(),
        config::HttpLimits::default(),
        async {
            let _ = stopped.await;
        },
    ));

    // HTTP to HTTPS on the same host, with the path and query, the port
    // dropped and the host lowercased.
    let upgrade = exchange(
        address,
        "GET /a/b?x=1 HTTP/1.1\r\nHost: Example.TEST:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        upgrade.starts_with("HTTP/1.1 308 Permanent Redirect\r\n"),
        "{upgrade}"
    );
    assert_eq!(
        header(&upgrade, "location"),
        Some("https://example.test/a/b?x=1")
    );

    // An alias redirects to itself; absolute-form uses the target authority.
    let alias = exchange(
        address,
        "GET http://alias.test/x HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(header(&alias, "location"), Some("https://alias.test/x"));

    // A host the configuration does not name is not redirected anywhere.
    let unknown = exchange(
        address,
        "GET / HTTP/1.1\r\nHost: evil.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(unknown.starts_with("HTTP/1.1 404 "), "{unknown}");
    assert_eq!(header(&unknown, "location"), None);

    let fixed = exchange(
        address,
        "GET /moved/old?q=1 HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        fixed.starts_with("HTTP/1.1 301 Moved Permanently\r\n"),
        "{fixed}"
    );
    assert_eq!(
        header(&fixed, "location"),
        Some("https://www.example.test/new")
    );

    // The location's headers are on a compressed file, replace Server, and
    // are on the location's own 404 too.
    let page = exchange(
        address,
        "GET /assets/page.html HTTP/1.1\r\nHost: example.test\r\nAccept-Encoding: gzip\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    assert_eq!(header(&page, "content-encoding"), Some("gzip"));
    assert_eq!(
        header(&page, "strict-transport-security"),
        Some("max-age=31536000; includeSubDomains")
    );
    assert_eq!(header(&page, "x-content-type-options"), Some("nosniff"));
    assert_eq!(header(&page, "server"), Some("edge"));
    let missing = exchange(
        address,
        "GET /assets/none.html HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(missing.starts_with("HTTP/1.1 404 "), "{missing}");
    assert_eq!(header(&missing, "x-content-type-options"), Some("nosniff"));

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_relative_target_never_becomes_a_redirect_to_another_host() {
    let dir = site();
    let runtime = config::compile_str(
        "[server]\nlisten = \"127.0.0.1:0\"\n[[hosts]]\nname = \"example.test\"\n\
         [[hosts.locations]]\npath = \"/\"\nhandler = \"redirect\"\n\
         [hosts.locations.redirect]\nto = \"/\"\n",
        &dir,
    )
    .unwrap();
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server::serve_with_router(
        listener,
        runtime.router_arc(),
        config::HttpLimits::default(),
        async {
            let _ = stopped.await;
        },
    ));
    for (target, expected) in [
        ("//evil.example/x", "/evil.example/x"),
        ("///evil.example", "/evil.example"),
        ("/\\evil.example/x", "/evil.example/x"),
        ("/a//b?c=1", "/a//b?c=1"),
    ] {
        let response = exchange(
            address,
            &format!("GET {target} HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            response.starts_with("HTTP/1.1 308 "),
            "{target}: {response}"
        );
        assert_eq!(header(&response, "location"), Some(expected), "{target}");
    }
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
