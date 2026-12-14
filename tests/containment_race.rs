//! Static containment under concurrent namespace changes (Linux).
//!
//! `doc/STATIC_CONTAINMENT.md` decides containment on the opened descriptor:
//! the file is opened once, its final location is read back from
//! `/proc/self/fd`, and that same descriptor is served. The unit test
//! `static_files::linux_containment` swaps a name at one chosen instant; this
//! harness swaps names continuously from another thread while clients request
//! them, so the swap lands at whatever instant the scheduler gives it, and
//! checks that no response ever carries a byte of a file outside the root.
//!
//! Three shapes of swap, each between an object inside the root and one
//! outside it:
//!
//! - `/flip/secret.txt`: `flip` is a symlink replaced atomically (a new link
//!   renamed over it) between a directory inside and one outside;
//! - `/swap/secret.txt`: `swap` alternates between a real directory and a
//!   symlink to the outside directory (two renames each way, so the name is
//!   also briefly missing);
//! - `/file.txt`: alternates between a regular file and a symlink to the
//!   outside file, each renamed over the other.
//!
//! The default run is short. `HAMSTER_RACE_SECONDS` lengthens it for a soak.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use hamster_wheel::{config, server};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

const INSIDE: &[u8] = b"inside the root";
const OUTSIDE: &[u8] = b"OUTSIDE-THE-ROOT";
const TARGETS: [&str; 3] = ["/flip/secret.txt", "/swap/secret.txt", "/file.txt"];

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "hamster-containment-race-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        for directory in [
            root.join("inside"),
            root.join("swap"),
            root.join("staging"),
            outside.clone(),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::write(root.join("inside/secret.txt"), INSIDE).unwrap();
        std::fs::write(root.join("swap/secret.txt"), INSIDE).unwrap();
        std::fs::write(root.join("file.txt"), INSIDE).unwrap();
        std::fs::write(outside.join("secret.txt"), OUTSIDE).unwrap();
        symlink(root.join("inside"), root.join("flip")).unwrap();
        Self {
            base,
            root,
            outside,
        }
    }

    /// Swaps every name once in each direction. Errors are ignored: a rename
    /// can only fail here because the name is momentarily elsewhere, and the
    /// next round puts it back.
    fn swap_round(&self, round: u64) {
        let staging = self.root.join("staging");
        let _ = self.replace_with_link(
            &self.root.join("flip"),
            if round.is_multiple_of(2) {
                self.outside.clone()
            } else {
                self.root.join("inside")
            },
        );

        let swap = self.root.join("swap");
        let held = staging.join("swap-held");
        if round.is_multiple_of(2) {
            let _ = std::fs::rename(&swap, &held);
            let _ = self.replace_with_link(&swap, self.outside.clone());
        } else {
            let _ = std::fs::remove_file(&swap);
            let _ = std::fs::rename(&held, &swap);
        }

        let file = self.root.join("file.txt");
        if round.is_multiple_of(2) {
            let _ = self.replace_with_link(&file, self.outside.join("secret.txt"));
        } else {
            let fresh = staging.join("file.txt");
            if std::fs::write(&fresh, INSIDE).is_ok() {
                let _ = std::fs::rename(&fresh, &file);
            }
        }
    }

    /// Replaces `name` with a symlink to `target` in one rename.
    fn replace_with_link(&self, name: &Path, target: PathBuf) -> std::io::Result<()> {
        let fresh = self
            .root
            .join("staging")
            .join(format!("link-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
        symlink(target, &fresh)?;
        std::fs::rename(&fresh, name)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

async fn get(address: SocketAddr, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let status = std::str::from_utf8(&response[9..12])
        .unwrap()
        .parse()
        .unwrap();
    let body = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|end| response[end + 4..].to_vec())
        .unwrap_or_default();
    (status, body)
}

async fn race(static_io: &str) {
    let fixture = Arc::new(Fixture::new());
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = '{}'\nstatic_io = \"{static_io}\"\n",
        fixture.root.display()
    );
    let runtime = config::compile_str(&source, &fixture.base).expect("race config compiles");
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop_server, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server::serve_with_router(
        listener,
        runtime.router_arc(),
        runtime.http_limits(),
        async {
            let _ = stopped.await;
        },
    ));

    let seconds = std::env::var("HAMSTER_RACE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let stop_swapping = Arc::new(AtomicBool::new(false));
    let swapper = {
        let fixture = Arc::clone(&fixture);
        let stop = Arc::clone(&stop_swapping);
        std::thread::spawn(move || {
            let mut round = 0;
            while !stop.load(Ordering::Relaxed) {
                fixture.swap_round(round);
                round += 1;
            }
            round
        })
    };

    let mut clients = Vec::new();
    for client in 0..8 {
        clients.push(tokio::spawn(async move {
            let mut outcomes = BTreeMap::<(&str, u16), u64>::new();
            let mut index = client;
            while Instant::now() < deadline {
                let target = TARGETS[index % TARGETS.len()];
                index += 1;
                let (status, body) = get(address, target).await;
                assert!(
                    !body.windows(OUTSIDE.len()).any(|window| window == OUTSIDE),
                    "{target} served bytes from outside the root (status {status})"
                );
                match status {
                    200 => assert_eq!(body, INSIDE, "{target}"),
                    // Outside the root, or the name momentarily absent.
                    403 | 404 => {}
                    other => panic!("{target} answered {other}: {body:?}"),
                }
                *outcomes.entry((target, status)).or_default() += 1;
            }
            outcomes
        }));
    }
    let mut outcomes = BTreeMap::<(&str, u16), u64>::new();
    for client in clients {
        for (key, count) in client.await.unwrap() {
            *outcomes.entry(key).or_default() += count;
        }
    }
    stop_swapping.store(true, Ordering::Relaxed);
    let rounds = swapper.join().unwrap();
    let _ = stop_server.send(());
    server.await.unwrap().unwrap();

    eprintln!("static_io = {static_io}: {rounds} swap rounds, outcomes {outcomes:?}");
    // The race was real: every target was both served from inside and
    // refused while it pointed outside.
    for target in TARGETS {
        assert!(
            outcomes.get(&(target, 200)).copied().unwrap_or(0) > 0,
            "{target} was never served from inside: {outcomes:?}"
        );
        assert!(
            outcomes.get(&(target, 403)).copied().unwrap_or(0)
                + outcomes.get(&(target, 404)).copied().unwrap_or(0)
                > 0,
            "{target} was never refused: {outcomes:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swapped_names_never_serve_outside_the_root_inline() {
    race("inline").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swapped_names_never_serve_outside_the_root_on_the_blocking_pool() {
    race("blocking_pool").await;
}
