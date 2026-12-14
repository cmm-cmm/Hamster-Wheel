#![cfg(target_os = "linux")]
//! systemd notifications from a real server process (`src/sd_notify.rs`).
//!
//! The test plays systemd: it binds the datagram socket a `Type=notify` unit
//! would, names it in `NOTIFY_SOCKET`, starts the built binary, and reads
//! what the server sends at start, on a configuration reload (SIGUSR1), as
//! watchdog pings and when it drains (SIGTERM).

use std::{
    fs,
    os::unix::net::UnixDatagram,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/sd-notify-tests")
            .join(format!("{}-{stamp}", std::process::id()));
        fs::create_dir_all(directory.join("public")).unwrap();
        fs::write(directory.join("public/index.html"), "ok").unwrap();
        fs::write(
            directory.join("hamster.toml"),
            "[server]\nlisten = \"127.0.0.1:0\"\n\n[[hosts]]\nname = \"localhost\"\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = \"public\"\n",
        )
        .unwrap();
        Self(directory)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Every message received before `deadline` that contains `wanted`, or a
/// panic naming what did arrive.
fn wait_for(socket: &UnixDatagram, wanted: &str, deadline: Duration) -> Vec<String> {
    let start = Instant::now();
    let mut seen = Vec::new();
    let mut buffer = [0_u8; 4096];
    while start.elapsed() < deadline {
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        if let Ok(length) = socket.recv(&mut buffer) {
            let message = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let found = message.contains(wanted);
            seen.push(message);
            if found {
                return seen;
            }
        }
    }
    panic!("no notification containing {wanted:?} within {deadline:?}; received {seen:?}");
}

fn signal(pid: u32, name: &str) {
    let status = Command::new("kill")
        .args([&format!("-{name}"), &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn run_with(socket_name: &str, socket: &UnixDatagram, scratch: &Scratch) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hamster-wheel"))
        .arg("--config")
        .arg(scratch.0.join("hamster.toml"))
        .current_dir(&scratch.0)
        .env("NOTIFY_SOCKET", socket_name)
        .env("WATCHDOG_USEC", "200000")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the server binary should start");
    let pid = child.id();

    let started = wait_for(socket, "READY=1", Duration::from_secs(20));
    let ready = started.last().unwrap();
    assert!(ready.contains(&format!("MAINPID={pid}")), "{ready}");
    assert!(
        ready.contains("STATUS=Serving configuration generation 1"),
        "{ready}"
    );
    // WATCHDOG_USEC=200000 asks for a ping at least every 100 ms.
    wait_for(socket, "WATCHDOG=1", Duration::from_secs(2));

    signal(pid, "USR1");
    let reload = wait_for(socket, "RELOADING=1", Duration::from_secs(5));
    let reloading = reload.last().unwrap();
    assert!(reloading.contains("MONOTONIC_USEC="), "{reloading}");
    let after = wait_for(socket, "READY=1", Duration::from_secs(10));
    assert!(
        after
            .last()
            .unwrap()
            .contains("STATUS=Serving configuration generation 2"),
        "{after:?}"
    );

    signal(pid, "TERM");
    wait_for(socket, "STOPPING=1", Duration::from_secs(10));
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "server did not exit"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_notify_unit_hears_ready_reload_watchdog_and_stopping() {
    let scratch = Scratch::new();
    let path = scratch.0.join("notify.sock");
    let socket = UnixDatagram::bind(&path).unwrap();
    run_with(path.to_str().unwrap(), &socket, &scratch);
}

#[test]
fn an_abstract_notify_socket_is_reached_too() {
    use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};

    let scratch = Scratch::new();
    let name = format!("hamster-sd-notify-{}", std::process::id());
    let socket =
        UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
    run_with(&format!("@{name}"), &socket, &scratch);
}

#[test]
fn without_notify_socket_the_server_starts_as_before() {
    let scratch = Scratch::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hamster-wheel"))
        .arg("--config")
        .arg(scratch.0.join("hamster.toml"))
        .current_dir(&scratch.0)
        .env_remove("NOTIFY_SOCKET")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The listening line is printed before the server would notify; the
    // process must still be running a moment later.
    use std::io::{BufRead, BufReader};
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let listening = lines
        .by_ref()
        .map_while(Result::ok)
        .find(|line| line.contains("listening on http://"));
    assert!(listening.is_some());
    std::thread::sleep(Duration::from_millis(200));
    assert!(child.try_wait().unwrap().is_none(), "server exited");
    signal(child.id(), "TERM");
    assert!(child.wait().unwrap().success());
}
