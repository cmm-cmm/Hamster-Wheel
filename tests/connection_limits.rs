//! The listeners when connections cannot be accepted: the real binary under a
//! low open-file limit, and clients that connect and reset at once. It has to
//! be a process of its own, because the limit is the process's.

use std::{
    io::{Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Server {
    child: Child,
    address: SocketAddr,
    configuration: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.configuration);
    }
}

/// Starts `command`, which must run the server with the configuration path
/// given as its last argument.
fn start(name: &str, mut command: Command) -> Server {
    let address = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port");
    let configuration = std::env::temp_dir().join(format!(
        "hamster-connection-limits-{name}-{}.toml",
        std::process::id()
    ));
    std::fs::write(
        &configuration,
        format!(
            "[server]\nlisten = \"{address}\"\nheader_read_timeout = 30\n\n\
             [[hosts]]\nname = \"localhost\"\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"not_found\"\n"
        ),
    )
    .expect("write the configuration");
    let child = command
        .arg(&configuration)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the server");
    let mut server = Server {
        child,
        address,
        configuration,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while TcpStream::connect(address).is_err() {
        assert!(Instant::now() < deadline, "the server never listened");
        assert!(server.running(), "the server ended while starting");
        std::thread::sleep(Duration::from_millis(20));
    }
    server
}

impl Server {
    fn running(&mut self) -> bool {
        self.child.try_wait().expect("look at the server").is_none()
    }

    /// The status line of one request on a connection of its own.
    fn status_line(&self) -> std::io::Result<String> {
        let mut stream = TcpStream::connect(self.address)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        Ok(answer.lines().next().unwrap_or_default().to_owned())
    }
}

/// More clients than the process may open files wait for a turn, and are
/// served as soon as some of the others leave.
#[cfg(target_os = "linux")]
#[test]
fn more_connections_than_open_files_wait_for_a_turn() {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("ulimit -n 64 && exec \"$0\" --config \"$1\"")
        .arg(env!("CARGO_BIN_EXE_hamster-wheel"));
    let mut server = start("open-files", command);

    let crowd: Vec<_> = (0..150)
        .map(|_| TcpStream::connect(server.address).expect("the kernel queues the connection"))
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    assert!(server.running(), "the server ended with too many clients");

    drop(crowd);
    assert_eq!(
        server.status_line().expect("an answer once clients left"),
        "HTTP/1.1 404 Not Found"
    );
    assert!(server.running());
}

/// A client that resets its connection before the server has accepted it is
/// an error of that one connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serving_goes_on_after_clients_that_reset_at_once() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hamster-wheel"));
    command.arg("--config");
    let mut server = start("resets", command);

    let address = server.address;
    let clients: Vec<_> = (0..8)
        .map(|_| {
            tokio::spawn(async move {
                for _ in 0..250 {
                    let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
                    // Close with a reset instead of an orderly end.
                    socket.set_zero_linger().expect("set SO_LINGER");
                    let _ = socket.connect(address).await;
                }
            })
        })
        .collect();
    for client in clients {
        client.await.expect("a client task");
    }
    assert!(server.running(), "the server ended after client resets");
    assert_eq!(
        server.status_line().expect("an answer after the resets"),
        "HTTP/1.1 404 Not Found"
    );
}
