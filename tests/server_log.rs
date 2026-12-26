//! `[server.log]` and `[server.request_id]` in a real server process.
//!
//! What an operator deploys with: the server's own lines in a file, at a
//! level, as JSON; one identifier per request in the response, the access
//! record and the request an upstream receives; and a reload that may change
//! the level but not where or how the log is written.

#[cfg(windows)]
mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::{sleep, timeout},
};

struct Scratch {
    directory: PathBuf,
    #[cfg(windows)]
    control_name: String,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        #[cfg(windows)]
        common::end_children_with_this_process();

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/server-log-tests")
            .join(format!("{tag}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(directory.join("public")).unwrap();
        fs::write(directory.join("public/index.html"), "index").unwrap();
        Self {
            directory,
            #[cfg(windows)]
            control_name: format!(
                "srvlog-{tag}-{}-{}",
                std::process::id(),
                stamp % 1_000_000_000
            ),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    fn config(&self, log: &str, request_id: &str, locations: &str) -> String {
        #[cfg(windows)]
        let control_section = format!("[server.control]\nname = \"{}\"\n\n", self.control_name);
        #[cfg(not(windows))]
        let control_section = "";
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n\n{control_section}[server.log]\n{log}\n\n\
             [server.request_id]\n{request_id}\n\n\
             [server.access_log]\npath = \"access.jsonl\"\n\n\
             [[hosts]]\nname = \"localhost\"\naliases = [\"127.0.0.1\"]\n\n{locations}\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = \"public\"\n"
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}

/// Starts the binary and reads its listening address from the server log
/// file, which is where that line goes once `[server.log]` names a path.
async fn start(config: &Path, log: &Path) -> (Child, String) {
    let child = Command::new(env!("CARGO_BIN_EXE_hamster-wheel"))
        .arg("--config")
        .arg(config)
        .current_dir(config.parent().unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("the server binary should start");
    let address = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(address) = fs::read_to_string(log)
                .unwrap_or_default()
                .lines()
                .find_map(|line| {
                    let start = line.find("listening on http://")? + "listening on http://".len();
                    Some(line[start..].trim_end_matches("\"}").to_owned())
                })
            {
                return address;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the server should log its listener");
    (child, address)
}

#[cfg(unix)]
fn signal(child: &Child, name: &str) {
    let pid = child.id().expect("the server is running");
    let status = std::process::Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .status()
        .expect("kill should run");
    assert!(status.success(), "kill -{name} {pid}");
}

async fn trigger_reload(child: &Child, scratch: &Scratch) {
    #[cfg(unix)]
    {
        let _ = scratch;
        signal(child, "USR1");
    }
    #[cfg(windows)]
    {
        let _ = child;
        let _ = hamster_wheel::control::request(
            &scratch.control_name,
            hamster_wheel::control::Command::Reload,
        )
        .await
        .expect("control reload should reach the server");
    }
}

async fn stop(mut child: Child, scratch: &Scratch) {
    #[cfg(unix)]
    {
        let _ = scratch;
        signal(&child, "TERM");
    }
    #[cfg(windows)]
    {
        let answer = hamster_wheel::control::request(
            &scratch.control_name,
            hamster_wheel::control::Command::Stop,
        )
        .await
        .expect("control stop should reach the server");
        assert!(answer.starts_with("OK\n"), "{answer}");
    }
    let status = timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("graceful stop should end the process")
        .unwrap();
    assert!(status.success(), "{status}");
}

async fn request(address: &str, head: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = String::new();
    timeout(Duration::from_secs(15), stream.read_to_string(&mut answer))
        .await
        .expect("the server should answer")
        .unwrap();
    answer
}

fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    let head = response.split("\r\n\r\n").next()?;
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

async fn wait_for(path: &Path, needle: &str) -> Vec<String> {
    timeout(Duration::from_secs(10), async {
        loop {
            let found = lines(path);
            if found.iter().any(|line| line.contains(needle)) {
                return found;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{needle:?} never appeared in {}", path.display()))
}

#[tokio::test]
async fn json_lines_at_a_level_that_a_reload_may_change() {
    let scratch = Scratch::new("levels");
    let path = scratch.file("hamster.toml");
    let log = scratch.file("server.log");
    let settings = |level: &str| {
        scratch.config(
            &format!("level = \"{level}\"\nformat = \"json\"\npath = \"server.log\""),
            "",
            "",
        )
    };
    fs::write(&path, settings("info")).unwrap();
    let (child, address) = start(&path, &log).await;

    let first = lines(&log);
    assert!(
        first
            .iter()
            .all(|line| line.starts_with("{\"ts\":\"") && line.ends_with("\"}")),
        "{first:#?}"
    );
    assert!(
        first
            .iter()
            .any(|line| line.contains("\"level\":\"info\"")
                && line.contains("Server log level info")),
        "{first:#?}"
    );

    // Down to warn: the reload's own info line is no longer written.
    fs::write(&path, settings("warn")).unwrap();
    trigger_reload(&child, &scratch).await;
    sleep(Duration::from_millis(500)).await;
    assert!(
        request(
            &address,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .await
        .ends_with("index")
    );
    assert!(
        !lines(&log)
            .iter()
            .any(|line| line.contains("reload published")),
        "{:#?}",
        lines(&log)
    );

    // Back to info: this reload's line is written.
    fs::write(&path, settings("info")).unwrap();
    trigger_reload(&child, &scratch).await;
    let after = wait_for(&log, "reload published generation 3").await;
    assert!(!after.iter().any(|line| line.contains("generation 2 (was")));

    // The format is what a log shipper parses: a reload may not change it.
    fs::write(
        &path,
        scratch.config(
            "level = \"info\"\nformat = \"text\"\npath = \"server.log\"",
            "",
            "",
        ),
    )
    .unwrap();
    trigger_reload(&child, &scratch).await;
    let refused = wait_for(&log, "reload refused").await;
    assert!(
        refused
            .iter()
            .any(|line| line.contains("\"level\":\"error\"")
                && line.contains("server.log (other than level) changed")),
        "{refused:#?}"
    );
    stop(child, &scratch).await;
}

/// Answers one proxied request with the request head it received.
async fn echo_upstream() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let body = String::from_utf8_lossy(&head).into_owned();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (address, task)
}

fn access_records(path: &Path) -> Vec<String> {
    lines(path)
        .into_iter()
        .filter(|line| line.contains("\"kind\":\"access\""))
        .collect()
}

#[tokio::test]
async fn one_identifier_reaches_the_response_the_log_and_the_upstream() {
    let scratch = Scratch::new("request-id");
    let (upstream, upstream_task) = echo_upstream().await;
    let locations = format!(
        "[[hosts.locations]]\npath = \"/app\"\nhandler = \"proxy\"\n\n\
         [hosts.locations.proxy]\nupstream = \"http://{upstream}\"\n\n"
    );
    let path = scratch.file("hamster.toml");
    let log = scratch.file("server.log");
    fs::write(
        &path,
        scratch.config("path = \"server.log\"", "", &locations),
    )
    .unwrap();
    let (child, address) = start(&path, &log).await;

    // A client's own value is replaced by default, and naming the header in
    // `Connection` must not strip Hamster's assigned identifier before it
    // reaches the upstream.
    let answer = request(
        &address,
        "GET /app/x HTTP/1.1\r\nHost: localhost\r\nX-Request-Id: forged\r\nConnection: close, X-Request-Id\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let id = header(&answer, "x-request-id").expect("the response carries the identifier");
    assert_eq!(id.len(), 32, "{id}");
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let body = answer.split("\r\n\r\n").nth(1).unwrap();
    assert_eq!(header(body, "x-request-id"), Some(id), "{body}");
    assert!(!body.contains("forged"), "{body}");

    let records = timeout(Duration::from_secs(10), async {
        loop {
            let records = access_records(&scratch.file("access.jsonl"));
            if !records.is_empty() {
                return records;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an access record");
    assert!(
        records[0].contains(&format!("\"request_id\":\"{id}\"")),
        "{records:#?}"
    );

    // Trusted, a well-formed client value is kept and passed on.
    fs::write(
        &path,
        scratch.config(
            "path = \"server.log\"",
            "trust_incoming = true\nresponse_header = false",
            &locations,
        ),
    )
    .unwrap();
    trigger_reload(&child, &scratch).await;
    wait_for(&log, "reload published").await;
    let answer = request(
        &address,
        "GET /app/y HTTP/1.1\r\nHost: localhost\r\nX-Request-Id: lb-7f3a\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(header(&answer, "x-request-id"), None, "{answer}");
    let body = answer.split("\r\n\r\n").nth(1).unwrap();
    assert_eq!(header(body, "x-request-id"), Some("lb-7f3a"), "{body}");

    stop(child, &scratch).await;
    upstream_task.abort();
}

/// Names 1.1.1 started with: the server starts, says what they cost, and the
/// upstream sees what it saw then.
#[tokio::test]
async fn costly_identifier_names_start_with_a_warning() {
    let scratch = Scratch::new("request-id-names");
    let (upstream, upstream_task) = echo_upstream().await;
    let locations = format!(
        "[[hosts.locations]]\npath = \"/app\"\nhandler = \"proxy\"\n\n\
         [hosts.locations.proxy]\nupstream = \"http://{upstream}\"\n\n"
    );
    let path = scratch.file("hamster.toml");
    let log = scratch.file("server.log");
    let config = |section: &str| scratch.config("path = \"server.log\"", section, &locations);
    fs::write(&path, config("header = \"X_Request_Id\"")).unwrap();
    let (child, address) = start(&path, &log).await;
    wait_for(
        &log,
        "Request identifiers: header x_request_id has punctuation",
    )
    .await;

    let plain = "GET /app/x HTTP/1.1\r\nHost: localhost\r\nConnection: close, X_Request_Id\r\n\r\n";
    let answer = request(&address, plain).await;
    let id = header(&answer, "x_request_id").expect("the response carries the identifier");
    let body = answer.split("\r\n\r\n").nth(1).unwrap();
    assert_eq!(header(body, "x_request_id"), Some(id), "{body}");

    let answer = request(
        &address,
        "GET /app/x HTTP/1.1\r\nHost: localhost\r\nX-Request-Id: client\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(header(&answer, "x_request_id").is_some(), "{answer}");
    let body = answer.split("\r\n\r\n").nth(1).unwrap();
    assert_eq!(header(body, "x_request_id"), None, "{body}");

    // A header the proxy sets or removes stays the proxy's.
    for (generation, name, upstream_sees) in [
        (2, "X-Forwarded-For", Some("127.0.0.1")),
        (3, "X_Forwarded_For", None),
        (4, "X-Real-IP", None),
        (5, "Proxy", None),
        (6, "Forwarded", None),
        (7, "Keep-Alive", None),
    ] {
        fs::write(&path, config(&format!("header = \"{name}\""))).unwrap();
        trigger_reload(&child, &scratch).await;
        wait_for(&log, &format!("reload published generation {generation}")).await;
        let lower = name.to_ascii_lowercase();
        wait_for(&log, &format!("header {lower} is one the server sets")).await;
        let answer = request(
            &address,
            "GET /app/x HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{name}: {answer}");
        let body = answer.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(header(body, &lower), upstream_sees, "{name}: {body}");
    }

    stop(child, &scratch).await;
    upstream_task.abort();
}

#[tokio::test]
async fn text_lines_are_stamped_and_rotate_at_their_bound() {
    let scratch = Scratch::new("rotation");
    let path = scratch.file("hamster.toml");
    let log = scratch.file("server.log");
    fs::write(
        &path,
        scratch.config(
            "level = \"debug\"\npath = \"server.log\"\nrotate_bytes = 4096\nkeep = 2",
            "",
            "",
        ),
    )
    .unwrap();
    let (child, address) = start(&path, &log).await;
    let first = lines(&log);
    let stamped = first
        .iter()
        .all(|line| line.len() > 30 && line.as_bytes()[10] == b'T' && line[23..25].eq("Z "));
    assert!(stamped, "{first:#?}");
    assert!(
        first
            .iter()
            .any(|line| line[25..].starts_with("INFO  Hamster Wheel listening"))
    );

    // Each reload writes a line; enough of them cross the bound twice.
    timeout(Duration::from_secs(30), async {
        while !scratch.file("server.log.2").exists() {
            trigger_reload(&child, &scratch).await;
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("two archives");
    assert!(!scratch.file("server.log.3").exists());
    assert!(fs::metadata(&log).unwrap().len() <= 4096);
    assert!(
        request(
            &address,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .await
        .ends_with("index")
    );
    stop(child, &scratch).await;
}
