#![cfg(unix)]
//! Signals delivered to a real server process on Unix.
//!
//! `doc/LINUX_VERIFICATION.md` once listed SIGTERM as unhandled, and the
//! handler added in `96aa0b1` was compiled but never exercised on Linux.
//! These tests run the built binary, send the signal with `kill`, and read
//! what the process did from its exit status and its lifecycle log.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    time::timeout,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/signal-tests")
            .join(format!("{tag}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(directory.join("one")).unwrap();
        fs::create_dir_all(directory.join("two")).unwrap();
        fs::write(directory.join("one/index.html"), "one").unwrap();
        fs::write(directory.join("two/index.html"), "two").unwrap();
        Self(directory)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn static_config(root: &str) -> String {
    format!(
        "[server]\nlisten = \"127.0.0.1:0\"\n\n[server.access_log]\npath = \"log.jsonl\"\n\n\
         [[hosts]]\nname = \"localhost\"\naliases = [\"127.0.0.1\"]\n\n\
         [[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = \"{root}\"\n"
    )
}

struct Running {
    child: Child,
    address: String,
}

async fn start(config: &Path) -> Running {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hamster-wheel"))
        .arg("--config")
        .arg(config)
        .current_dir(config.parent().unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("the server binary should start");
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let address = timeout(Duration::from_secs(20), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(address) = line.strip_prefix("Hamster Wheel listening on http://") {
                return address.to_owned();
            }
        }
        panic!("the server exited before listening");
    })
    .await
    .expect("the server should report its listener");
    // Keep draining stdout so the server never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    Running { child, address }
}

fn signal(child: &Child, name: &str) {
    let pid = child.id().expect("the server is running");
    let status = std::process::Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .status()
        .expect("kill should run");
    assert!(status.success(), "kill -{name} {pid}");
}

async fn get(address: &str, target: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let head = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = String::new();
    timeout(Duration::from_secs(15), stream.read_to_string(&mut answer))
        .await
        .expect("the server should answer")
        .unwrap();
    answer
}

fn lifecycle(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("\"kind\":\"lifecycle\""))
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn sigterm_drains_and_exits_cleanly() {
    let scratch = Scratch::new("sigterm");
    let config = scratch.file("hamster.toml");
    fs::write(&config, static_config("one")).unwrap();
    let mut running = start(&config).await;

    assert!(get(&running.address, "/").await.ends_with("one"));
    signal(&running.child, "TERM");
    let status = timeout(Duration::from_secs(15), running.child.wait())
        .await
        .expect("SIGTERM should end the process")
        .unwrap();
    assert!(status.success(), "a drained stop exits 0, got {status}");

    let records = lifecycle(&scratch.file("log.jsonl"));
    assert!(
        records
            .iter()
            .any(|record| record.contains("\"event\":\"draining\"")
                && record.contains("\"trigger\":\"sigterm\"")),
        "{records:#?}"
    );
    assert!(
        records
            .iter()
            .any(|record| record.contains("\"event\":\"stopped\"")
                && record.contains("\"graceful\":true")),
        "{records:#?}"
    );
}

#[tokio::test]
async fn sigusr1_publishes_an_edited_configuration() {
    let scratch = Scratch::new("sigusr1");
    let config = scratch.file("hamster.toml");
    fs::write(&config, static_config("one")).unwrap();
    let mut running = start(&config).await;
    assert!(get(&running.address, "/").await.ends_with("one"));

    fs::write(&config, static_config("two")).unwrap();
    signal(&running.child, "USR1");
    let published = timeout(Duration::from_secs(10), async {
        loop {
            if get(&running.address, "/").await.ends_with("two") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(published.is_ok(), "SIGUSR1 should publish the edited root");

    signal(&running.child, "TERM");
    let status = timeout(Duration::from_secs(15), running.child.wait())
        .await
        .expect("SIGTERM should end the process")
        .unwrap();
    assert!(status.success());
}

/// SIGHUP's default action kills the process. A server without TLS has no
/// certificates to reload, and once let SIGHUP end it with no drain; log
/// rotation tools and operators send it expecting a reload.
#[tokio::test]
async fn sighup_without_tls_leaves_the_server_running() {
    let scratch = Scratch::new("sighup");
    let config = scratch.file("hamster.toml");
    fs::write(&config, static_config("one")).unwrap();
    let mut running = start(&config).await;

    signal(&running.child, "HUP");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        running.child.try_wait().unwrap().is_none(),
        "SIGHUP must not stop a server that has no TLS listener"
    );
    assert!(get(&running.address, "/").await.ends_with("one"));

    signal(&running.child, "TERM");
    let status = timeout(Duration::from_secs(15), running.child.wait())
        .await
        .expect("SIGTERM should end the process")
        .unwrap();
    assert!(status.success());
}

/// SIGUSR2's default action ends the process, so a server with no PHP must
/// take it and carry on.
#[tokio::test]
async fn sigusr2_without_php_workers_leaves_the_server_running() {
    let scratch = Scratch::new("sigusr2-static");
    fs::create_dir(scratch.file("public")).unwrap();
    fs::write(scratch.file("public").join("index.html"), "page").unwrap();
    let config = scratch.file("hamster.toml");
    fs::write(&config, static_config("public")).unwrap();
    let mut running = start(&config).await;
    signal(&running.child, "USR2");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(running.child.try_wait().unwrap().is_none());
    let answer = get(&running.address, "/").await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
}

#[tokio::test]
#[ignore = "requires the local PHP distribution at php/8.5/php"]
async fn sigusr2_loads_new_php_code_and_sigusr1_does_not() {
    let scratch = Scratch::new("sigusr2-php");
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let release = scratch.file("release.php");
    fs::write(&release, "<?php return 'v1';").unwrap();
    let config = scratch.file("hamster.toml");
    fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n\n[server.access_log]\npath = \"log.jsonl\"\n\n\
             [[hosts]]\nname = \"localhost\"\naliases = [\"127.0.0.1\"]\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\
             [hosts.locations.php]\nexecutable = \"{}\"\nscript = \"{}\"\nworkers = 2\n\
             [hosts.locations.php.env]\nHAMSTER_TEST_RELEASE = \"{}\"\n",
            repo.join("php/8.5/php").display(),
            repo.join("fixtures/php-worker/release_worker.php")
                .display(),
            release.display(),
        ),
    )
    .unwrap();
    let running = start(&config).await;
    fs::write(&release, "<?php return 'v2';").unwrap();

    signal(&running.child, "USR1");
    timeout(Duration::from_secs(10), async {
        while !lifecycle(&scratch.file("log.jsonl"))
            .iter()
            .any(|line| line.contains("reload_published"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("SIGUSR1 should publish");
    let answer = get(&running.address, "/").await;
    assert!(answer.contains("\r\n\r\nv1 "), "{answer}");

    signal(&running.child, "USR2");
    timeout(Duration::from_secs(10), async {
        // Both workers answer in turn once they are replaced.
        let mut new = 0;
        while new < 4 {
            let answer = get(&running.address, "/").await;
            assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
            new = if answer.contains("\r\n\r\nv2 ") {
                new + 1
            } else {
                0
            };
        }
    })
    .await
    .expect("SIGUSR2 should replace the workers");
}

#[tokio::test]
#[ignore = "requires the local PHP distribution at php/8.5/php"]
async fn sigterm_lets_an_accepted_php_request_finish() {
    let scratch = Scratch::new("sigterm-php");
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config = scratch.file("hamster.toml");
    fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n\n[server.access_log]\npath = \"log.jsonl\"\n\n\
             [[hosts]]\nname = \"localhost\"\naliases = [\"127.0.0.1\"]\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\
             [hosts.locations.php]\nexecutable = \"{}\"\nscript = \"{}\"\nworkers = 1\n",
            repo.join("php/8.5/php").display(),
            repo.join("fixtures/php-worker/worker.php").display(),
        ),
    )
    .unwrap();
    let mut running = start(&config).await;

    let address = running.address.clone();
    let in_flight = tokio::spawn(async move { get(&address, "/delay?ms=1500").await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    signal(&running.child, "TERM");

    let answer = in_flight.await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.ends_with("delayed"), "{answer}");
    let status = timeout(Duration::from_secs(20), running.child.wait())
        .await
        .expect("SIGTERM should end the process after the drain")
        .unwrap();
    assert!(status.success(), "{status}");
}

/// Direct children of `pid`, read from every thread's `children` list.
#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
    let mut found = Vec::new();
    for task in fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
        let list = fs::read_to_string(task.unwrap().path().join("children")).unwrap_or_default();
        found.extend(
            list.split_whitespace()
                .map(|child| child.parse::<u32>().unwrap()),
        );
    }
    found
}

#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    // A killed child of a dead parent is reaped by init; until then it is a
    // zombie, which no longer runs.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| {
            let state = stat.rsplit_once(") ").map(|(_, rest)| rest.as_bytes()[0]);
            state != Some(b'Z') && state != Some(b'X')
        })
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires the local PHP distribution at php/8.5/php"]
async fn sigkill_takes_a_busy_php_worker_with_the_server() {
    let scratch = Scratch::new("sigkill-php");
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config = scratch.file("hamster.toml");
    fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n\n\
             [[hosts]]\nname = \"localhost\"\naliases = [\"127.0.0.1\"]\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\
             [hosts.locations.php]\nexecutable = \"{}\"\nscript = \"{}\"\nworkers = 2\n",
            repo.join("php/8.5/php").display(),
            repo.join("fixtures/php-worker/worker.php").display(),
        ),
    )
    .unwrap();
    let mut running = start(&config).await;
    let workers = children(running.child.id().unwrap());
    assert_eq!(workers.len(), 2, "{workers:?}");

    // One worker is inside a 20 s request, so it would not read EOF on its
    // stdin until long after the server is gone.
    let address = running.address.clone();
    let in_flight = tokio::spawn(async move {
        let mut stream = TcpStream::connect(&address).await.unwrap();
        stream
            .write_all(b"GET /delay?ms=20000 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut sink = Vec::new();
        let _ = stream.read_to_end(&mut sink).await;
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    signal(&running.child, "KILL");
    running.child.wait().await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while workers.iter().any(|&pid| alive(pid)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "workers {workers:?} outlived the killed server"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    in_flight.abort();
}
