mod support;

use support::PHP_RELATIVE_PATH;

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod common;

use hamster_wheel::{
    config,
    php_worker::{PoolSnapshot, WorkerLifecycleState, WorkerSpawnReason},
    server,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{Mutex, oneshot},
    task::JoinHandle,
};

struct TestServer {
    address: SocketAddr,
    runtime: Arc<config::RuntimeConfig>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

// External Laravel/PMS probes share one optimized scratch application and can
// perform real database/session work. Serializing only those probes prevents
// concurrent bootstrap from turning the fixed five-second product timeout into
// a harness artifact; ordinary PHP worker integration tests remain parallel.
static LARAVEL_APP_TEST_LOCK: Mutex<()> = Mutex::const_new(());

impl TestServer {
    async fn start() -> Self {
        Self::start_with(1, 32).await
    }

    async fn start_with(workers: usize, queue_capacity: usize) -> Self {
        Self::start_with_policy(workers, queue_capacity, None, None).await
    }

    async fn start_with_policy(
        workers: usize,
        queue_capacity: usize,
        max_requests: Option<u64>,
        max_worker_age: Option<u64>,
    ) -> Self {
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
        let runtime = Arc::new(php_runtime_with_script(
            workers,
            queue_capacity,
            max_requests,
            max_worker_age,
            &script,
        ));
        Self::start_runtime(runtime).await
    }

    async fn start_runtime(runtime: Arc<config::RuntimeConfig>) -> Self {
        runtime
            .start_workers()
            .await
            .expect("PHP worker should reach READY");
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .expect("test listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let router = runtime.router_arc();
        let http_limits = runtime.http_limits();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            server::serve_with_router(listener, router, http_limits, async {
                let _ = shutdown_rx.await;
            })
            .await
        });
        Self {
            address,
            runtime,
            shutdown_tx: Some(shutdown_tx),
            task,
        }
    }

    async fn request(&self, request: &[u8]) -> Vec<u8> {
        request_at(self.address, request).await
    }

    async fn stop(mut self) {
        self.shutdown_tx
            .take()
            .expect("shutdown sender should exist")
            .send(())
            .expect("server should still be running");
        self.task
            .await
            .expect("server task should finish")
            .expect("server should stop cleanly");
        self.runtime
            .shutdown_workers()
            .await
            .expect("PHP worker should stop cleanly");
        assert!(
            self.runtime
                .php_workers()
                .iter()
                .all(|pool| pool.pids().is_empty())
        );
    }
}

async fn request_at(address: SocketAddr, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(address)
        .await
        .expect("client should connect");
    stream
        .write_all(request)
        .await
        .expect("request should be written");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("response should be read");
    response
}

async fn request_at_from(
    address: SocketAddr,
    source_ip: Ipv4Addr,
    request: &[u8],
) -> (Vec<u8>, SocketAddr) {
    let socket = TcpSocket::new_v4().expect("IPv4 client socket should be created");
    socket
        .bind(SocketAddr::new(IpAddr::V4(source_ip), 0))
        .expect("loopback source address should bind");
    let mut stream = socket
        .connect(address)
        .await
        .expect("client should connect");
    let client = stream
        .local_addr()
        .expect("client should have a local endpoint");
    stream
        .write_all(request)
        .await
        .expect("request should be written");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("response should be read");
    (response, client)
}

fn php_runtime_with_script(
    workers: usize,
    queue_capacity: usize,
    max_requests: Option<u64>,
    max_worker_age: Option<u64>,
    script: &Path,
) -> config::RuntimeConfig {
    php_runtime_with_script_at(
        workers,
        queue_capacity,
        max_requests,
        max_worker_age,
        script,
        "127.0.0.1:8080",
    )
}

fn php_runtime_with_script_at(
    workers: usize,
    queue_capacity: usize,
    max_requests: Option<u64>,
    max_worker_age: Option<u64>,
    script: &Path,
    listen: &str,
) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let mut source = format!(
        "[server]\nlisten = \"{listen}\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = {workers}\nqueue_capacity = {queue_capacity}\n",
        toml_literal(&executable),
        toml_literal(script)
    );
    if let Some(max_requests) = max_requests {
        source.push_str(&format!("max_requests = {max_requests}\n"));
    }
    if let Some(max_worker_age) = max_worker_age {
        source.push_str(&format!("max_worker_age = {max_worker_age}\n"));
    }
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP runtime config should compile")
}

fn php_runtime_with_body_policy(
    workers: usize,
    queue_capacity: usize,
    max_connections: usize,
    body_read_timeout: u64,
    script: &Path,
) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\nmax_connections = {max_connections}\nbody_read_timeout = {body_read_timeout}\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = {workers}\nqueue_capacity = {queue_capacity}\n",
        toml_literal(&executable),
        toml_literal(script)
    );
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP body policy config should compile")
}

fn php_runtime_with_env(
    workers: usize,
    script: &Path,
    env: &[(&str, &str)],
) -> config::RuntimeConfig {
    php_runtime_with_env_and_early_response(workers, script, env, false)
}

fn php_runtime_with_env_and_early_response(
    workers: usize,
    script: &Path,
    env: &[(&str, &str)],
    respond_before_cleanup: bool,
) -> config::RuntimeConfig {
    php_runtime_with_env_options(workers, script, env, respond_before_cleanup, "")
}

/// `options` is appended to the `[hosts.locations.php]` table as TOML lines.
fn php_runtime_with_env_options(
    workers: usize,
    script: &Path,
    env: &[(&str, &str)],
    respond_before_cleanup: bool,
    options: &str,
) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let mut source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = {workers}\nqueue_capacity = 8\nrespond_before_cleanup = {respond_before_cleanup}\n{options}\n[hosts.locations.php.env]\n",
        toml_literal(&executable),
        toml_literal(script)
    );
    for (name, value) in env {
        source.push_str(&format!("{name} = \"{value}\"\n"));
    }
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP runtime config with env should compile")
}

/// Nothing on standard error but the one warning that depends on this PHP's
/// own settings.
#[cfg(windows)]
fn assert_no_unexpected(diagnostics: &[String]) {
    let unexpected: Vec<_> = diagnostics
        .iter()
        .filter(|line| !line.contains("runs without OPcache"))
        .collect();
    assert!(
        unexpected.is_empty(),
        "unexpected diagnostics: {diagnostics:?}"
    );
}

fn marker_path(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "hamster-wheel-{name}-{}-{unique}.marker",
        std::process::id()
    ))
}

fn url_encode(value: &Path) -> String {
    value
        .to_string_lossy()
        .as_bytes()
        .iter()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (*byte as char).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

async fn wait_for_marker(path: &Path) -> String {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            // PHP's file_put_contents creates the file before it writes the
            // pid, so an existing but empty marker is not there yet; every
            // marker the fixtures write has content.
            if let Ok(value) = tokio::fs::read_to_string(path).await
                && !value.is_empty()
            {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("PHP marker should appear")
}

async fn wait_for_pool(
    pool: &hamster_wheel::php_worker::PhpWorkerPool,
    predicate: impl Fn(&PoolSnapshot) -> bool,
) -> PoolSnapshot {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = pool.snapshot();
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker pool must reach the expected lifecycle state; last snapshot: {snapshot:#?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn marker_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn all_workers_live(snapshot: &PoolSnapshot) -> bool {
    snapshot.workers.iter().all(|worker| {
        worker.pid.is_some()
            && matches!(
                worker.state,
                WorkerLifecycleState::Ready | WorkerLifecycleState::Busy
            )
    })
}

#[cfg(windows)]
async fn kill_process(pid: u32) {
    let status = tokio::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status()
        .await
        .expect("taskkill must be available on Windows");
    assert!(status.success(), "taskkill must terminate PHP PID {pid}");
}

#[cfg(windows)]
async fn process_exists(pid: u32) -> bool {
    let output = tokio::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .await
        .expect("tasklist must be available on Windows");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

/// Kills the process and returns once it has stopped running. `kill` returns
/// when the signal is sent, not when the process is gone; `taskkill /F` returns
/// after termination. Tests that kill an idle worker and then send a request
/// rely on the worker already being dead, so wait for it here.
#[cfg(not(windows))]
async fn kill_process(pid: u32) {
    let status = tokio::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .await
        .expect("kill must be available");
    assert!(status.success(), "kill must terminate PHP PID {pid}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while process_exists(pid).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "PHP PID {pid} kept running after SIGKILL"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Whether the process is still running. A killed child stays a zombie until
/// its parent reaps it, but it no longer runs; `tasklist` does not list exited
/// processes either, so both platforms answer the same question.
#[cfg(not(windows))]
async fn process_exists(pid: u32) -> bool {
    let Ok(stat) = tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await else {
        return false;
    };
    // The state follows the parenthesised command name, which may itself
    // contain spaces or parentheses.
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z")
}

fn close_request(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").into_bytes()
}

fn toml_literal(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

fn split_response(response: &[u8]) -> (&[u8], &[u8]) {
    let boundary = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response should have a header boundary");
    (&response[..boundary + 4], &response[boundary + 4..])
}

async fn read_response_head(stream: &mut TcpStream) -> Vec<u8> {
    let mut response = Vec::new();
    loop {
        if let Some(index) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            return response[..index + 4].to_vec();
        }
        let mut chunk = [0_u8; 512];
        let count = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
            .await
            .expect("response header timeout")
            .expect("read response header");
        assert_ne!(count, 0, "connection closed before response headers");
        response.extend_from_slice(&chunk[..count]);
    }
}

fn response_cookie_header(headers: &[u8]) -> String {
    std::str::from_utf8(headers)
        .expect("response headers should be UTF-8")
        .split("\r\n")
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.trim().split(';').next().unwrap().to_owned())
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn json_number(body: &[u8], field: &str) -> u64 {
    let body = std::str::from_utf8(body).expect("state response should be UTF-8");
    let marker = format!("\"{field}\":");
    let start = body.find(&marker).expect("state field should exist") + marker.len();
    let end = body[start..]
        .find(|character: char| !character.is_ascii_digit())
        .map_or(body.len(), |offset| start + offset);
    body[start..end]
        .parse()
        .expect("state field should be numeric")
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn laravel_request_reconstruction_passes_its_own_checks() {
    // The repository does not vendor a Laravel application, so the worker's
    // request reconstruction is covered by a PHP script that checks itself
    // against a stub UploadedFile. Cookie parsing, multipart splitting and
    // PHP-style field names are where the defects were, and none of them needs
    // a framework to test.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let output = tokio::process::Command::new(executable)
        .arg(root.join("fixtures/php-worker/laravel_request_test.php"))
        .output()
        .await
        .expect("php must be runnable");
    assert!(
        output.status.success(),
        "request reconstruction checks failed:
{}
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("checks passed"),
        "the check script must report what it verified"
    );
}

fn metadata_multi_pool_runtime(script: &Path) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"one.test\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nqueue_capacity = 8\n\n[[hosts]]\nname = \"two.test\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nqueue_capacity = 8\n",
        toml_literal(&executable),
        toml_literal(script),
        toml_literal(&executable),
        toml_literal(script),
    );
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("multi-pool metadata config should compile")
}

async fn read_one_response(stream: &mut TcpStream) -> Vec<u8> {
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        assert!(
            response.len() < 16 * 1024,
            "response head exceeded test limit"
        );
        let mut byte = [0_u8; 1];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut byte))
            .await
            .expect("response head timeout")
            .expect("response head should be complete");
        response.push(byte[0]);
    }
    let head = std::str::from_utf8(&response).expect("response head should be UTF-8");
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .expect("buffered PHP response should have Content-Length");
    let head_length = response.len();
    response.resize(head_length + length, 0);
    tokio::time::timeout(
        Duration::from_secs(2),
        stream.read_exact(&mut response[head_length..]),
    )
    .await
    .expect("response body timeout")
    .expect("response body should be complete");
    response
}

fn assert_json_string(body: &[u8], field: &str, expected: &str) {
    let body = std::str::from_utf8(body).expect("JSON response should be UTF-8");
    let needle = format!("\"{field}\":\"{expected}\"");
    let slash_escaped = format!("\"{field}\":\"{}\"", expected.replace('/', "\\/"));
    assert!(
        body.contains(&needle) || body.contains(&slash_escaped),
        "missing {needle} in {body}"
    );
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn protocol_php_decoder_passes_adversarial_checks() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    assert!(executable.is_file());
    let output = tokio::process::Command::new(executable)
        .arg(root.join("fixtures/php-worker/protocol_test.php"))
        .output()
        .await
        .expect("php must be runnable");
    assert!(
        output.status.success(),
        "protocol checks failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"47 checks passed\n");
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn php_process_state_of_one_request_is_put_back_before_the_next() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    assert!(executable.is_file());
    let output = tokio::process::Command::new(executable)
        .arg(root.join("fixtures/php-worker/process_state_test.php"))
        .output()
        .await
        .expect("php must be runnable");
    assert!(
        output.status.success(),
        "process state checks failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"12 checks passed\n");
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn laravel_octane_adapter_stages_response_until_cleanup_commit() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let output = tokio::process::Command::new(executable)
        .arg(root.join("fixtures/php-worker/laravel_octane_client_test.php"))
        .output()
        .await
        .expect("php must be runnable");
    assert!(
        output.status.success(),
        "Octane protocol adapter checks failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("30 checks passed"),
        "the check script must report every verified boundary"
    );
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn laravel_worker_reserves_stdout_for_protocol_only() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let output = tokio::process::Command::new(executable)
        .arg(root.join("fixtures/php-worker/laravel_stdout_test.php"))
        .output()
        .await
        .expect("php must be runnable");
    assert!(
        output.status.success(),
        "stdout reservation checks failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"4 checks passed\n");
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn unsafe_laravel_reset_modes_fail_before_ready() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    for strategy in ["none", "targeted"] {
        let output = tokio::process::Command::new(&executable)
            .arg(root.join("fixtures/php-worker/laravel_worker.php"))
            .env("HAMSTER_LARAVEL_PATH", &root)
            .env("HAMSTER_LARAVEL_RESET", strategy)
            .output()
            .await
            .expect("php must be runnable");
        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("no longer accepts unsafe reset strategies"),
            "unsafe strategy {strategy} must fail explicitly before READY: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.is_empty(),
            "failure must not emit protocol bytes"
        );
    }
}

#[tokio::test]
#[ignore = "requires HAMSTER_LARAVEL_TEST_PATH pointing to an Octane-enabled Laravel app"]
async fn one_worker_enforces_laravel_octane_ownership_contract() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let executable = root.join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the Octane-enabled test app"),
    );
    let php_ini = std::env::var_os("HAMSTER_LARAVEL_TEST_PHP_INI")
        .map(PathBuf::from)
        .unwrap_or_else(|| app.join("php.ini"));
    let output = tokio::process::Command::new(executable)
        .arg(root.join("fixtures/php-worker/laravel_lifecycle_test.php"))
        .env("HAMSTER_LARAVEL_TEST_PATH", &app)
        .env("HAMSTER_PMS_PROBE", "1")
        .env("PHPRC", php_ini)
        .output()
        .await
        .expect("php must be runnable");
    assert!(
        output.status.success(),
        "Laravel ownership checks failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("checks passed"),
        "the lifecycle test must report every checked ownership boundary"
    );
}

/// `laravel_cycle.php` replaces Octane's own request cycle, so every scenario
/// must leave the same record both ways. This also fails when the
/// application's Laravel or Octane has changed a method the adapter was not
/// compared with; `laravel_cycle_check.php` then says which.
#[tokio::test]
#[ignore = "requires HAMSTER_LARAVEL_TEST_PATH pointing to an Octane-enabled Laravel app"]
async fn laravel_cycle_leaves_the_same_state_as_octanes_own() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    if std::env::var("HAMSTER_LARAVEL_RESOLVE_LISTENERS").as_deref() == Ok("0") {
        return; // The cycle is not used without resolved listeners.
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the Octane-enabled test app"),
    );
    let php_ini = std::env::var_os("HAMSTER_LARAVEL_TEST_PHP_INI")
        .map(PathBuf::from)
        .unwrap_or_else(|| app.join("php.ini"));
    for (script, argument, expected) in [
        (
            "laravel_cycle_check.php",
            Some(&app),
            "served by HamsterOctaneCycle",
        ),
        (
            "laravel_cycle_test.php",
            None,
            "scenarios are the same all three ways",
        ),
    ] {
        let output = tokio::process::Command::new(root.join(PHP_RELATIVE_PATH))
            .arg(root.join("fixtures/php-worker").join(script))
            .args(argument)
            .env("HAMSTER_LARAVEL_TEST_PATH", &app)
            .env("HAMSTER_PMS_PROBE", "1")
            .env("PHPRC", &php_ini)
            .output()
            .await
            .expect("php must be runnable");
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && printed.contains(expected),
            "{script} failed:\n{printed}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test]
#[ignore = "requires HAMSTER_LARAVEL_TEST_PATH pointing to an Octane-enabled Laravel app with /up"]
async fn laravel_worker_serves_repeated_requests_through_the_protocol() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the Octane-enabled test app"),
    );
    let php_ini = std::env::var_os("HAMSTER_LARAVEL_TEST_PHP_INI")
        .map(PathBuf::from)
        .unwrap_or_else(|| app.join("php.ini"));
    let app = app.to_string_lossy().replace('\\', "/");
    let php_ini = php_ini.to_string_lossy().replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", &app),
            ("PHPRC", &php_ini),
            ("HAMSTER_PMS_PROBE", "1"),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;
    let initial = server.runtime.php_worker().unwrap().snapshot().workers[0].clone();

    for _ in 0..2 {
        let response = server
            .request(b"GET /up HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "Laravel health request failed: {}",
            String::from_utf8_lossy(&response)
        );
    }

    let after = server.runtime.php_worker().unwrap().snapshot().workers[0].clone();
    assert_eq!(after.generation, initial.generation);
    assert_eq!(after.pid, initial.pid);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires a freshly prepared Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn laravel_receives_owned_metadata_and_does_not_trust_forged_forwarding_headers() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app_path = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS"),
    );
    let provider_manifest = std::fs::read_to_string(app_path.join("bootstrap/providers.php"))
        .expect("scratch PMS should have a provider manifest");
    assert!(provider_manifest.contains("HamsterPmsProbeServiceProvider"));
    let app = app_path.to_string_lossy().replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", app.as_str()),
            ("PHPRC", php_ini.as_str()),
            ("APP_ENV", "production"),
            ("APP_DEBUG", "false"),
            ("PERF_MONITOR_ENABLED", "false"),
            ("HAMSTER_PMS_PROBE", "1"),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;
    let authority = format!("localhost:{}", server.address.port());
    let request = format!(
        "GET http://{authority}/__hamster/metadata HTTP/1.0\r\nHost: wrong.test\r\nX-Forwarded-For: 203.0.113.9\r\nX-Forwarded-Host: attacker.test\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Port: 443\r\nConnection: close\r\n\r\n"
    );
    let (response, client) = request_at_from(
        server.address,
        Ipv4Addr::new(127, 0, 0, 2),
        request.as_bytes(),
    )
    .await;
    let (head, body) = split_response(&response);
    assert!(
        head.starts_with(b"HTTP/1.0 200 OK\r\n"),
        "PMS metadata probe failed: {}",
        String::from_utf8_lossy(&response)
    );
    assert_json_string(body, "remote_addr", "127.0.0.2");
    assert_json_string(body, "remote_port", &client.port().to_string());
    assert_json_string(body, "server_addr", "127.0.0.1");
    assert_json_string(body, "server_port", &server.address.port().to_string());
    assert_json_string(body, "server_protocol", "HTTP/1.0");
    assert_json_string(body, "server_name", "localhost");
    assert_json_string(body, "http_host", &authority);
    assert_json_string(body, "request_scheme", "http");
    assert_json_string(body, "https", "off");
    assert_json_string(body, "client_ip", "127.0.0.2");
    assert_json_string(body, "host", "localhost");
    assert_json_string(body, "scheme", "http");
    assert_eq!(json_number(body, "port"), server.address.port() as u64);
    assert_json_string(body, "forwarded_for", "203.0.113.9");
    let first_pid = json_number(body, "pid");

    let (second, _) = request_at_from(
        server.address,
        Ipv4Addr::new(127, 0, 0, 3),
        b"GET /__hamster/metadata HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (_, second_body) = split_response(&second);
    assert_json_string(second_body, "remote_addr", "127.0.0.3");
    assert_json_string(second_body, "server_protocol", "HTTP/1.1");
    assert_eq!(json_number(second_body, "pid"), first_pid);
    assert!(
        !std::str::from_utf8(second_body)
            .unwrap()
            .contains("127.0.0.2")
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires an Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn laravel_fresh_benchmark_baseline_serves_controller_requests() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_fresh_worker.php");
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS"),
    )
    .to_string_lossy()
    .replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", app.as_str()),
            ("PHPRC", php_ini.as_str()),
            ("APP_ENV", "production"),
            ("APP_DEBUG", "false"),
            ("PERF_MONITOR_ENABLED", "false"),
            ("HAMSTER_PMS_PROBE", "1"),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;
    let initial = server.runtime.php_worker().unwrap().snapshot().workers[0].clone();

    for _ in 0..2 {
        let response = server.request(&close_request("/__hamster/light")).await;
        let (headers, body) = split_response(&response);
        assert!(
            headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "fresh baseline failed: {}",
            String::from_utf8_lossy(&response)
        );
        assert_eq!(json_number(body, "pid"), initial.pid.unwrap() as u64);
        assert_eq!(json_number(body, "controller_calls"), 1);
    }

    let after = server.runtime.php_worker().unwrap().snapshot().workers[0].clone();
    assert_eq!(after.generation, initial.generation);
    assert_eq!(after.pid, initial.pid);
    server.stop().await;
}

/// The worker resolves Octane's own listeners at boot unless
/// `HAMSTER_LARAVEL_RESOLVE_LISTENERS=0` (doc/LARAVEL_WORKER_0_4.md). CI runs
/// the Laravel and PMS tests once each way; this proves which way the worker
/// under test really ran, so a green "off" run is not the "on" path again.
#[tokio::test]
#[ignore = "requires an Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn pms_worker_resolves_octane_listeners_only_when_enabled() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app = std::env::var("HAMSTER_LARAVEL_TEST_PATH")
        .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS")
        .replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let enabled = std::env::var("HAMSTER_LARAVEL_RESOLVE_LISTENERS").as_deref() != Ok("0");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", app.as_str()),
            ("PHPRC", php_ini.as_str()),
            ("SESSION_DRIVER", "file"),
            ("CACHE_STORE", "array"),
            ("QUEUE_CONNECTION", "sync"),
            ("APP_ENV", "production"),
            ("APP_DEBUG", "false"),
            ("HAMSTER_PMS_PROBE", "1"),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;
    for _ in 0..3 {
        let response = server.request(&close_request("/__hamster/listeners")).await;
        let (headers, body) = split_response(&response);
        assert!(
            headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "listener probe failed: {}",
            String::from_utf8_lossy(&response)
        );
        let total = json_number(body, "total");
        let resolved = json_number(body, "resolved");
        assert!(
            total >= 30,
            "Octane registers about forty listeners, saw {total}"
        );
        if enabled {
            assert!(
                resolved >= 30,
                "Octane's listeners are resolved at boot, saw {resolved} of {total}"
            );
        } else {
            assert_eq!(
                resolved, 0,
                "HAMSTER_LARAVEL_RESOLVE_LISTENERS=0 resolves none"
            );
        }
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires an Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn pms_w1_isolates_auth_and_retires_after_cleanup_failure() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS"),
    );
    let provider_manifest = std::fs::read_to_string(app.join("bootstrap/providers.php"))
        .expect("scratch PMS should have a provider manifest");
    assert!(
        provider_manifest.contains("HamsterPmsProbeServiceProvider"),
        "scratch PMS must register the checked-in probe provider"
    );
    let app = app.to_string_lossy().replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let failure_marker = marker_path("pms-cleanup-failure");
    let failure_marker_env = failure_marker.to_string_lossy().replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", app.as_str()),
            ("PHPRC", php_ini.as_str()),
            ("SESSION_DRIVER", "file"),
            ("CACHE_STORE", "array"),
            ("QUEUE_CONNECTION", "sync"),
            ("APP_ENV", "production"),
            ("APP_DEBUG", "false"),
            ("PERF_MONITOR_ENABLED", "false"),
            ("HAMSTER_PMS_PROBE", "1"),
            ("HAMSTER_PMS_FAILURE_MARKER", failure_marker_env.as_str()),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();

    let seed = server.request(&close_request("/__hamster/auth-seed")).await;
    let (seed_headers, seed_body) = split_response(&seed);
    assert!(
        seed_headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "PMS auth seed failed: {}",
        String::from_utf8_lossy(&seed)
    );
    let user_id = json_number(seed_body, "id");
    let cookies = response_cookie_header(seed_headers);
    assert!(!cookies.is_empty(), "auth seed must issue a session cookie");

    for _ in 0..50 {
        let authenticated = server
            .request(
                format!(
                    "GET /__hamster/auth-state HTTP/1.1\r\nHost: localhost\r\nCookie: {cookies}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await;
        let (headers, body) = split_response(&authenticated);
        assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(json_number(body, "id"), user_id);

        let anonymous = server
            .request(&close_request("/__hamster/auth-state"))
            .await;
        let (headers, _) = split_response(&anonymous);
        assert!(
            headers.starts_with(b"HTTP/1.1 302 Found\r\n"),
            "anonymous request inherited authentication: {}",
            String::from_utf8_lossy(&anonymous)
        );
        assert!(
            String::from_utf8_lossy(headers).lines().any(|line| line
                .to_ascii_lowercase()
                .starts_with("location: http://localhost/login")),
            "anonymous request did not redirect to login: {}",
            String::from_utf8_lossy(headers)
        );
    }

    for _ in 0..2 {
        let light = server.request(&close_request("/__hamster/light")).await;
        let (headers, body) = split_response(&light);
        assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(json_number(body, "pid"), initial.pid.unwrap() as u64);
        assert_eq!(
            json_number(body, "controller_calls"),
            1,
            "the route must not retain its controller instance"
        );
    }

    let before_failure = pool.snapshot().workers[0].clone();
    assert_eq!(before_failure.generation, initial.generation);
    assert_eq!(before_failure.pid, initial.pid);
    let failed = server
        .request(
            b"GET /__hamster/fail-cleanup HTTP/1.1\r\nHost: localhost\r\nX-Hamster-Fail-Cleanup: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
    assert!(
        failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"),
        "cleanup failure must withhold the staged response: {}",
        String::from_utf8_lossy(&failed)
    );
    assert_eq!(
        marker_lines(&failure_marker),
        ["executed"],
        "a request which reached PHP must execute exactly once"
    );

    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_eq!(recovered.workers[0].generation, initial.generation + 1);
    assert_ne!(recovered.workers[0].pid, initial.pid);
    let healthy = server.request(&close_request("/__hamster/light")).await;
    assert!(healthy.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert_eq!(marker_lines(&failure_marker), ["executed"]);

    let _ = tokio::fs::remove_file(failure_marker).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php"]
async fn a_response_sent_before_cleanup_reaches_the_client_before_the_worker_is_reused() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let runtime = Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        true,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();

    let mode = server.request(&close_request("/early-mode")).await;
    assert!(
        split_response(&mode).1.ends_with(b"set"),
        "{}",
        String::from_utf8_lossy(&mode)
    );

    // The worker answers, then spends 600 ms on cleanup. The client must not
    // wait for it, and the next request on this single worker must.
    let started = std::time::Instant::now();
    let early = server.request(&close_request("/early?ms=600")).await;
    let answered = started.elapsed();
    assert!(early.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert_eq!(split_response(&early).1, b"early");
    assert!(
        answered < std::time::Duration::from_millis(450),
        "the response waited for cleanup: {answered:?}"
    );
    // /state arrives during the cleanup and is written to PHP at once; PHP
    // reads it only after CLEANUP_DONE.
    let state = server.request(&close_request("/state")).await;
    let waited = started.elapsed();
    // A Windows sleep can end a few milliseconds before Rust's `Instant`
    // says 600 ms have passed (597 ms was seen); the ordering itself is
    // proved by `request == 1003` below.
    let bound = if cfg!(windows) { 570 } else { 600 };
    assert!(
        waited >= std::time::Duration::from_millis(bound),
        "a request reached the worker before its cleanup finished: {waited:?}"
    );
    // /early-mode 1, /early 1 + 1000 for its finished cleanup, /state 1.
    assert_eq!(json_number(split_response(&state).1, "request"), 1003);

    let after = pool.snapshot().workers[0].clone();
    assert_eq!(
        (after.generation, after.pid),
        (initial.generation, initial.pid)
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php"]
async fn a_worker_that_fails_after_an_early_response_is_retired_without_a_second_answer() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let runtime = Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        true,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();

    for path in ["/early-then-exit", "/early-wrong-id"] {
        let before = pool.snapshot().workers[0].clone();
        let response = server.request(&close_request(path)).await;
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "{path}: the early response must still be delivered: {}",
            String::from_utf8_lossy(&response)
        );
        let recovered = wait_for_pool(pool, |snapshot| {
            snapshot.ready_workers == 1 && snapshot.workers[0].generation > before.generation
        })
        .await;
        assert_ne!(recovered.workers[0].pid, before.pid, "{path}");
        let state = server.request(&close_request("/state")).await;
        assert!(state.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(
            json_number(split_response(&state).1, "request"),
            1,
            "{path}"
        );
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php"]
async fn a_request_waiting_on_a_cleanup_that_fails_is_failed_if_written_and_queued_again_if_not() {
    // The only worker answers early, then exits during a 400 ms cleanup.
    // A second request arrives during that cleanup. A small one is written to
    // PHP at once (it would be read right after CLEANUP_DONE); PHP may have
    // read it, so it is failed and never run again. One too large to wait in
    // the pipe is held back, so PHP never had it and the next generation
    // serves it.
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let runtime = Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        true,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let large_body = vec![b'x'; 40 * 1024];

    for (waiting, expected) in [
        (close_request("/state"), &b"HTTP/1.1 502 "[..]),
        (
            post_request("/state", &large_body),
            &b"HTTP/1.1 200 OK\r\n"[..],
        ),
    ] {
        let before = pool.snapshot().workers[0].clone();
        let first_request = close_request("/early-then-exit?ms=400");
        let first = server.request(&first_request);
        let second = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            server.request(&waiting).await
        };
        let (first, second) = tokio::join!(first, second);
        assert!(first.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(
            second.starts_with(expected),
            "{}",
            String::from_utf8_lossy(&second[..second.len().min(200)])
        );
        if expected.starts_with(b"HTTP/1.1 200") {
            // Served by a fresh generation as its first request.
            assert_eq!(json_number(split_response(&second).1, "request"), 1);
        }
        wait_for_pool(pool, |snapshot| {
            snapshot.ready_workers == 1 && snapshot.workers[0].generation > before.generation
        })
        .await;
        // The failed request did not run in the new generation either.
        if expected.starts_with(b"HTTP/1.1 502") {
            let state = server.request(&close_request("/state")).await;
            assert_eq!(json_number(split_response(&state).1, "request"), 1);
        }
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php"]
async fn without_the_option_an_early_response_is_neither_offered_nor_accepted() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let runtime = Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        false,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let mode = server.request(&close_request("/early-mode")).await;
    assert!(split_response(&mode).1.ends_with(b"unset"));
    // The fixture falls back to an ordinary RESPONSE after its delay. PHP's
    // usleep on Windows waits on a relative timer, which counts from the last
    // clock tick and so ends up to 16 ms early by this clock; an early response
    // would arrive within a few.
    let started = std::time::Instant::now();
    let response = server.request(&close_request("/early?ms=400")).await;
    let elapsed = started.elapsed();
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(
        elapsed >= std::time::Duration::from_millis(300),
        "answered after {elapsed:?}"
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires an Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn pms_responds_before_cleanup_and_still_isolates_requests_when_configured() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS"),
    );
    let app = app.to_string_lossy().replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let failure_marker = marker_path("pms-early-cleanup-failure");
    let failure_marker_env = failure_marker.to_string_lossy().replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", app.as_str()),
            ("PHPRC", php_ini.as_str()),
            ("SESSION_DRIVER", "file"),
            ("CACHE_STORE", "array"),
            ("QUEUE_CONNECTION", "sync"),
            ("APP_ENV", "production"),
            ("APP_DEBUG", "false"),
            ("PERF_MONITOR_ENABLED", "false"),
            ("HAMSTER_PMS_PROBE", "1"),
            ("HAMSTER_PMS_FAILURE_MARKER", failure_marker_env.as_str()),
        ],
        true,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();

    let seed = server.request(&close_request("/__hamster/auth-seed")).await;
    let (seed_headers, seed_body) = split_response(&seed);
    assert!(
        seed_headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "PMS auth seed failed: {}",
        String::from_utf8_lossy(&seed)
    );
    let user_id = json_number(seed_body, "id");
    let cookies = response_cookie_header(seed_headers);

    // One worker: each request after an authenticated one runs only after
    // that request's cleanup, so authentication must not leak across.
    for _ in 0..20 {
        let authenticated = server
            .request(
                format!(
                    "GET /__hamster/auth-state HTTP/1.1\r\nHost: localhost\r\nCookie: {cookies}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await;
        let (headers, body) = split_response(&authenticated);
        assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(json_number(body, "id"), user_id);
        let anonymous = server
            .request(&close_request("/__hamster/auth-state"))
            .await;
        assert!(
            anonymous.starts_with(b"HTTP/1.1 302 Found\r\n"),
            "anonymous request inherited authentication: {}",
            String::from_utf8_lossy(&anonymous)
        );
    }
    let light = server.request(&close_request("/__hamster/light")).await;
    let (_, body) = split_response(&light);
    assert_eq!(json_number(body, "pid"), initial.pid.unwrap() as u64);
    assert_eq!(json_number(body, "controller_calls"), 1);

    // A cleanup failure after the response: the client already has its
    // answer, and the generation is retired instead of being reused.
    let failed = server
        .request(
            b"GET /__hamster/fail-cleanup HTTP/1.1\r\nHost: localhost\r\nX-Hamster-Fail-Cleanup: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
    assert!(
        failed.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "the early response must be delivered: {}",
        String::from_utf8_lossy(&failed)
    );
    assert_eq!(marker_lines(&failure_marker), ["executed"]);
    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_ne!(recovered.workers[0].pid, initial.pid);
    let healthy = server.request(&close_request("/__hamster/light")).await;
    assert!(healthy.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert_eq!(marker_lines(&failure_marker), ["executed"]);

    let _ = tokio::fs::remove_file(failure_marker).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires an Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn pms_w4_isolates_controllers_and_recovers_only_failed_slot() {
    pms_w4_isolation("").await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires an Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider and pcntl"]
async fn pms_w4_forked_from_one_parent_isolates_controllers_and_recovers_only_failed_slot() {
    pms_w4_isolation("prefork = true\n").await;
}

async fn pms_w4_isolation(options: &str) {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS"),
    );
    let provider_manifest = std::fs::read_to_string(app.join("bootstrap/providers.php"))
        .expect("scratch PMS should have a provider manifest");
    assert!(
        provider_manifest.contains("HamsterPmsProbeServiceProvider"),
        "scratch PMS must register the checked-in probe provider"
    );
    let app = app.to_string_lossy().replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let failure_marker = marker_path("pms-w4-cleanup-failure");
    let failure_marker_env = failure_marker.to_string_lossy().replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env_options(
        4,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", app.as_str()),
            ("PHPRC", php_ini.as_str()),
            ("SESSION_DRIVER", "file"),
            ("CACHE_STORE", "array"),
            ("QUEUE_CONNECTION", "sync"),
            ("APP_ENV", "production"),
            ("APP_DEBUG", "false"),
            ("PERF_MONITOR_ENABLED", "false"),
            ("HAMSTER_PMS_PROBE", "1"),
            ("HAMSTER_PMS_FAILURE_MARKER", failure_marker_env.as_str()),
        ],
        false,
        options,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    assert_eq!(initial.ready_workers, 4);
    assert!(all_workers_live(&initial));

    let exercise_all_workers = |address| async move {
        let mut tasks = Vec::new();
        for _ in 0..4 {
            tasks.push(tokio::spawn(async move {
                request_at(
                    address,
                    b"GET /__hamster/light HTTP/1.1\r\nHost: localhost\r\nX-Hamster-Probe-Delay-Ms: 100\r\nConnection: close\r\n\r\n",
                )
                .await
            }));
        }

        let mut pids = HashSet::new();
        for task in tasks {
            let response = task.await.unwrap();
            let (headers, body) = split_response(&response);
            assert!(
                headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
                "PMS W4 request failed: {}",
                String::from_utf8_lossy(&response)
            );
            assert_eq!(
                json_number(body, "controller_calls"),
                1,
                "each Octane sandbox must receive a fresh route controller"
            );
            pids.insert(json_number(body, "pid") as u32);
        }
        pids
    };

    let initial_pids = initial
        .workers
        .iter()
        .map(|worker| worker.pid.unwrap())
        .collect::<HashSet<_>>();
    assert_eq!(exercise_all_workers(server.address).await, initial_pids);
    assert_eq!(exercise_all_workers(server.address).await, initial_pids);

    let failed = server
        .request(
            b"GET /__hamster/fail-cleanup HTTP/1.1\r\nHost: localhost\r\nX-Hamster-Fail-Cleanup: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
    assert!(
        failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"),
        "cleanup failure must withhold the staged response: {}",
        String::from_utf8_lossy(&failed)
    );
    assert_eq!(marker_lines(&failure_marker), ["executed"]);

    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 4
            && snapshot
                .workers
                .iter()
                .zip(&initial.workers)
                .filter(|(current, previous)| current.generation > previous.generation)
                .count()
                == 1
    })
    .await;
    assert!(all_workers_live(&recovered));
    let changed_slots = recovered
        .workers
        .iter()
        .zip(&initial.workers)
        .filter(|(current, previous)| current.generation != previous.generation)
        .collect::<Vec<_>>();
    assert_eq!(changed_slots.len(), 1);
    let (replacement, failed_worker) = changed_slots[0];
    assert_eq!(replacement.generation, failed_worker.generation + 1);
    assert_ne!(replacement.pid, failed_worker.pid);
    for (current, previous) in recovered.workers.iter().zip(&initial.workers) {
        if current.slot != replacement.slot {
            assert_eq!(current.generation, previous.generation);
            assert_eq!(current.pid, previous.pid);
        }
    }

    let recovered_pids = recovered
        .workers
        .iter()
        .map(|worker| worker.pid.unwrap())
        .collect::<HashSet<_>>();
    assert_eq!(exercise_all_workers(server.address).await, recovered_pids);
    assert_eq!(marker_lines(&failure_marker), ["executed"]);

    let _ = tokio::fs::remove_file(failure_marker).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn protocol_v1_worker_is_rejected_before_the_server_binds() {
    let reserved = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/protocol_v1_ready.php");
    let runtime = Arc::new(php_runtime_with_script_at(
        1,
        8,
        None,
        None,
        &script,
        &address.to_string(),
    ));

    let error = tokio::time::timeout(Duration::from_secs(5), server::run(Arc::clone(&runtime)))
        .await
        .expect("version mismatch startup must be bounded")
        .expect_err("a protocol-v1 worker must not start a protocol-v2 server");
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("unsupported READY protocol version 1"),
        "{diagnostic}"
    );
    assert!(
        TcpStream::connect(address).await.is_err(),
        "listener must never bind after a worker version mismatch"
    );
    assert!(runtime.php_worker().unwrap().pids().is_empty());
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn protocol_v3_delivers_socket_http_and_effective_authority_metadata() {
    let server = TestServer::start().await;
    let absolute_authority = format!("localhost:{}", server.address.port());
    let request = format!(
        "GET http://{absolute_authority}/metadata HTTP/1.0\r\nHost: wrong.test\r\nX-Forwarded-For: 203.0.113.9\r\nX-Forwarded-Proto: https\r\nX-Real-IP: 198.51.100.7\r\nConnection: close\r\n\r\n"
    );
    let (response, client) = request_at_from(
        server.address,
        Ipv4Addr::new(127, 0, 0, 2),
        request.as_bytes(),
    )
    .await;
    let (head, body) = split_response(&response);
    assert!(head.starts_with(b"HTTP/1.0 200 OK\r\n"));
    assert_json_string(body, "http_version", "HTTP/1.0");
    assert_json_string(body, "peer_addr", "127.0.0.2");
    assert_eq!(json_number(body, "peer_port"), client.port() as u64);
    assert_json_string(body, "local_addr", "127.0.0.1");
    assert_eq!(
        json_number(body, "local_port"),
        server.address.port() as u64
    );
    assert_json_string(body, "uri", "/metadata");
    let text = std::str::from_utf8(body).unwrap();
    assert!(
        text.contains(&format!("[\"host\",\"{absolute_authority}\"]")),
        "effective authority did not replace the conflicting Host: {text}"
    );
    assert!(text.contains("[\"x-forwarded-for\",\"203.0.113.9\"]"));
    assert!(text.contains("[\"x-real-ip\",\"198.51.100.7\"]"));

    // W1 forces both connections through the same persistent PHP process.
    // The second request must replace, not inherit, the first connection's
    // transport identity.
    let (second, second_client) = request_at_from(
        server.address,
        Ipv4Addr::new(127, 0, 0, 3),
        b"GET /metadata HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (_, second_body) = split_response(&second);
    assert_json_string(second_body, "http_version", "HTTP/1.1");
    assert_json_string(second_body, "peer_addr", "127.0.0.3");
    assert_eq!(
        json_number(second_body, "peer_port"),
        second_client.port() as u64
    );
    assert!(
        !std::str::from_utf8(second_body)
            .unwrap()
            .contains("127.0.0.2")
    );
    assert_eq!(json_number(body, "pid"), json_number(second_body, "pid"));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn keep_alive_requests_reuse_connection_metadata_without_request_state_leak() {
    let server = TestServer::start().await;
    let socket = TcpSocket::new_v4().unwrap();
    socket
        .bind("127.0.0.2:0".parse().unwrap())
        .expect("loopback source should bind");
    let mut stream = socket.connect(server.address).await.unwrap();
    let client = stream.local_addr().unwrap();

    stream
        .write_all(
            b"GET /metadata HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 203.0.113.1\r\n\r\n",
        )
        .await
        .unwrap();
    let first = read_one_response(&mut stream).await;
    let (_, first_body) = split_response(&first);
    assert_json_string(first_body, "peer_addr", "127.0.0.2");
    assert_eq!(json_number(first_body, "peer_port"), client.port() as u64);
    assert!(
        std::str::from_utf8(first_body)
            .unwrap()
            .contains("203.0.113.1")
    );

    stream
        .write_all(
            b"GET /metadata HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 198.51.100.2\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let second = read_one_response(&mut stream).await;
    let (_, second_body) = split_response(&second);
    assert_json_string(second_body, "peer_addr", "127.0.0.2");
    assert_eq!(json_number(second_body, "peer_port"), client.port() as u64);
    let text = std::str::from_utf8(second_body).unwrap();
    assert!(text.contains("198.51.100.2"));
    assert!(!text.contains("203.0.113.1"));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn independent_pools_do_not_share_request_metadata() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let runtime = Arc::new(metadata_multi_pool_runtime(&script));
    let server = TestServer::start_runtime(runtime).await;
    assert_eq!(server.runtime.php_workers().len(), 2);

    let one = request_at_from(
        server.address,
        Ipv4Addr::new(127, 0, 0, 2),
        b"GET /metadata HTTP/1.1\r\nHost: one.test\r\nConnection: close\r\n\r\n",
    );
    let two = request_at_from(
        server.address,
        Ipv4Addr::new(127, 0, 0, 3),
        b"GET /metadata HTTP/1.1\r\nHost: two.test\r\nConnection: close\r\n\r\n",
    );
    let ((one, one_client), (two, two_client)) = tokio::join!(one, two);
    let (_, one_body) = split_response(&one);
    let (_, two_body) = split_response(&two);
    assert_json_string(one_body, "peer_addr", "127.0.0.2");
    assert_eq!(json_number(one_body, "peer_port"), one_client.port() as u64);
    assert_json_string(two_body, "peer_addr", "127.0.0.3");
    assert_eq!(json_number(two_body, "peer_port"), two_client.port() as u64);
    assert_ne!(json_number(one_body, "pid"), json_number(two_body, "pid"));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn one_php_process_bootstraps_once_across_one_hundred_http_requests() {
    let server = TestServer::start().await;
    let mut pid = None;
    for expected_request in 1..=100 {
        let response = server
            .request(b"GET /state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        let (headers, body) = split_response(&response);
        assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let current_pid = json_number(body, "pid");
        assert_eq!(*pid.get_or_insert(current_pid), current_pid);
        assert_eq!(json_number(body, "bootstrap"), 1);
        assert_eq!(json_number(body, "request"), expected_request);
    }
    assert_eq!(
        server.runtime.php_worker().unwrap().pids(),
        pid.map(|pid| vec![pid as u32]).unwrap_or_default()
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn http_mapping_preserves_query_headers_body_and_custom_response() {
    let server = TestServer::start().await;
    let inspect = server
        .request(
            b"POST /inspect?name=hamster HTTP/1.1\r\nHost: localhost\r\nX-Repeat: one\r\nX-Repeat: two\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata",
        )
        .await;
    let (headers, body) = split_response(&inspect);
    assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let body = std::str::from_utf8(body).unwrap();
    assert!(body.contains("\"method\":\"POST\""));
    assert!(body.contains("\"uri\":\"/inspect?name=hamster\""));
    assert!(body.contains("[\"x-repeat\",\"one\"]"));
    assert!(body.contains("[\"x-repeat\",\"two\"]"));
    assert!(body.contains("\"body\":\"data\""));

    let binary = [0_u8, 10, 13, 128, 255];
    let mut request = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        binary.len()
    )
    .into_bytes();
    request.extend_from_slice(&binary);
    let response = server.request(&request).await;
    let (headers, body) = split_response(&response);
    assert!(headers.starts_with(b"HTTP/1.1 201 Created\r\n"));
    assert!(
        headers
            .windows(b"x-php-worker: persistent".len())
            .any(|window| window.eq_ignore_ascii_case(b"x-php-worker: persistent"))
    );
    assert_eq!(body, binary);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn absolute_form_rewrites_host_before_persistent_application_dispatch() {
    let server = TestServer::start().await;
    let response = server
        .request(
            b"GET http://localhost/inspect?authority=target HTTP/1.1\r\nHost: ignored.test:9000\r\nConnection: close\r\n\r\n",
        )
        .await;

    let (headers, body) = split_response(&response);
    assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let body = std::str::from_utf8(body).unwrap();
    assert!(body.contains("\"uri\":\"/inspect?authority=target\""));
    assert!(body.contains("[\"host\",\"localhost\"]"));
    assert!(!body.contains("ignored.test"));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn incomplete_php_body_times_out_before_backend_dispatch() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let runtime = Arc::new(php_runtime_with_body_policy(1, 8, 1, 1, &script));
    let server = TestServer::start_runtime(runtime).await;
    let mut slow = TcpStream::connect(server.address).await.unwrap();
    slow.write_all(
        b"POST /inspect HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 10\r\n\r\n",
    )
        .await
        .unwrap();
    assert!(
        read_response_head(&mut slow)
            .await
            .starts_with(b"HTTP/1.1 100 Continue\r\n")
    );
    slow.write_all(b"x").await.unwrap();

    let address = server.address;
    let state_task =
        tokio::spawn(async move { request_at(address, &close_request("/state")).await });
    let mut slow_response = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), slow.read_to_end(&mut slow_response))
        .await
        .expect("incomplete body should be bounded")
        .expect("read timed-out body response");
    assert!(
        slow_response.starts_with(b"HTTP/1.1 408 Request Timeout\r\n"),
        "incomplete body should receive 408, got {:?}",
        String::from_utf8_lossy(&slow_response)
    );

    let state = state_task.await.expect("state request task");
    let (_, body) = split_response(&state);
    assert_eq!(json_number(body, "request"), 1);
    drop(slow);
    server.stop().await;
}

fn php_runtime_with_body_budget(
    workers: usize,
    queue_capacity: usize,
    max_connections: usize,
    max_body_memory: usize,
    script: &Path,
) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\nmax_connections = {max_connections}\nbody_read_timeout = 10\nmax_body_memory = {max_body_memory}\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = {workers}\nqueue_capacity = {queue_capacity}\n",
        toml_literal(&executable),
        toml_literal(script)
    );
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP body budget config should compile")
}

fn post_request(path: &str, body: &[u8]) -> Vec<u8> {
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    request
}

/// The aggregate ceiling must refuse work before PHP, never during it.
///
/// A budget rejection is only sound if it happens on the admission side of the
/// worker transaction. This asserts the consequence directly: the number of
/// requests the worker reports having executed equals the number of requests
/// that were answered 2xx, so nothing refused for memory was also started.
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn an_over_budget_body_is_refused_before_the_worker_sees_it() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    // One maximum body is the whole budget, so a single in-flight 1 MiB body
    // saturates it and anything concurrent must be refused.
    let runtime = Arc::new(php_runtime_with_body_budget(
        1,
        8,
        8,
        hamster_wheel::php_worker::MAX_REQUEST_BODY,
        &script,
    ));
    let server = TestServer::start_runtime(runtime).await;
    let address = server.address;

    // Baseline, before any load: /state itself is a request, so record it.
    let baseline = {
        let state = request_at(address, &close_request("/state")).await;
        let (_, body) = split_response(&state);
        json_number(body, "request")
    };

    // Hold the whole budget inside a worker that is deliberately slow.
    let large = vec![b'x'; hamster_wheel::php_worker::MAX_REQUEST_BODY];
    let holder =
        tokio::spawn(
            async move { request_at(address, &post_request("/delay?ms=1200", &large)).await },
        );
    // Let the holder's body be read and charged before competing for it.
    tokio::time::sleep(Duration::from_millis(250)).await;

    let refused = request_at(address, &post_request("/echo", b"small")).await;
    assert!(
        refused.starts_with(b"HTTP/1.1 503 "),
        "a body that does not fit the aggregate ceiling should be refused with 503, got {:?}",
        String::from_utf8_lossy(&refused[..refused.len().min(64)])
    );
    // Both 503s a PHP location can produce look identical in the status line.
    // The body is what tells an operator which limit they hit.
    let (_, refused_body) = split_response(&refused);
    assert_eq!(
        refused_body, b"Request Body Memory Budget",
        "a budget refusal must be distinguishable from a full worker queue"
    );

    let held = holder.await.expect("holder task");
    assert!(
        held.starts_with(b"HTTP/1.1 200 "),
        "the admitted body should still be served, got {:?}",
        String::from_utf8_lossy(&held[..held.len().min(64)])
    );

    // The budget is returned, so the same small body now succeeds.
    let accepted = request_at(address, &post_request("/echo", b"small")).await;
    assert!(
        accepted.starts_with(b"HTTP/1.1 201 "),
        "the ceiling must release, got {:?}",
        String::from_utf8_lossy(&accepted[..accepted.len().min(64)])
    );

    let state = request_at(address, &close_request("/state")).await;
    let (_, body) = split_response(&state);
    // Since the baseline /state: the delayed POST, the accepted POST and this
    // /state itself. The refused POST must not appear.
    assert_eq!(
        json_number(body, "request") - baseline,
        3,
        "the worker must not have executed the refused request"
    );

    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn php_handler_preserves_keep_alive() {
    let server = TestServer::start().await;
    let response = server
        .request(
            b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\nGET /json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
    let text = String::from_utf8(response).unwrap();
    assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 2);
    assert!(text.contains("Hello from PHPHTTP/1.1 200 OK"));
    assert!(text.ends_with("{\"message\":\"Hello from PHP\"}"));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn worker_protocol_failure_respawns_without_retry() {
    let server = TestServer::start().await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    let execution_marker = marker_path("malformed-execution");
    let path = format!(
        "/malformed?execution_marker={}&execution_id=malformed-once",
        url_encode(&execution_marker)
    );

    // Category B: 0.3.0 supersedes permanent no-respawn while preserving
    // the correctness rule that the possibly-started request is never retried.
    let failed = server.request(&close_request(&path)).await;
    assert!(failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_eq!(recovered.workers[0].slot, initial.slot);
    assert_eq!(recovered.workers[0].generation, initial.generation + 1);
    assert_ne!(recovered.workers[0].pid, initial.pid);
    assert_eq!(marker_lines(&execution_marker), ["malformed-once"]);

    let response = server.request(&close_request("/hello")).await;
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let _ = tokio::fs::remove_file(execution_marker).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn concurrent_http_requests_are_serialized_without_protocol_corruption() {
    let server = TestServer::start().await;
    let mut tasks = Vec::new();
    for value in 0_u8..16 {
        let address = server.address;
        tasks.push(tokio::spawn(async move {
            let body = [value, 0, 255, value];
            let mut request = format!(
                "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            request.extend_from_slice(&body);
            (body, request_at(address, &request).await)
        }));
    }

    for task in tasks {
        let (expected, response) = task.await.unwrap();
        let (headers, body) = split_response(&response);
        assert!(headers.starts_with(b"HTTP/1.1 201 Created\r\n"));
        assert_eq!(body, expected);
    }

    let response = server
        .request(b"GET /state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await;
    let (_, body) = split_response(&response);
    assert_eq!(json_number(body, "request"), 17);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn parallel_pool_bootstraps_once_and_keeps_per_worker_state() {
    let server = TestServer::start_with(4, 32).await;
    let mut first = Vec::new();
    for _ in 0..4 {
        let address = server.address;
        first.push(tokio::spawn(async move {
            request_at(address, &close_request("/state-delay?ms=75")).await
        }));
    }
    let mut counters = HashMap::new();
    for task in first {
        let response = task.await.unwrap();
        let (headers, body) = split_response(&response);
        assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(json_number(body, "bootstrap"), 1);
        assert_eq!(json_number(body, "request"), 1);
        counters.insert(json_number(body, "pid"), 1_u64);
    }
    assert_eq!(counters.len(), 4);

    let mut second = Vec::new();
    for _ in 0..4 {
        let address = server.address;
        second.push(tokio::spawn(async move {
            request_at(address, &close_request("/state-delay?ms=75")).await
        }));
    }
    for task in second {
        let response = task.await.unwrap();
        let (_, body) = split_response(&response);
        let pid = json_number(body, "pid");
        assert!(counters.contains_key(&pid));
        assert_eq!(json_number(body, "bootstrap"), 1);
        assert_eq!(json_number(body, "request"), 2);
    }
    assert_eq!(server.runtime.php_worker().unwrap().pids().len(), 4);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn requests_above_worker_count_queue_and_preserve_responses() {
    let server = TestServer::start_with(2, 32).await;
    let mut tasks = Vec::new();
    for value in 0_u8..16 {
        let address = server.address;
        tasks.push(tokio::spawn(async move {
            let body = [value, 0, 255, value];
            let mut request = format!(
                "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            request.extend_from_slice(&body);
            (body, request_at(address, &request).await)
        }));
    }
    for task in tasks {
        let (expected, response) = task.await.unwrap();
        let (headers, body) = split_response(&response);
        assert!(headers.starts_with(b"HTTP/1.1 201 Created\r\n"));
        assert_eq!(body, expected);
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn full_queue_returns_503_and_pool_recovers() {
    let server = TestServer::start_with(1, 1).await;
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let address = server.address;
        tasks.push(tokio::spawn(async move {
            request_at(address, &close_request("/delay?ms=200")).await
        }));
    }
    let mut ok = 0;
    let mut unavailable = 0;
    for task in tasks {
        let response = task.await.unwrap();
        if response.starts_with(b"HTTP/1.1 200 OK\r\n") {
            ok += 1;
        } else if response.starts_with(b"HTTP/1.1 503 Service Unavailable\r\n") {
            unavailable += 1;
        } else {
            panic!(
                "unexpected overload response: {}",
                String::from_utf8_lossy(&response)
            );
        }
    }
    assert!(ok >= 1);
    assert!(unavailable >= 1);
    let verification = server.request(&close_request("/hello")).await;
    assert!(verification.starts_with(b"HTTP/1.1 200 OK\r\n"));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn disconnect_after_transaction_start_does_not_poison_worker() {
    let server = TestServer::start_with(1, 8).await;
    let start = marker_path("cancel-start");
    let done = marker_path("cancel-done");
    let path = format!(
        "/delay?ms=150&start_marker={}&done_marker={}",
        url_encode(&start),
        url_encode(&done)
    );
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream.write_all(&close_request(&path)).await.unwrap();
    let original_pid = wait_for_marker(&start).await.parse::<u32>().unwrap();
    drop(stream);
    assert_eq!(
        wait_for_marker(&done).await.parse::<u32>().unwrap(),
        original_pid
    );

    let response = server.request(&close_request("/state")).await;
    let (headers, body) = split_response(&response);
    assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert_eq!(json_number(body, "pid") as u32, original_pid);
    assert_eq!(json_number(body, "request"), 2);
    let _ = tokio::fs::remove_file(start).await;
    let _ = tokio::fs::remove_file(done).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn queued_disconnect_is_skipped_before_php_execution() {
    let server = TestServer::start_with(1, 8).await;
    let active_start = marker_path("active-start");
    let active_done = marker_path("active-done");
    let skipped_marker = marker_path("queued-skipped");
    let active_path = format!(
        "/delay?ms=200&start_marker={}&done_marker={}",
        url_encode(&active_start),
        url_encode(&active_done)
    );
    let address = server.address;
    let active =
        tokio::spawn(async move { request_at(address, &close_request(&active_path)).await });
    wait_for_marker(&active_start).await;

    let queued_path = format!("/state?start_marker={}", url_encode(&skipped_marker));
    let mut queued = TcpStream::connect(server.address).await.unwrap();
    queued
        .write_all(&close_request(&queued_path))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(queued);
    wait_for_marker(&active_done).await;
    assert!(active.await.unwrap().starts_with(b"HTTP/1.1 200 OK\r\n"));

    let response = server.request(&close_request("/state")).await;
    let (_, body) = split_response(&response);
    assert_eq!(json_number(body, "request"), 2);
    assert!(!skipped_marker.exists());
    let _ = tokio::fs::remove_file(active_start).await;
    let _ = tokio::fs::remove_file(active_done).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn one_failed_worker_serves_degraded_then_recovers_target() {
    let server = TestServer::start_with(2, 16).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    assert_eq!(initial.ready_workers, 2);
    let start = marker_path("degraded-start");
    let execution = marker_path("degraded-execution");
    let path = format!(
        "/crash?ms=200&start_marker={}&execution_marker={}&execution_id=crash-once",
        url_encode(&start),
        url_encode(&execution)
    );
    let address = server.address;
    let crashing = tokio::spawn(async move { request_at(address, &close_request(&path)).await });
    let failed_pid = wait_for_marker(&start).await.parse::<u32>().unwrap();
    let failed_slot = initial
        .workers
        .iter()
        .find(|worker| worker.pid == Some(failed_pid))
        .expect("crashing PID must identify its stable slot")
        .slot;
    let unaffected = server.request(&close_request("/state")).await;
    let (headers, body) = split_response(&unaffected);
    assert!(headers.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert_ne!(json_number(body, "pid") as u32, failed_pid);

    // Category B: 0.3.0 replaces permanent W2 -> W1 degradation with
    // W2 -> W1 -> W2 recovery; the crashing request still fails exactly once.
    let failed = crashing.await.unwrap();
    assert!(failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 2
            && snapshot.workers[failed_slot].generation > initial.workers[failed_slot].generation
    })
    .await;
    assert_eq!(recovered.target_workers, 2);
    assert_eq!(recovered.workers[failed_slot].slot, failed_slot);
    assert_eq!(
        recovered.workers[failed_slot].generation,
        initial.workers[failed_slot].generation + 1
    );
    assert_ne!(
        recovered.workers[failed_slot].pid,
        initial.workers[failed_slot].pid
    );
    let unaffected_slot = 1 - failed_slot;
    assert_eq!(
        recovered.workers[unaffected_slot].generation,
        initial.workers[unaffected_slot].generation
    );
    assert_eq!(
        recovered.workers[unaffected_slot].pid,
        initial.workers[unaffected_slot].pid
    );
    assert_eq!(marker_lines(&execution), ["crash-once"]);
    let _ = tokio::fs::remove_file(start).await;
    let _ = tokio::fs::remove_file(execution).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn zero_workers_recover_without_idle_channel_deadlock() {
    let startup_marker = marker_path("delayed-replacement-startup");
    let mut script = marker_path("delayed-replacement-script");
    script.set_extension("php");
    let worker_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/php-worker/worker.php")
        .to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "\\'");
    let startup_literal = startup_marker
        .to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "\\'");
    std::fs::write(
        &script,
        format!(
            "<?php\n$marker = '{startup_literal}';\n$count = is_file($marker) ? (int) file_get_contents($marker) : 0;\nfile_put_contents($marker, (string) ($count + 1), LOCK_EX);\nif ($count > 0) {{ usleep(400000); }}\nrequire '{worker_script}';\n"
        ),
    )
    .unwrap();
    let runtime = Arc::new(php_runtime_with_script(1, 8, None, None, &script));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial_generation = pool.snapshot().workers[0].generation;
    let start = marker_path("zero-start");
    let crash_path = format!("/crash?ms=100&start_marker={}", url_encode(&start));
    let address = server.address;
    let crashing =
        tokio::spawn(async move { request_at(address, &close_request(&crash_path)).await });
    wait_for_marker(&start).await;
    let address = server.address;
    let pending = tokio::spawn(async move { request_at(address, &close_request("/hello")).await });

    // Category B: zero live workers is transient in 0.3.0 while the pending
    // replacement owns idle_tx; correctness still requires bounded responses.
    let failed = tokio::time::timeout(Duration::from_secs(2), crashing)
        .await
        .expect("crashing request must not hang")
        .unwrap();
    assert!(failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
    let recovering = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 0
            && snapshot.workers[0].generation > initial_generation
            && snapshot.workers[0].state == WorkerLifecycleState::Bootstrapping
    })
    .await;
    assert_eq!(recovering.workers[0].generation, initial_generation + 1);
    // The next generation is already on its way, so a request that arrives
    // now waits for it instead of being refused.
    let new_request = tokio::time::timeout(
        Duration::from_secs(3),
        server.request(&close_request("/hello")),
    )
    .await
    .expect("a request during the replacement must be answered");
    assert!(new_request.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let pending = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .expect("accepted request must resolve after replacement READY")
        .unwrap();
    assert!(pending.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let recovered = wait_for_pool(pool, |snapshot| snapshot.ready_workers == 1).await;
    assert_eq!(recovered.workers[0].generation, initial_generation + 1);
    let verification = server.request(&close_request("/hello")).await;
    assert!(verification.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let _ = tokio::fs::remove_file(start).await;
    server.stop().await;
    let _ = tokio::fs::remove_file(startup_marker).await;
    let _ = tokio::fs::remove_file(script).await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn respawn_after_idle_crash_restores_target() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    kill_process(initial.pid.unwrap()).await;

    // 0.4 supersedes the 0.3 expectation of a 502 here, and 0.8 moved the
    // detection earlier: the generation watches its idle process, so the
    // replacement starts at the death instead of at the next request, and that
    // request runs exactly once on the new process. A request that still races
    // the death is never written to the dead pipe; `redispatch_not_started`'s
    // unit test pins that it is queued again rather than failed. The execution
    // marker keeps this honest: a replay writes a second line.
    wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    let execution = marker_path("idle-crash-redispatch");
    let path = format!(
        "/state?execution_marker={}&execution_id=redispatched-once",
        url_encode(&execution)
    );
    let detecting = server.request(&close_request(&path)).await;
    let (detecting_headers, detecting_body) = split_response(&detecting);
    assert!(
        detecting_headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "the request after an idle crash must be served by the replacement"
    );
    assert_ne!(
        json_number(detecting_body, "pid") as u32,
        initial.pid.unwrap()
    );
    assert_eq!(marker_lines(&execution), ["redispatched-once"]);
    let _ = tokio::fs::remove_file(execution).await;
    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_eq!(recovered.target_workers, 1);
    assert_eq!(recovered.workers[0].slot, initial.slot);
    assert_eq!(recovered.workers[0].generation, initial.generation + 1);
    assert_ne!(recovered.workers[0].pid, initial.pid);
    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn respawn_after_inflight_crash_restores_target() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    let started = marker_path("inflight-respawn-started");
    let path = format!("/crash?ms=25&start_marker={}", url_encode(&started));
    let failed = server.request(&close_request(&path)).await;
    assert!(failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_eq!(recovered.workers[0].generation, initial.generation + 1);
    assert_ne!(recovered.workers[0].pid, initial.pid);
    assert!(started.exists());
    let _ = tokio::fs::remove_file(started).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn possibly_started_request_is_never_retried() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial_generation = pool.snapshot().workers[0].generation;
    let execution = marker_path("possibly-started-once");
    let path = format!(
        "/crash?execution_marker={}&execution_id=unique-crash",
        url_encode(&execution)
    );
    let failed = server.request(&close_request(&path)).await;
    assert!(failed.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
    wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial_generation
    })
    .await;
    assert_eq!(marker_lines(&execution), ["unique-crash"]);
    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    let _ = tokio::fs::remove_file(execution).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn degraded_w4_to_w3_then_recovers() {
    let server = TestServer::start_with(4, 32).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    let start = marker_path("w4-degraded-start");
    let path = format!("/crash?ms=200&start_marker={}", url_encode(&start));
    let address = server.address;
    let crashing = tokio::spawn(async move { request_at(address, &close_request(&path)).await });
    let failed_pid = wait_for_marker(&start).await.parse::<u32>().unwrap();
    let failed_slot = initial
        .workers
        .iter()
        .find(|worker| worker.pid == Some(failed_pid))
        .unwrap()
        .slot;

    let mut unaffected = Vec::new();
    for _ in 0..3 {
        let address = server.address;
        unaffected.push(tokio::spawn(async move {
            request_at(address, &close_request("/state-delay?ms=25")).await
        }));
    }
    for response in unaffected {
        let response = response.await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }
    assert!(
        crashing
            .await
            .unwrap()
            .starts_with(b"HTTP/1.1 502 Bad Gateway\r\n")
    );
    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 4
            && snapshot.workers[failed_slot].generation > initial.workers[failed_slot].generation
    })
    .await;
    assert_eq!(recovered.target_workers, 4);
    assert_eq!(recovered.workers[failed_slot].slot, failed_slot);
    assert_eq!(
        recovered.workers[failed_slot].generation,
        initial.workers[failed_slot].generation + 1
    );
    let _ = tokio::fs::remove_file(start).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn all_workers_crash_then_pool_recovers() {
    let server = TestServer::start_with(4, 32).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    for pid in initial.workers.iter().filter_map(|worker| worker.pid) {
        kill_process(pid).await;
    }

    // 0.4 made the status of these four requests genuinely non-deterministic,
    // and asserting a specific one was always wrong. Each request is dispatched
    // to a worker that is already dead, which proves PHP never saw it, so it is
    // queued again once; whether the retry finds a replacement ready or another
    // corpse is a race. What must hold is what this asserts: every request is
    // answered, none hangs, no 5xx other than the two the pool can legitimately
    // produce, and the request body executed at most once per client request.
    let execution = marker_path("all-crash-execution");
    let mut detecting = Vec::new();
    for index in 0..4 {
        let address = server.address;
        let path = format!(
            "/hello?execution_marker={}&execution_id=client-{index}",
            url_encode(&execution)
        );
        detecting.push(tokio::spawn(async move {
            request_at(address, &close_request(&path)).await
        }));
    }
    let mut served = 0;
    for response in detecting {
        let response = tokio::time::timeout(Duration::from_secs(10), response)
            .await
            .expect("every request must be answered")
            .unwrap();
        let status = &response[..15.min(response.len())];
        assert!(
            status.starts_with(b"HTTP/1.1 200 ")
                || status.starts_with(b"HTTP/1.1 502 ")
                || status.starts_with(b"HTTP/1.1 503 "),
            "unexpected status: {}",
            String::from_utf8_lossy(status)
        );
        if status.starts_with(b"HTTP/1.1 200 ") {
            served += 1;
        }
    }
    // At most once, not exactly once: a request answered 502 never ran, and a
    // request answered 200 ran exactly one time.
    let executions = marker_lines(&execution);
    let unique: HashSet<&String> = executions.iter().collect();
    assert_eq!(
        executions.len(),
        unique.len(),
        "a request executed more than once: {executions:?}"
    );
    assert_eq!(
        executions.len(),
        served,
        "every served request must have executed exactly once"
    );
    let _ = tokio::fs::remove_file(execution).await;

    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 4 && snapshot.workers.iter().all(|worker| worker.generation > 1)
    })
    .await;
    assert_eq!(recovered.total_respawns, 4);
    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn graceful_recycle_after_max_requests() {
    let server = TestServer::start_with_policy(1, 8, Some(2), None).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    for _ in 0..2 {
        assert!(
            server
                .request(&close_request("/hello"))
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
    }
    let recycled = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_eq!(recycled.workers[0].generation, initial.generation + 1);
    assert_eq!(
        recycled.workers[0].spawn_reason,
        WorkerSpawnReason::MaxRequests
    );
    assert_eq!(recycled.workers[0].consecutive_failures, 0);
    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn graceful_recycle_after_max_age() {
    let server = TestServer::start_with_policy(1, 8, None, Some(1)).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    let recycled = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial.generation
    })
    .await;
    assert_eq!(recycled.workers[0].generation, initial.generation + 1);
    assert_eq!(recycled.workers[0].spawn_reason, WorkerSpawnReason::MaxAge);
    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn max_worker_age_recycles_a_pool_with_no_traffic() {
    let server = TestServer::start_with_policy(1, 8, None, Some(1)).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].generation;

    // No request is ever sent. Before the dispatcher drained idle
    // capabilities continuously, the pool published `workers * 2` tokens that
    // nobody consumed, the next generation blocked inside its publish before
    // arming its own age deadline, and recycling stopped at generation 3.
    let recycled = wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].generation >= initial + 4
    })
    .await;
    assert!(recycled.total_respawns >= 4);
    assert_eq!(recycled.workers[0].spawn_reason, WorkerSpawnReason::MaxAge);
    assert_eq!(recycled.workers[0].consecutive_failures, 0);

    // Ageing must keep advancing rather than settling on a fixed generation.
    // Serving after an age recycle is asserted by graceful_recycle_after_max_age;
    // this pool recycles every second, so it has no stable window to request in.
    wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].generation >= recycled.workers[0].generation + 2
    })
    .await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn voluntary_recycles_are_serialized_and_eventual() {
    let server = TestServer::start_with_policy(2, 8, Some(1), None).await;
    let pool = server.runtime.php_worker().unwrap();
    let mut requests = Vec::new();
    for _ in 0..2 {
        let address = server.address;
        requests.push(tokio::spawn(async move {
            request_at(address, &close_request("/delay?ms=50")).await
        }));
    }
    for request in requests {
        assert!(request.await.unwrap().starts_with(b"HTTP/1.1 200 OK\r\n"));
    }
    let recycled = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 2 && snapshot.workers.iter().all(|worker| worker.generation == 2)
    })
    .await;
    assert_eq!(recycled.total_respawns, 2);
    assert!(
        recycled
            .workers
            .iter()
            .all(|worker| worker.spawn_reason == WorkerSpawnReason::MaxRequests)
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn shutdown_during_backoff() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    for expected_generation in [2, 3] {
        assert!(
            server
                .request(&close_request("/crash"))
                .await
                .starts_with(b"HTTP/1.1 502 Bad Gateway\r\n")
        );
        if expected_generation == 2 {
            wait_for_pool(pool, |snapshot| {
                snapshot.ready_workers == 1 && snapshot.workers[0].generation == expected_generation
            })
            .await;
        }
    }
    wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].generation == 3
            && snapshot.workers[0].state == WorkerLifecycleState::Backoff
    })
    .await;
    let started = Instant::now();
    server.stop().await;
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// Kills slot 0's worker before it took any request, which is what moves a
/// slot towards the cooldown, and waits until the pool has seen it. Returns
/// false, after a short wait, when the slot has no worker right now.
async fn kill_ready_worker(pool: &hamster_wheel::php_worker::PhpWorkerPool) -> bool {
    let Some(pid) = pool.snapshot().workers[0].pid else {
        tokio::time::sleep(Duration::from_millis(25)).await;
        return false;
    };
    kill_process(pid).await;
    let observed = Instant::now() + Duration::from_secs(20);
    while pool.snapshot().workers[0].pid == Some(pid) {
        assert!(
            Instant::now() < observed,
            "the exit was never observed; last snapshot: {:#?}",
            pool.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe; drives the backoff ladder to exhaustion"]
async fn shutdown_during_prolonged_failure_cooldown() {
    // A slot past MAX_CONSECUTIVE_FAILURES waits out a cooldown of at least
    // 30 seconds before its next replacement. Shutdown must cancel that wait
    // rather than block on it, and must still leave no PHP child behind.
    let server = TestServer::start_with(1, 8).await;
    // Hold the runtime separately: `stop` consumes the server, and these
    // assertions inspect the pool afterwards.
    let runtime = Arc::clone(&server.runtime);
    let pool = runtime.php_worker().unwrap();

    let deadline = Instant::now() + Duration::from_secs(120);
    while pool.snapshot().workers[0].consecutive_failures <= 10 {
        assert!(
            Instant::now() < deadline,
            "slot never reached the cooldown band; last snapshot: {:#?}",
            pool.snapshot()
        );
        kill_ready_worker(pool).await;
    }

    let snapshot = wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].state == WorkerLifecycleState::Backoff
    })
    .await;
    assert!(
        snapshot.workers[0].consecutive_failures > 10,
        "the slot must be in the cooldown band, not the fast ladder"
    );

    let started = Instant::now();
    server.stop().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown waited for the cooldown to expire: {elapsed:?}"
    );
    assert!(
        pool.pids().is_empty(),
        "shutdown must leave no PHP child behind"
    );
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe; drives one slot to exhaustion"]
async fn one_bad_slot_does_not_disturb_healthy_slots() {
    // Failure accounting, backoff and cooldown are per slot. Driving one slot
    // into the cooldown band must leave the other three serving normally: no
    // global lifecycle lock, no pool-wide cooldown.
    let server = TestServer::start_with(4, 32).await;
    let runtime = Arc::clone(&server.runtime);
    let pool = runtime.php_worker().unwrap();
    wait_for_pool(pool, |snapshot| snapshot.ready_workers == 4).await;

    let deadline = Instant::now() + Duration::from_secs(150);
    let mut kills = 0;
    while pool.snapshot().workers[0].consecutive_failures <= 10 {
        assert!(
            Instant::now() < deadline,
            "slot 0 never reached the cooldown band; last snapshot: {:#?}",
            pool.snapshot()
        );
        // Target slot 0 specifically, by PID taken from its own snapshot.
        kills += usize::from(kill_ready_worker(pool).await);
    }
    assert!(
        kills >= 10,
        "slot 0 must have been killed repeatedly: {kills}"
    );

    let snapshot = pool.snapshot();
    assert!(snapshot.workers[0].consecutive_failures > 10);
    for (slot, worker) in snapshot.workers.iter().enumerate().take(4).skip(1) {
        assert_eq!(
            worker.consecutive_failures, 0,
            "healthy slot {slot} must not inherit slot 0's failure history"
        );
        assert!(
            matches!(
                worker.state,
                WorkerLifecycleState::Ready | WorkerLifecycleState::Busy
            ),
            "healthy slot {slot} must keep serving, was {:?}",
            worker.state
        );
    }
    assert!(
        snapshot.ready_workers >= 3,
        "three healthy workers must remain available, saw {}",
        snapshot.ready_workers
    );

    // The pool still serves while slot 0 sits in its cooldown.
    for _ in 0..10 {
        let response = server.request(&close_request("/")).await;
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "healthy slots must keep answering while one slot is in cooldown"
        );
    }

    server.stop().await;
    assert!(pool.pids().is_empty());
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe; drives the backoff ladder to exhaustion"]
async fn prolonged_failure_never_retires_a_slot_permanently() {
    // The 0.3 policy retired a slot permanently after more than ten
    // consecutive failures, which turned a long transient fault into an outage
    // that only a restart could clear. A slot must now stay replaceable: it
    // slows down, but it never stops being scheduled.
    let server = TestServer::start_with(1, 8).await;
    // Hold the runtime separately: `stop` consumes the server, and these
    // assertions inspect the pool afterwards.
    let runtime = Arc::clone(&server.runtime);
    let pool = runtime.php_worker().unwrap();

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut generations_seen = 0;
    while pool.snapshot().workers[0].consecutive_failures <= 10 {
        assert!(
            Instant::now() < deadline,
            "slot never reached the cooldown band; last snapshot: {:#?}",
            pool.snapshot()
        );
        generations_seen += usize::from(kill_ready_worker(pool).await);
    }

    let snapshot = pool.snapshot();
    assert!(
        generations_seen >= 10,
        "the slot must have been replaced repeatedly, saw {generations_seen}"
    );
    // Still a live slot with a scheduled replacement, not a terminal state.
    assert_eq!(snapshot.target_workers, 1);
    assert_eq!(snapshot.workers[0].state, WorkerLifecycleState::Backoff);
    assert!(snapshot.workers[0].generation > 10);
    // Admission stays honest while no generation is READY: callers get a
    // controlled refusal instead of blocking on capacity that is minutes away.
    assert_eq!(snapshot.ready_workers, 0);
    let response = server.request(&close_request("/")).await;
    assert!(
        response.starts_with(b"HTTP/1.1 503 Service Unavailable\r\n"),
        "degraded pool must refuse quickly, got: {}",
        String::from_utf8_lossy(&response[..response.len().min(40)])
    );

    server.stop().await;
    assert!(pool.pids().is_empty());
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn shutdown_during_replacement_bootstrap() {
    let startup_marker = marker_path("shutdown-bootstrap-count");
    let mut script = marker_path("shutdown-bootstrap-script");
    script.set_extension("php");
    let worker_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/php-worker/worker.php")
        .to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "\\'");
    let startup_literal = startup_marker
        .to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "\\'");
    std::fs::write(
        &script,
        format!(
            "<?php\n$marker = '{startup_literal}';\n$count = is_file($marker) ? (int) file_get_contents($marker) : 0;\nfile_put_contents($marker, (string) ($count + 1), LOCK_EX);\nif ($count > 0) {{ usleep(10000000); }}\nrequire '{worker_script}';\n"
        ),
    )
    .unwrap();
    let runtime = Arc::new(php_runtime_with_script(1, 8, None, None, &script));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    assert!(
        server
            .request(&close_request("/crash"))
            .await
            .starts_with(b"HTTP/1.1 502 Bad Gateway\r\n")
    );
    wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].generation == 2
            && snapshot.workers[0].state == WorkerLifecycleState::Bootstrapping
    })
    .await;
    let started = Instant::now();
    server.stop().await;
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = tokio::fs::remove_file(startup_marker).await;
    let _ = tokio::fs::remove_file(script).await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn shutdown_while_worker_busy_completes_transaction() {
    let server = TestServer::start_with(1, 8).await;
    let start = marker_path("busy-shutdown-start");
    let done = marker_path("busy-shutdown-done");
    let path = format!(
        "/delay?ms=150&start_marker={}&done_marker={}",
        url_encode(&start),
        url_encode(&done)
    );
    let address = server.address;
    let active = tokio::spawn(async move { request_at(address, &close_request(&path)).await });
    wait_for_marker(&start).await;
    server.stop().await;
    assert!(active.await.unwrap().starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(done.exists());
    let _ = tokio::fs::remove_file(start).await;
    let _ = tokio::fs::remove_file(done).await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn no_orphan_php_processes() {
    let server = TestServer::start_with(4, 32).await;
    let pids = server.runtime.php_worker().unwrap().pids();
    server.stop().await;
    for pid in pids {
        assert!(
            !process_exists(pid).await,
            "PHP PID {pid} survived shutdown"
        );
    }
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn generation_increments_while_slot_remains_stable() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    for expected_generation in 2..=3 {
        assert!(
            server
                .request(&close_request("/crash"))
                .await
                .starts_with(b"HTTP/1.1 502 Bad Gateway\r\n")
        );
        let snapshot = wait_for_pool(pool, |snapshot| {
            snapshot.ready_workers == 1 && snapshot.workers[0].generation == expected_generation
        })
        .await;
        assert_eq!(snapshot.workers[0].slot, initial.slot);
        assert_ne!(snapshot.workers[0].pid, initial.pid);
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn all_0_2_cancellation_invariants_remain_unchanged() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].clone();
    let start = marker_path("v02-invariant-start");
    let done = marker_path("v02-invariant-done");
    let path = format!(
        "/delay?ms=100&start_marker={}&done_marker={}",
        url_encode(&start),
        url_encode(&done)
    );
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream.write_all(&close_request(&path)).await.unwrap();
    wait_for_marker(&start).await;
    drop(stream);
    wait_for_marker(&done).await;
    let verification = server.request(&close_request("/state")).await;
    let (_, body) = split_response(&verification);
    assert_eq!(json_number(body, "pid") as u32, initial.pid.unwrap());
    assert_eq!(pool.snapshot().workers[0].generation, initial.generation);
    assert_eq!(pool.snapshot().total_respawns, 0);
    let _ = tokio::fs::remove_file(start).await;
    let _ = tokio::fs::remove_file(done).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn cancellation_stress_keeps_every_worker_healthy() {
    let server = TestServer::start_with(4, 64).await;
    let expected: HashSet<u32> = server
        .runtime
        .php_worker()
        .unwrap()
        .pids()
        .into_iter()
        .collect();
    for round in 0..8 {
        let mut streams = Vec::new();
        let mut starts = Vec::new();
        let mut dones = Vec::new();
        for worker in 0..4 {
            let start = marker_path(&format!("stress-{round}-{worker}-start"));
            let done = marker_path(&format!("stress-{round}-{worker}-done"));
            let path = format!(
                "/delay?ms=20&start_marker={}&done_marker={}",
                url_encode(&start),
                url_encode(&done)
            );
            let mut stream = TcpStream::connect(server.address).await.unwrap();
            stream.write_all(&close_request(&path)).await.unwrap();
            streams.push(stream);
            starts.push(start);
            dones.push(done);
        }
        for marker in &starts {
            wait_for_marker(marker).await;
        }
        drop(streams);
        for marker in &dones {
            wait_for_marker(marker).await;
        }
        for marker in starts.into_iter().chain(dones) {
            let _ = tokio::fs::remove_file(marker).await;
        }
    }
    assert_eq!(
        server
            .runtime
            .php_worker()
            .unwrap()
            .pids()
            .into_iter()
            .collect::<HashSet<_>>(),
        expected
    );
    for _ in 0..16 {
        let response = server.request(&close_request("/hello")).await;
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "10,000-request lifecycle soak; requires repository php/8.5/php.exe"]
async fn long_correctness_soak_with_forced_failures() {
    let server = TestServer::start_with(4, 64).await;
    let pool = server.runtime.php_worker().unwrap();
    let execution = marker_path("lifecycle-soak-executions");
    let mut expected = Vec::with_capacity(10_004);

    for index in 0..10_000_u64 {
        if index > 0 && index % 2_500 == 0 {
            let id = format!("forced-{index}");
            expected.push(id.clone());
            let path = format!(
                "/crash?execution_marker={}&execution_id={id}",
                url_encode(&execution)
            );
            let before = pool.snapshot().total_respawns;
            assert!(
                server
                    .request(&close_request(&path))
                    .await
                    .starts_with(b"HTTP/1.1 502 Bad Gateway\r\n")
            );
            wait_for_pool(pool, |snapshot| {
                snapshot.ready_workers == 4 && snapshot.total_respawns > before
            })
            .await;
        }
        let id = format!("request-{index}");
        expected.push(id.clone());
        let path = format!(
            "/hello?execution_marker={}&execution_id={id}",
            url_encode(&execution)
        );
        assert!(
            server
                .request(&close_request(&path))
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
    }

    let actual = marker_lines(&execution);
    assert_eq!(actual.len(), expected.len());
    assert_eq!(
        actual.iter().collect::<HashSet<_>>().len(),
        actual.len(),
        "no request marker may be executed twice"
    );
    assert_eq!(
        actual.into_iter().collect::<HashSet<_>>(),
        expected.into_iter().collect()
    );
    assert_eq!(pool.snapshot().ready_workers, 4);
    let _ = tokio::fs::remove_file(execution).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "60-second random-kill stress; requires repository php/8.5/php.exe"]
async fn random_kill_stress_under_continuous_load() {
    let server = TestServer::start_with(4, 128).await;
    let pool = server.runtime.php_worker().unwrap();
    let execution = marker_path("random-kill-executions");
    let stopping = Arc::new(AtomicBool::new(false));
    let next_id = Arc::new(AtomicU64::new(1));
    let stress_seconds = std::env::var("HAMSTER_STRESS_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(60);
    let kill_interval = Duration::from_millis(stress_seconds.saturating_mul(1_000) / 8);
    let mut traffic = Vec::new();

    for _ in 0..4 {
        let stopping = Arc::clone(&stopping);
        let next_id = Arc::clone(&next_id);
        let marker = execution.clone();
        let address = server.address;
        traffic.push(tokio::spawn(async move {
            while !stopping.load(Ordering::Acquire) {
                let id = next_id.fetch_add(1, Ordering::AcqRel);
                let path = format!(
                    "/delay?ms=5&execution_marker={}&execution_id=stress-{id}",
                    url_encode(&marker)
                );
                let response = request_at(address, &close_request(&path)).await;
                assert!(
                    response.starts_with(b"HTTP/1.1 200 OK\r\n")
                        || response.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n")
                        || response.starts_with(b"HTTP/1.1 503 Service Unavailable\r\n")
                );
            }
        }));
    }

    let mut seed = 0x9e37_79b9_u64;
    for _ in 0..8 {
        tokio::time::sleep(kill_interval).await;
        let live = wait_for_pool(pool, all_workers_live).await;
        let respawns_before = live.total_respawns;
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let victim = &live.workers[(seed as usize) % live.workers.len()];
        kill_process(victim.pid.unwrap()).await;
        wait_for_pool(pool, |snapshot| {
            all_workers_live(snapshot) && snapshot.total_respawns > respawns_before
        })
        .await;
    }
    stopping.store(true, Ordering::Release);
    for task in traffic {
        task.await.unwrap();
    }
    let recovered = wait_for_pool(pool, |snapshot| snapshot.ready_workers == 4).await;
    assert!(
        recovered.total_respawns <= 8,
        "each kill permits at most one replacement"
    );
    assert!(recovered.total_respawns > 0);
    for _ in 0..32 {
        assert!(
            server
                .request(&close_request("/hello"))
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
    }
    let executions = marker_lines(&execution);
    assert_eq!(
        executions.iter().collect::<HashSet<_>>().len(),
        executions.len(),
        "random kills must not cause duplicate execution"
    );
    let final_pids = recovered
        .workers
        .iter()
        .filter_map(|worker| worker.pid)
        .collect::<Vec<_>>();
    let _ = tokio::fs::remove_file(execution).await;
    server.stop().await;
    for pid in final_pids {
        assert!(
            !process_exists(pid).await,
            "PHP PID {pid} survived stress shutdown"
        );
    }
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn shutdown_drains_inflight_queued_and_disconnected_requests() {
    let server = TestServer::start_with(2, 8).await;
    let mut active_tasks = Vec::new();
    let mut starts = Vec::new();
    for worker in 0..2 {
        let start = marker_path(&format!("shutdown-{worker}-start"));
        let path = format!("/delay?ms=100&start_marker={}", url_encode(&start));
        let address = server.address;
        active_tasks.push(tokio::spawn(async move {
            request_at(address, &close_request(&path)).await
        }));
        starts.push(start);
    }
    for marker in &starts {
        wait_for_marker(marker).await;
    }

    let mut queued_tasks = Vec::new();
    for _ in 0..3 {
        let address = server.address;
        queued_tasks.push(tokio::spawn(async move {
            request_at(address, &close_request("/delay?ms=20")).await
        }));
    }
    let mut disconnected = TcpStream::connect(server.address).await.unwrap();
    disconnected
        .write_all(&close_request("/delay?ms=20"))
        .await
        .unwrap();
    drop(disconnected);
    tokio::time::sleep(Duration::from_millis(20)).await;

    server.stop().await;
    for task in active_tasks.into_iter().chain(queued_tasks) {
        let response = task.await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }
    for marker in starts {
        let _ = tokio::fs::remove_file(marker).await;
    }
}

#[cfg(windows)]
#[test]
#[ignore = "helper for the Windows Ctrl+C integration test"]
fn ctrl_c_helper_entry() {
    let Ok(target) = std::env::var("HAMSTER_CTRL_C_TARGET") else {
        return;
    };
    let target = target.parse::<u32>().unwrap();
    // 0 is CTRL_C_EVENT, 1 is CTRL_BREAK_EVENT.
    let event = std::env::var("HAMSTER_CTRL_EVENT").map_or(0, |event| event.parse().unwrap());
    // The helper is attached to the same console, so it receives the event
    // too. A null handler would ignore only Ctrl+C; this ignores both.
    unsafe extern "system" fn ignore_console_event(_: u32) -> i32 {
        1
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeConsole() -> i32;
        fn AttachConsole(process_id: u32) -> i32;
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        fn GenerateConsoleCtrlEvent(ctrl_event: u32, process_group_id: u32) -> i32;
    }
    unsafe {
        FreeConsole();
        assert_ne!(AttachConsole(target), 0);
        assert_ne!(SetConsoleCtrlHandler(Some(ignore_console_event), 1), 0);
        assert_ne!(GenerateConsoleCtrlEvent(event, 0), 0);
    }
    std::thread::sleep(Duration::from_millis(200));
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe and a Windows console"]
async fn ctrl_c_stops_server_and_reaps_pool() {
    use std::{os::windows::process::CommandExt, process::Stdio};
    use tokio::io::{AsyncBufReadExt, BufReader};

    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleCP() -> u32;
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    if unsafe { GetConsoleCP() } == 0 {
        eprintln!(
            "SKIPPED: ctrl_c_stops_server_and_reaps_pool requires an attached Windows console"
        );
        return;
    }
    // A process that ignores Ctrl+C passes that attribute to every child it
    // creates, and shells disagree about setting it: a plain console session
    // does not, while some non-interactive shells do. Inherited through cargo
    // and this test binary, it reaches the server and silently swallows the
    // event, so the test would measure the launching shell instead of
    // Hamster. Clearing it here makes the server's disposition the same on
    // every machine. Verified: without this the server never sees CTRL_C_EVENT
    // and stays up; with it the server shuts down in about 0.2 s.
    // SAFETY: a null handler with `add = 0` only clears this process's own
    // ignore attribute; it installs nothing.
    unsafe { SetConsoleCtrlHandler(None, 0) };

    let config_path = marker_path("ctrl-config").with_extension("toml");
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_hamster-wheel"));
    let php = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 2\nqueue_capacity = 8\n",
        toml_literal(&php),
        toml_literal(&script)
    );
    tokio::fs::write(&config_path, source).await.unwrap();

    common::end_children_with_this_process();
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--config")
        .arg(&config_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command.as_std_mut().creation_flags(CREATE_NEW_CONSOLE);
    let mut child = command.spawn().unwrap();
    let server_pid = child.id().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut output = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            output.push(line);
        }
        output
    });
    let mut lines = BufReader::new(stdout).lines();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("Hamster Wheel listening") {
                return;
            }
        }
        panic!("server exited before listening");
    })
    .await
    .expect("server should become ready");

    let helper = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--ignored")
        .arg("--exact")
        .arg("ctrl_c_helper_entry")
        .env("HAMSTER_CTRL_C_TARGET", server_pid.to_string())
        .output()
        .unwrap();
    assert!(
        helper.status.success(),
        "Ctrl+C helper failed: {}{}",
        String::from_utf8_lossy(&helper.stdout),
        String::from_utf8_lossy(&helper.stderr)
    );
    let status = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(result) => result.unwrap(),
        Err(_) => {
            child.kill().await.unwrap();
            panic!("server did not stop after console signal");
        }
    };
    assert!(status.success());
    let diagnostics = stderr_task.await.unwrap();
    assert_no_unexpected(&diagnostics);
    let _ = tokio::fs::remove_file(config_path).await;
}

/// A server in its own console with both standard streams piped, which is how
/// a supervisor or log shipper runs it. The tests below close one of those
/// pipes while the server runs and then check that Hamster keeps its normal
/// failure and shutdown behavior instead of dying on the next output line.
#[cfg(windows)]
struct ConsoleServer {
    child: tokio::process::Child,
    pid: u32,
    address: SocketAddr,
    workers: Vec<WorkerProcess>,
    stdout: Option<tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>>,
    stderr: Option<tokio::process::ChildStderr>,
    config_path: PathBuf,
}

#[cfg(windows)]
impl ConsoleServer {
    /// `None` when there is no console to create a child console from. With
    /// `tls`, an HTTPS listener is added beside the cleartext one, which is
    /// what makes the server handle Ctrl+Break as a certificate reload.
    async fn start(name: &str, workers: usize, tls: bool) -> Option<Self> {
        use std::{os::windows::process::CommandExt, process::Stdio};
        use tokio::io::{AsyncBufReadExt, BufReader};

        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetConsoleCP() -> u32;
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        if unsafe { GetConsoleCP() } == 0 {
            eprintln!("SKIPPED: {name} requires an attached Windows console");
            return None;
        }
        // See ctrl_c_stops_server_and_reaps_pool: an inherited ignore-Ctrl+C
        // attribute would otherwise reach the server.
        // SAFETY: clears only this process's own ignore attribute.
        unsafe { SetConsoleCtrlHandler(None, 0) };

        let config_path = marker_path(name).with_extension("toml");
        let php = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("php/8.5/php.exe");
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
        let tls_section = if tls {
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
                .unwrap()
                .self_signed(&key)
                .unwrap();
            let cert_path = config_path.with_extension("pem");
            let key_path = config_path.with_extension("key");
            tokio::fs::write(&cert_path, cert.pem()).await.unwrap();
            tokio::fs::write(&key_path, key.serialize_pem())
                .await
                .unwrap();
            format!(
                "\n[server.tls]\nlisten = \"127.0.0.2:0\"\n\n[[server.tls.certificates]]\ncert = {}\nkey = {}\nnames = [\"localhost\"]\ndefault = true\n",
                toml_literal(&cert_path),
                toml_literal(&key_path)
            )
        } else {
            String::new()
        };
        let source = format!(
            "[server]\nlisten = \"127.0.0.1:0\"\n{tls_section}\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = {workers}\nqueue_capacity = 8\n",
            toml_literal(&php),
            toml_literal(&script)
        );
        tokio::fs::write(&config_path, source).await.unwrap();

        common::end_children_with_this_process();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_hamster-wheel"));
        command
            .arg("--config")
            .arg(&config_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.as_std_mut().creation_flags(CREATE_NEW_CONSOLE);
        let mut child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let stderr = child.stderr.take();

        let mut worker_pids = Vec::new();
        let address = tokio::time::timeout(Duration::from_secs(10), async {
            // Listening lines are printed cleartext first, then HTTPS.
            let mut cleartext = None;
            while let Some(line) = stdout.next_line().await.unwrap() {
                if let Some(rest) = line.rsplit(" worker ").next()
                    && line.contains(" ready after ")
                {
                    worker_pids.push(rest.split(' ').next().unwrap().parse::<u32>().unwrap());
                }
                if let Some(address) = line.strip_prefix("Hamster Wheel listening on http://") {
                    cleartext = Some(address.parse::<SocketAddr>().unwrap());
                    if !tls {
                        return cleartext.unwrap();
                    }
                }
                if line.starts_with("Hamster Wheel listening on https://") {
                    return cleartext.expect("cleartext listener printed first");
                }
            }
            panic!("server exited before listening");
        })
        .await
        .expect("server should become ready");
        assert_eq!(worker_pids.len(), workers, "one ready line per worker");

        Some(Self {
            child,
            pid,
            address,
            workers: worker_pids.into_iter().map(WorkerProcess::open).collect(),
            stdout: Some(stdout),
            stderr,
            config_path,
        })
    }

    async fn get(&self, path: &str) -> String {
        console_get(self.address, path).await
    }

    /// Delivers a console control event to every process attached to the
    /// server's console, as a key press in that console would.
    async fn console_event(&self, event: u32) {
        let helper = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--exact")
            .arg("ctrl_c_helper_entry")
            .env("HAMSTER_CTRL_C_TARGET", self.pid.to_string())
            .env("HAMSTER_CTRL_EVENT", event.to_string())
            .output()
            .await
            .unwrap();
        assert!(
            helper.status.success(),
            "console event helper failed: {}{}",
            String::from_utf8_lossy(&helper.stdout),
            String::from_utf8_lossy(&helper.stderr)
        );
    }

    /// Sends Ctrl+C and waits for the process to exit.
    async fn ctrl_c(&mut self) -> std::process::ExitStatus {
        self.console_event(0).await;
        match tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await {
            Ok(result) => result.unwrap(),
            Err(_) => {
                self.child.kill().await.unwrap();
                panic!("server did not stop after Ctrl+C");
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ConsoleServer {
    fn drop(&mut self) {
        for extension in ["toml", "pem", "key"] {
            let _ = std::fs::remove_file(self.config_path.with_extension(extension));
        }
    }
}

#[cfg(windows)]
async fn console_get(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(&close_request(path)).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("response within ten seconds")
        .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

/// Starts a slow request and returns once PHP is executing it, so a console
/// event sent next arrives while the request is in flight.
#[cfg(windows)]
async fn start_in_flight(address: SocketAddr, name: &str) -> JoinHandle<String> {
    let marker = marker_path(name);
    let path = format!("/delay?ms=1500&start_marker={}", url_encode(&marker));
    let request = tokio::spawn(async move { console_get(address, &path).await });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "the slow request never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_file(&marker);
    request
}

/// A handle to a live worker, opened while it is known to be running. Unlike a
/// PID, which Windows reuses quickly while a parallel suite spawns php.exe, the
/// handle keeps naming this process after it exits and reports its exit code:
/// the fixture exits 0 after SHUTDOWN_ACK, while a kill reports 1.
#[cfg(windows)]
struct WorkerProcess {
    pid: u32,
    handle: isize,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> isize;
    fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
    fn GetExitCodeProcess(handle: isize, exit_code: *mut u32) -> i32;
    fn CloseHandle(handle: isize) -> i32;
}

#[cfg(windows)]
impl WorkerProcess {
    fn open(pid: u32) -> Self {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        // SAFETY: plain Win32 call; a null result is checked below.
        let handle =
            unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        assert_ne!(handle, 0, "open worker {pid} while it is running");
        Self { pid, handle }
    }

    fn is_running(&self) -> bool {
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        // SAFETY: the handle is owned by self and open.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
    }

    /// The exit code, once the process has exited within five seconds.
    fn exit_code(&self) -> u32 {
        const WAIT_OBJECT_0: u32 = 0;
        // SAFETY: the handle is owned by self and open.
        let waited = unsafe { WaitForSingleObject(self.handle, 5_000) };
        assert_eq!(
            waited, WAIT_OBJECT_0,
            "worker {} is still running",
            self.pid
        );
        let mut code = 0;
        // SAFETY: as above; `code` outlives the call.
        assert_ne!(unsafe { GetExitCodeProcess(self.handle, &mut code) }, 0);
        code
    }
}

#[cfg(windows)]
impl Drop for WorkerProcess {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by self and closed exactly once.
        unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(windows)]
fn collect_lines<R>(pipe: R) -> JoinHandle<Vec<String>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::{AsyncBufReadExt, BufReader};
    tokio::spawn(async move {
        let mut lines = BufReader::new(pipe).lines();
        let mut output = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            output.push(line);
        }
        output
    })
}

/// A supervisor that stops reading and closes the server's stdout must not
/// turn the next operational line, here the shutdown line, into a panic that
/// skips the orderly worker shutdown.
#[cfg(windows)]
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe and a Windows console"]
async fn a_closed_stdout_does_not_turn_ctrl_c_into_a_panic() {
    let Some(mut server) = ConsoleServer::start("stdout-closed", 2, false).await else {
        return;
    };
    let diagnostics = collect_lines(server.stderr.take().unwrap());
    drop(server.stdout.take());

    let response = server.get("/").await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");

    let status = server.ctrl_c().await;
    let diagnostics = diagnostics.await.unwrap();
    assert!(
        status.success(),
        "exit {status:?}, diagnostics: {diagnostics:?}"
    );
    assert_no_unexpected(&diagnostics);
    for worker in &server.workers {
        assert_eq!(
            worker.exit_code(),
            0,
            "worker {} was not shut down",
            worker.pid
        );
    }
}

/// Diagnostics go to stderr from the connection tasks, the generation tasks
/// and the pool supervisor. With stderr closed, a worker crash must still be
/// answered, replaced and shut down exactly as it is with stderr open.
#[cfg(windows)]
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe and a Windows console"]
async fn a_closed_stderr_does_not_stop_a_crashed_worker_from_being_replaced() {
    let Some(mut server) = ConsoleServer::start("stderr-closed", 1, false).await else {
        return;
    };
    let output = collect_lines(server.stdout.take().unwrap().into_inner());
    drop(server.stderr.take());

    let first = server.get("/state").await;
    assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");
    let crashed = server.get("/crash").await;
    assert!(crashed.starts_with("HTTP/1.1 502 "), "{crashed}");

    let deadline = Instant::now() + Duration::from_secs(10);
    let replacement = loop {
        let response = server.get("/state").await;
        if response.starts_with("HTTP/1.1 200 OK\r\n") {
            break response;
        }
        assert!(
            Instant::now() < deadline,
            "no replacement worker served within ten seconds: {response}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let replacement_pid = replacement
        .split("\"pid\":")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|pid| pid.parse::<u32>().ok())
        .expect("state response carries the worker pid");
    assert_ne!(
        server.workers[0].pid, replacement_pid,
        "the crashed worker cannot still be serving"
    );
    let replacement = WorkerProcess::open(replacement_pid);

    let status = server.ctrl_c().await;
    let output = output.await.unwrap();
    assert!(status.success(), "exit {status:?}, stdout: {output:?}");
    assert!(
        output.iter().any(|line| line == "Hamster Wheel stopped"),
        "{output:?}"
    );
    assert_eq!(server.workers[0].exit_code(), 42, "the crashed worker");
    assert_eq!(
        replacement.exit_code(),
        0,
        "the replacement was not shut down"
    );
}

/// Ctrl+C in the server's console is Hamster's stop request. Shutdown drains
/// accepted PHP work and then stops each worker with SHUTDOWN, so the console
/// event must reach Hamster only: a worker sharing the console would be ended
/// by the same key press, taking its in-flight request with it.
#[cfg(windows)]
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe and a Windows console"]
async fn ctrl_c_drains_an_in_flight_php_request() {
    let Some(mut server) = ConsoleServer::start("ctrl-c-drain", 1, false).await else {
        return;
    };
    let diagnostics = collect_lines(server.stderr.take().unwrap());
    let _output = collect_lines(server.stdout.take().unwrap().into_inner());

    let in_flight = start_in_flight(server.address, "ctrl-c-drain-start").await;
    let status = server.ctrl_c().await;
    let response = in_flight.await.unwrap();
    let diagnostics = diagnostics.await.unwrap();

    assert!(
        response.starts_with("HTTP/1.1 200 OK\r\n") && response.ends_with("delayed"),
        "the in-flight request must complete: {response:?}, diagnostics: {diagnostics:?}"
    );
    assert!(
        status.success(),
        "exit {status:?}, diagnostics: {diagnostics:?}"
    );
    assert_eq!(
        server.workers[0].exit_code(),
        0,
        "the worker must stop through SHUTDOWN, not the console event"
    );
    assert_no_unexpected(&diagnostics);
}

/// Ctrl+Break in the server's console reloads TLS certificates and nothing
/// else. PHP workers must keep serving across it, including the request in
/// flight when it arrives.
#[cfg(windows)]
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe and a Windows console"]
async fn ctrl_break_reload_leaves_php_workers_serving() {
    let Some(mut server) = ConsoleServer::start("ctrl-break-php", 2, true).await else {
        return;
    };
    let diagnostics = collect_lines(server.stderr.take().unwrap());
    let output = collect_lines(server.stdout.take().unwrap().into_inner());

    let in_flight = start_in_flight(server.address, "ctrl-break-start").await;
    server.console_event(1).await;
    let response = in_flight.await.unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200 OK\r\n") && response.ends_with("delayed"),
        "the in-flight request must complete across a reload: {response:?}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    for worker in &server.workers {
        assert!(
            worker.is_running(),
            "worker {} ended on Ctrl+Break with {:#x}",
            worker.pid,
            worker.exit_code()
        );
    }
    let state = server.get("/state").await;
    assert!(state.starts_with("HTTP/1.1 200 OK\r\n"), "{state}");

    let status = server.ctrl_c().await;
    let output = output.await.unwrap();
    let diagnostics = diagnostics.await.unwrap();
    assert!(
        output
            .iter()
            .any(|line| line.starts_with("TLS certificate reload succeeded")),
        "the reload must have run: {output:?}"
    );
    assert!(
        status.success(),
        "exit {status:?}, diagnostics: {diagnostics:?}"
    );
    for worker in &server.workers {
        assert_eq!(
            worker.exit_code(),
            0,
            "worker {} was not shut down",
            worker.pid
        );
    }
    assert_no_unexpected(&diagnostics);
}

/// A pool whose bootstrap outlasts the default five-second READY budget, as a
/// first start does when the machine has not opened the application's files
/// recently, fails to start by default and starts with `startup_timeout`. The
/// same budget applies to a replacement generation, which must not be killed
/// at five seconds either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn startup_timeout_admits_a_bootstrap_slower_than_the_default_budget() {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/delayed_ready.php");
    let runtime = |extra: &str| {
        let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
        let source = format!(
            "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nqueue_capacity = 8\n{extra}\n[hosts.locations.php.env]\nHAMSTER_READY_DELAY_MS = \"6500\"\n",
            toml_literal(&executable),
            toml_literal(&script)
        );
        Arc::new(
            config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
                .expect("config compiles"),
        )
    };

    let default_budget = runtime("");
    let started = Instant::now();
    let error = default_budget
        .start_workers()
        .await
        .expect_err("a 6.5 s bootstrap exceeds the default five seconds");
    assert!(error.to_string().contains("READY timeout"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    default_budget.shutdown_workers().await.unwrap();

    let server = TestServer::start_runtime(runtime("startup_timeout = 12\n")).await;
    let pool = server.runtime.php_worker().unwrap();
    assert_eq!(pool.startup_timeout(), Duration::from_secs(12));
    let response = server.request(&close_request("/")).await;
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));

    // The replacement boots just as slowly and must be given the same budget.
    let crashed = server.request(&close_request("/crash")).await;
    assert!(crashed.starts_with(b"HTTP/1.1 502 "));
    let replaced = wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].generation == 2 && snapshot.live_workers == 1
    })
    .await;
    assert_eq!(
        replaced.workers[0].consecutive_failures, 1,
        "the replacement itself must not have failed at five seconds"
    );
    let response = server.request(&close_request("/")).await;
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    server.stop().await;
}

/// A response larger than one 8 MiB protocol frame reaches the client whole,
/// sent by the worker in parts; one past `max_response_size` fails only its
/// own request, and the pool goes on serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_response_larger_than_a_frame_arrives_whole_up_to_its_limit() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nqueue_capacity = 8\nrequest_timeout = 30\nmax_response_size = 16777216\n",
        toml_literal(&executable),
        toml_literal(&script)
    );
    let runtime = Arc::new(
        config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
            .expect("config compiles"),
    );
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();

    const BYTES: usize = 12_000_000;
    let response = server
        .request(&close_request(&format!("/big?bytes={BYTES}")))
        .await;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head")
        + 4;
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200 ok\r\n"), "{head}");
    assert!(
        head.contains(&format!("content-length: {BYTES}\r\n")),
        "{head}"
    );
    let body = &response[split..];
    assert_eq!(body.len(), BYTES);
    let pattern = b"0123456789abcdef";
    assert!(
        body.iter()
            .enumerate()
            .all(|(index, byte)| *byte == pattern[index % 16]),
        "the parts must arrive in order and whole"
    );

    // Past the ceiling the worker refuses to send it; that generation is
    // replaced and the next request is served.
    let refused = server.request(&close_request("/big?bytes=20000000")).await;
    assert!(
        refused.starts_with(b"HTTP/1.1 502 "),
        "{}",
        String::from_utf8_lossy(&refused[..40])
    );
    wait_for_pool(pool, |snapshot| snapshot.live_workers == 1).await;
    let small = server.request(&close_request("/big?bytes=10")).await;
    assert!(small.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(small.ends_with(b"0123456789"));
    server.stop().await;
}

/// A response sent in parts reaches the client as the worker writes it, so a
/// client that leaves after the head does not stop the worker: Hamster reads
/// the rest of the response and the same worker serves the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_client_that_leaves_a_large_response_early_does_not_cost_its_worker() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let server = TestServer::start_runtime(Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        false,
    )))
    .await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();

    for _ in 0..3 {
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        stream
            .write_all(&close_request("/big?bytes=30000000"))
            .await
            .unwrap();
        let mut head = vec![0; 4096];
        let read = stream.read(&mut head).await.unwrap();
        assert!(head[..read].starts_with(b"HTTP/1.1 200 OK\r\n"));
        drop(stream);
    }

    let state = server.request(&close_request("/state")).await;
    assert!(state.starts_with(b"HTTP/1.1 200 OK\r\n"));
    // Three /big requests and this /state, all on the first worker.
    assert_eq!(json_number(split_response(&state).1, "request"), 4);
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    assert_eq!(
        (after.workers[0].generation, after.workers[0].pid),
        (initial.workers[0].generation, initial.workers[0].pid)
    );
    server.stop().await;
}

/// A worker that dies after sending part of a large response cuts that
/// response short: the client sees fewer bytes than its Content-Length, never
/// a complete-looking response, and the pool replaces the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_worker_that_dies_inside_a_large_response_cuts_it_short() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let server = TestServer::start_runtime(Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        false,
    )))
    .await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();

    const BYTES: usize = 12_000_000;
    let response = server
        .request(&close_request(&format!("/big-then-exit?bytes={BYTES}")))
        .await;
    let (head, body) = split_response(&response);
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200 ok\r\n"), "{head}");
    assert!(
        head.contains(&format!("content-length: {BYTES}\r\n")),
        "{head}"
    );
    assert!(
        body.len() < BYTES,
        "a cut response must not look whole: {} bytes",
        body.len()
    );

    wait_for_pool(pool, |snapshot| {
        snapshot.live_workers == 1 && snapshot.total_respawns > initial.total_respawns
    })
    .await;
    let small = server.request(&close_request("/big?bytes=10")).await;
    assert!(small.ends_with(b"0123456789"));
    server.stop().await;
}

/// A large response sent before cleanup streams like any other, and the
/// worker still finishes its cleanup before it takes the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_large_response_before_cleanup_streams_and_then_cleans_up() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let server = TestServer::start_runtime(Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        true,
    )))
    .await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();

    const BYTES: usize = 20_000_000;
    let response = server
        .request(&close_request(&format!("/early-big?bytes={BYTES}&ms=300")))
        .await;
    let (head, body) = split_response(&response);
    assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert_eq!(body.len(), BYTES);
    let pattern = b"0123456789abcdef";
    assert!(
        body.iter()
            .enumerate()
            .all(|(index, byte)| *byte == pattern[index % 16])
    );
    let state = server.request(&close_request("/state")).await;
    // /early-big 1 + 1000 for its finished cleanup, /state 1.
    assert_eq!(json_number(split_response(&state).1, "request"), 1002);
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    server.stop().await;
}

/// The worker environment is how a worker script is told which application it
/// serves, so the map has to arrive in the child process rather than merely
/// parse. A pool that silently drops it would serve nothing at all.
#[tokio::test]
#[ignore = "requires php/8.5/php.exe"]
async fn configured_environment_reaches_the_worker_process() {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/env_worker.php");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_TEST_APP", "pms"),
            ("HAMSTER_TEST_MODE", "targeted"),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;

    for (name, expected) in [
        ("HAMSTER_TEST_APP", "pms"),
        ("HAMSTER_TEST_MODE", "targeted"),
        ("HAMSTER_TEST_ABSENT", "<unset>"),
    ] {
        let response = server
            .request(&close_request(&format!("/env?name={name}")))
            .await;
        let (_, body) = split_response(&response);
        assert_eq!(
            std::str::from_utf8(body).unwrap(),
            expected,
            "worker reported the wrong value for {name}"
        );
    }

    server.stop().await;
}

/// A replacement generation is a fresh process, so it has to be given the same
/// environment. Without this a pool degrades after the first crash into workers
/// that no longer know what to serve.
#[tokio::test]
#[ignore = "requires php/8.5/php.exe"]
async fn replacement_generation_receives_the_configured_environment() {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/env_worker.php");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[("HAMSTER_TEST_APP", "pms")],
    ));
    let server = TestServer::start_runtime(runtime).await;
    // Hold the runtime separately: `stop` consumes the server, and the pool is
    // inspected while the server is still serving.
    let runtime = Arc::clone(&server.runtime);
    let pool = runtime.php_worker().unwrap();
    let original = pool.snapshot().workers[0].pid;

    let _ = server.request(&close_request("/crash")).await;

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = pool.snapshot();
        if snapshot.live_workers == 1 && snapshot.workers[0].pid != original {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "replacement generation never became ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let response = server
        .request(&close_request("/env?name=HAMSTER_TEST_APP"))
        .await;
    let (_, body) = split_response(&response);
    assert_eq!(
        std::str::from_utf8(body).unwrap(),
        "pms",
        "replacement generation lost its environment"
    );

    server.stop().await;
}

// --- Execution timeout policy -------------------------------------------
//
// These pin the distinction the policy exists for: an application that runs
// past its deadline must not be charged to the slot's infrastructure failure
// history, while a slot that genuinely cannot run still walks the backoff
// ladder. The full fault-injection evidence that motivated them is in
// `benchmarks/results/worker_request_timeout_investigation_20260917.md`; only
// the minimum needed to detect a regression is kept here.

fn php_runtime_with_request_timeout(
    workers: usize,
    request_timeout: u64,
    script: &Path,
) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = {workers}\nqueue_capacity = 8\nrequest_timeout = {request_timeout}\n",
        toml_literal(&executable),
        toml_literal(script)
    );
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP request-timeout config should compile")
}

async fn timeout_policy_server(workers: usize, request_timeout: u64) -> TestServer {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    TestServer::start_runtime(Arc::new(php_runtime_with_request_timeout(
        workers,
        request_timeout,
        &script,
    )))
    .await
}

/// The configured deadline is the one that applies, and the worker is still
/// killed and replaced when it expires.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn a_configured_request_timeout_replaces_the_worker_that_exceeded_it() {
    let server = timeout_policy_server(1, 1).await;
    let pool = server.runtime.php_worker().unwrap();
    let before = pool.snapshot().workers[0].clone();

    let started = Instant::now();
    let response = server.request(&close_request("/delay?ms=4000")).await;
    let elapsed = started.elapsed();

    let (head, body) = split_response(&response);
    assert!(
        String::from_utf8_lossy(head).starts_with("HTTP/1.1 504 "),
        "an execution timeout answers 504: {}",
        String::from_utf8_lossy(head)
    );
    // The body keeps the specific timeout observable while 504 states the
    // cause without implying that replay would be safe.
    assert_eq!(body, b"PHP Worker Execution Timeout");
    // The one-second configuration must be what fired, not the five-second
    // default; four seconds of application sleep would otherwise have run.
    assert!(
        elapsed < Duration::from_secs(3),
        "the configured one-second deadline should fire, not the default: {elapsed:?}"
    );

    let after = wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].generation > before.generation && all_workers_live(snapshot)
    })
    .await;
    assert_ne!(
        after.workers[0].pid, before.pid,
        "the worker that timed out must be replaced"
    );
    server.stop().await;
}

/// The policy itself: repeated execution timeouts never move the slot onto the
/// infrastructure backoff ladder, and ordinary traffic keeps being served.
///
/// Against the pre-policy tree this slot reaches `consecutive_failures == 5`
/// and its replacements are delayed 100, 200, 400 and 800 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn execution_timeouts_never_enter_the_infrastructure_backoff_ladder() {
    let server = timeout_policy_server(1, 1).await;
    let pool = server.runtime.php_worker().unwrap();

    for round in 1..=5_u32 {
        wait_for_pool(pool, |snapshot| snapshot.ready_workers > 0).await;
        let response = server.request(&close_request("/delay?ms=4000")).await;
        let (_, body) = split_response(&response);
        assert_eq!(body, b"PHP Worker Execution Timeout", "round {round}");

        // The 504 is sent by the generation task before that generation exits,
        // and the supervisor records the timeout only when it joins the exit,
        // so a snapshot taken the moment the response arrives can precede it
        // (seen once in six parallel suite runs). Wait for the record, then
        // require that it counted this timeout exactly once. The pool total is
        // written before the slot counter but a snapshot reads it first, so a
        // snapshot taken between the two writes can show the slot's new count
        // with the old total (seen on CI, 2026-12-22): wait on both.
        let snapshot = wait_for_pool(pool, |snapshot| {
            snapshot.workers[0].execution_timeouts >= u64::from(round)
                && snapshot.total_execution_timeouts >= u64::from(round)
        })
        .await;
        assert_eq!(
            snapshot.workers[0].consecutive_failures, 0,
            "an execution timeout is not an infrastructure failure (round {round})"
        );
        assert_eq!(
            snapshot.workers[0].execution_timeouts,
            u64::from(round),
            "every execution timeout stays observable (round {round})"
        );
        assert_eq!(snapshot.total_execution_timeouts, u64::from(round));
    }

    // Five timeouts would have been failure 5 on the old ladder, which is an
    // 800 ms replacement delay. The pool must instead be immediately usable.
    wait_for_pool(pool, all_workers_live).await;
    let response = server.request(&close_request("/json")).await;
    assert!(
        String::from_utf8_lossy(split_response(&response).0).starts_with("HTTP/1.1 200 "),
        "ordinary traffic must be unaffected by execution timeouts"
    );
    assert_eq!(pool.snapshot().workers[0].consecutive_failures, 0);
    server.stop().await;
}

/// A worker that ended during a request is replaced within the fourth step of
/// the ladder, and a request that finds no worker meanwhile waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn a_worker_that_ended_during_a_request_is_back_at_once() {
    let server = TestServer::start_with(1, 8).await;
    let pool = server.runtime.php_worker().unwrap();
    for round in 0..15 {
        let crashed = server.request(&close_request("/crash")).await;
        assert!(crashed.starts_with(b"HTTP/1.1 502 "), "round {round}");
        let asked = Instant::now();
        let response = server.request(&close_request("/hello")).await;
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "round {round}: {}",
            String::from_utf8_lossy(&response[..response.len().min(60)])
        );
        assert!(
            asked.elapsed() < Duration::from_secs(4),
            "round {round}: waited {:?}",
            asked.elapsed()
        );
    }
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.total_respawns, 15);
    assert!(snapshot.workers[0].consecutive_failures <= 4);
    server.stop().await;
}

/// The other half of the policy: a slot that genuinely cannot run is still
/// charged, so separating the timeout did not disarm the ladder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn an_infrastructure_failure_still_counts_against_the_slot() {
    let server = timeout_policy_server(1, 1).await;
    let pool = server.runtime.php_worker().unwrap();

    // `/crash` exits mid-transaction, which is a possibly-started worker
    // failure rather than an application deadline.
    let response = server.request(&close_request("/crash?ms=0")).await;
    assert!(
        String::from_utf8_lossy(split_response(&response).0).starts_with("HTTP/1.1 502 "),
        "a crashed worker still answers 502"
    );
    let snapshot = wait_for_pool(pool, |snapshot| {
        snapshot.workers[0].consecutive_failures > 0
    })
    .await;
    assert_eq!(
        snapshot.workers[0].execution_timeouts, 0,
        "a crash is not an execution timeout"
    );
    server.stop().await;
}

/// An execution timeout is possibly-started, so its job is never dispatched
/// again. This is the at-most-once invariant, restated for the new class.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn a_timed_out_request_is_never_executed_twice() {
    let server = timeout_policy_server(1, 1).await;
    let marker = marker_path("execution-timeout-once");
    let target = format!(
        "/delay?ms=4000&execution_marker={}&execution_id=timed-out",
        url_encode(&marker)
    );

    let response = server.request(&close_request(&target)).await;
    assert_eq!(split_response(&response).1, b"PHP Worker Execution Timeout");

    // Give any redispatch time to reach a replacement worker before counting.
    wait_for_pool(server.runtime.php_worker().unwrap(), all_workers_live).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        marker_lines(&marker),
        vec!["timed-out".to_owned()],
        "a possibly-started request must never run a second time"
    );
    let _ = std::fs::remove_file(&marker);
    server.stop().await;
}

// --- Pool health signal ---------------------------------------------------
//
// `ready_workers` counts idle workers, not healthy ones, so it reads zero on a
// perfectly healthy pool that is serving at full concurrency. `live_workers`
// is the health signal and the one `execute` gates its 503 on. These pin that
// distinction, because a degradation check built on the wrong counter would
// fire constantly under load.

/// The two counters measure different things, and only one of them is health.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn live_workers_is_the_health_signal_and_ready_workers_is_not() {
    let server = TestServer::start_with(2, 16).await;
    let pool = server.runtime.php_worker().unwrap();

    let idle = pool.snapshot();
    assert_eq!(idle.live_workers, 2, "a started pool has every worker live");
    assert_eq!(idle.ready_workers, 2, "and every worker idle");

    // Occupy one worker with a request that is slow but well inside the
    // deadline, so the pool stays completely healthy throughout.
    let address = server.address;
    let busy =
        tokio::spawn(async move { request_at(address, &close_request("/delay?ms=700")).await });
    let occupied = wait_for_pool(pool, |snapshot| snapshot.ready_workers < 2).await;
    assert_eq!(
        occupied.live_workers, 2,
        "a busy worker is still a live worker: {occupied:#?}"
    );
    assert!(
        occupied.ready_workers < occupied.live_workers,
        "ready_workers measures spare capacity, not health: {occupied:#?}"
    );

    let response = busy.await.expect("slow request task");
    assert!(
        String::from_utf8_lossy(split_response(&response).0).starts_with("HTTP/1.1 200 "),
        "the pool was healthy the whole time"
    );
    wait_for_pool(pool, |snapshot| snapshot.ready_workers == 2).await;
    server.stop().await;
}

/// Regression: dispatch takes the most recently idle worker first, so with
/// death found only on the next assignment, a killed worker at the back of
/// the stash stayed counted as live while light traffic went to the others.
/// The generation now watches its idle process and is replaced at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn an_idle_worker_that_dies_is_replaced_without_traffic() {
    let server = TestServer::start_with(2, 16).await;
    let pool = server.runtime.php_worker().unwrap();
    wait_for_pool(pool, |snapshot| snapshot.ready_workers == 2).await;

    let victim = pool.pids()[0];
    kill_process(victim).await;

    let deadline = Instant::now() + Duration::from_secs(10);
    while pool.snapshot().total_respawns == 0 || pool.snapshot().ready_workers < 2 {
        assert!(
            Instant::now() < deadline,
            "a dead idle worker was not replaced without traffic: {:#?}",
            pool.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!pool.pids().contains(&victim));
    server.stop().await;
}

/// `live_workers` tracks replacement, so it returns to target after a death.
///
/// The dip below target is deliberately not asserted: a replacement reaches
/// READY in about 35 ms, so observing the transient from outside is a race.
/// What matters for a health signal is that it is not stale afterwards, which
/// is what this pins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires php/8.5/php.exe"]
async fn live_workers_returns_to_target_after_a_worker_is_killed() {
    let server = TestServer::start_with(2, 16).await;
    let pool = server.runtime.php_worker().unwrap();
    assert_eq!(pool.snapshot().live_workers, 2);

    let victim = pool.pids()[0];
    kill_process(victim).await;

    // An idle worker's death is noticed by its generation as it happens (see
    // `an_idle_worker_that_dies_is_replaced_without_traffic`); the requests
    // below only keep this test independent of that.
    let mut attempts = 0_u32;
    while pool.snapshot().total_respawns == 0 && attempts < 40 {
        let _ = server.request(&close_request("/json")).await;
        attempts += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        pool.snapshot().total_respawns > 0,
        "the pool must notice a killed worker once traffic reaches it"
    );

    let recovered = wait_for_pool(pool, |snapshot| {
        snapshot.live_workers == snapshot.target_workers && all_workers_live(snapshot)
    })
    .await;
    assert_eq!(
        recovered.live_workers, 2,
        "the health signal must follow the replacement, not go stale: {recovered:#?}"
    );
    assert!(!pool.pids().contains(&victim), "the dead PID is gone");
    server.stop().await;
}

/// Writes a self-signed certificate for `localhost` and returns its PEM
/// paths, DER, and the directory to remove.
fn localhost_certificate(tag: &str) -> (PathBuf, PathBuf, Vec<u8>, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "hamster-wheel-php-tls-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create certificate directory");
    let generated =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("certificate");
    let cert = dir.join("localhost.crt");
    let key = dir.join("localhost.key");
    std::fs::write(&cert, generated.cert.pem()).expect("write certificate");
    std::fs::write(&key, generated.signing_key.serialize_pem()).expect("write key");
    (cert, key, generated.cert.der().to_vec(), dir)
}

async fn https_request(
    address: SocketAddr,
    trusted: &[u8],
    request: &[u8],
) -> (Vec<u8>, SocketAddr) {
    use tokio_rustls::{
        TlsConnector,
        rustls::{
            ClientConfig, RootCertStore,
            pki_types::{CertificateDer, ServerName},
        },
    };
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(trusted.to_vec()))
        .expect("trust the test certificate");
    let config = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("client versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    let stream = TcpStream::connect(address)
        .await
        .expect("client should connect");
    let client = stream.local_addr().expect("client address");
    let mut stream = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), stream)
        .await
        .expect("a verifying client completes the handshake");
    stream
        .write_all(request)
        .await
        .expect("request should be written");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("response should end with close_notify");
    (response, client)
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn protocol_v3_carries_the_listener_scheme_not_a_forwarding_header() {
    let (cert, key, der, dir) = localhost_certificate("scheme");
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    // Configuration is the path under test: the certificate is loaded and
    // checked while the config compiles, before any worker or socket exists.
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[server.tls]\nlisten = \"127.0.0.1:8443\"\nhandshake_timeout = 5\n\n[[server.tls.certificates]]\ncert = {}\nkey = {}\nnames = [\"localhost\"]\ndefault = true\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\n",
        toml_literal(&cert),
        toml_literal(&key),
        toml_literal(&executable),
        toml_literal(&script),
    );
    let runtime = Arc::new(
        config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
            .expect("TLS PHP config should compile"),
    );
    let tls = Arc::clone(runtime.tls().expect("the TLS listener was compiled"));
    runtime
        .start_workers()
        .await
        .expect("PHP worker should reach READY");
    let clear_socket = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind cleartext");
    let tls_socket = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind TLS");
    let clear_address = clear_socket.local_addr().unwrap();
    let tls_address = tls_socket.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(server::serve_listeners(
        vec![
            server::Listener::cleartext(clear_socket),
            server::Listener::tls(tls_socket, tls),
        ],
        server::Serving::Fixed(runtime.router_arc(), runtime.http_limits()),
        None,
        None,
        async {
            let _ = shutdown_rx.await;
        },
    ));

    let (secure, client) = https_request(
        tls_address,
        &der,
        b"GET /metadata HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-Proto: http\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (head, body) = split_response(&secure);
    assert!(
        head.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "{}",
        String::from_utf8_lossy(&secure)
    );
    assert_json_string(body, "scheme", "https");
    assert_json_string(body, "peer_addr", "127.0.0.1");
    assert_eq!(json_number(body, "peer_port"), client.port() as u64);
    assert_eq!(json_number(body, "local_port"), tls_address.port() as u64);
    let pid = json_number(body, "pid");

    // Same W1 process, cleartext listener: the scheme is replaced, not kept.
    let clear = request_at(
        clear_address,
        b"GET /metadata HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (_, clear_body) = split_response(&clear);
    assert_json_string(clear_body, "scheme", "http");
    assert_eq!(
        json_number(clear_body, "local_port"),
        clear_address.port() as u64
    );
    assert_eq!(json_number(clear_body, "pid"), pid);

    shutdown_tx
        .send(())
        .expect("server should still be running");
    task.await
        .expect("server task should finish")
        .expect("server should stop cleanly");
    runtime
        .shutdown_workers()
        .await
        .expect("PHP worker should stop cleanly");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
#[ignore = "requires a freshly prepared Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn laravel_sees_https_from_the_tls_listener_and_not_from_a_forged_header() {
    use tokio_rustls::{
        TlsConnector,
        rustls::{
            ClientConfig, RootCertStore,
            pki_types::{CertificateDer, ServerName},
        },
    };

    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app_path = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the prepared scratch PMS"),
    );
    let app = app_path.to_string_lossy().replace('\\', "/");
    let php_ini = std::env::var("HAMSTER_LARAVEL_TEST_PHP_INI")
        .unwrap_or_else(|_| format!("{app}/php.ini"))
        .replace('\\', "/");
    let (cert, key, der, dir) = localhost_certificate("laravel");
    let executable = root.join(PHP_RELATIVE_PATH);
    let mut source = format!(
        "[server]\n\n[server.tls]\nlisten = \"127.0.0.1:8443\"\n\n[[server.tls.certificates]]\ncert = {}\nkey = {}\nnames = [\"localhost\"]\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\n\n[hosts.locations.php.env]\n",
        toml_literal(&cert),
        toml_literal(&key),
        toml_literal(&executable),
        toml_literal(&script),
    );
    for (name, value) in [
        ("HAMSTER_LARAVEL_PATH", app.as_str()),
        ("PHPRC", php_ini.as_str()),
        ("APP_ENV", "production"),
        ("APP_DEBUG", "false"),
        ("PERF_MONITOR_ENABLED", "false"),
        ("HAMSTER_PMS_PROBE", "1"),
    ] {
        source.push_str(&format!("{name} = {value:?}\n"));
    }
    // TLS only: no cleartext listener is configured at all.
    let runtime = Arc::new(
        config::compile_str(&source, &root).expect("TLS-only Laravel config should compile"),
    );
    assert!(runtime.listen_address().is_none());
    let tls = Arc::clone(runtime.tls().expect("TLS listener"));
    runtime
        .start_workers()
        .await
        .expect("Laravel worker should reach READY");
    let socket = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind TLS");
    let address = socket.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(server::serve_listeners(
        vec![server::Listener::tls(socket, tls)],
        server::Serving::Fixed(runtime.router_arc(), runtime.http_limits()),
        None,
        None,
        async {
            let _ = shutdown_rx.await;
        },
    ));

    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(der))
        .expect("trust certificate");
    let connector = TlsConnector::from(Arc::new(
        ClientConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("client versions")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ));
    // From 127.0.0.2, which the probe's Symfony policy does not trust, so a
    // forged forwarding scheme must not override the connection's https.
    let probe = |source_ip: Ipv4Addr, request: &'static [u8]| {
        let connector = connector.clone();
        async move {
            let socket = TcpSocket::new_v4().unwrap();
            socket
                .bind(SocketAddr::new(IpAddr::V4(source_ip), 0))
                .expect("bind source address");
            let stream = socket.connect(address).await.expect("connect");
            let client = stream.local_addr().unwrap();
            let mut stream = connector
                .connect(ServerName::try_from("localhost").unwrap(), stream)
                .await
                .expect("verified handshake");
            stream.write_all(request).await.expect("request");
            let mut response = Vec::new();
            stream
                .read_to_end(&mut response)
                .await
                .expect("response ends with close_notify");
            (response, client)
        }
    };
    let (response, client) = probe(
        Ipv4Addr::new(127, 0, 0, 2),
        b"GET /__hamster/metadata HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-Proto: http\r\nX-Forwarded-Port: 80\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (head, body) = split_response(&response);
    assert!(
        head.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "PMS metadata probe failed: {}",
        String::from_utf8_lossy(&response)
    );
    assert_json_string(body, "request_scheme", "https");
    assert_json_string(body, "https", "on");
    assert_json_string(body, "scheme", "https");
    assert_json_string(body, "remote_addr", "127.0.0.2");
    assert_json_string(body, "remote_port", &client.port().to_string());
    assert_json_string(body, "server_port", &address.port().to_string());
    assert_json_string(body, "client_ip", "127.0.0.2");
    assert_json_string(body, "host", "localhost");
    // Symfony takes the port from Host; a Host without one means the
    // scheme's default, so https here must mean 443 (cleartext would be 80).
    assert_eq!(json_number(body, "port"), 443);

    shutdown_tx
        .send(())
        .expect("server should still be running");
    task.await
        .expect("server task should finish")
        .expect("server should stop cleanly");
    runtime
        .shutdown_workers()
        .await
        .expect("Laravel worker should stop cleanly");
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(target_os = "linux")]
fn prefork_runtime(workers: usize, script: &str, options: &str) -> config::RuntimeConfig {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/php-worker")
        .join(script);
    php_runtime_with_env_options(
        workers,
        &script,
        &[],
        false,
        &format!("prefork = true\n{options}"),
    )
}

/// Whether a process exists and has not exited. A worker whose parent died
/// is reparented, and may stay a zombie where nothing reaps it.
#[cfg(target_os = "linux")]
fn process_alive(pid: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .and_then(|(_, rest)| rest.chars().next())
            .is_some_and(|state| state != 'Z' && state != 'X')
    })
}

#[cfg(target_os = "linux")]
async fn state_of(address: SocketAddr, path: &str) -> (u64, u64, u64, u64, u64) {
    let response = request_at(address, &close_request(path)).await;
    let (headers, body) = split_response(&response);
    assert!(
        headers.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "{}",
        String::from_utf8_lossy(&response)
    );
    (
        json_number(body, "pid"),
        json_number(body, "boot_pid"),
        json_number(body, "parent"),
        json_number(body, "bootstrap"),
        json_number(body, "random"),
    )
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php with pcntl"]
async fn prefork_workers_are_forked_from_one_booted_parent_and_stop_with_it() {
    let server = TestServer::start_runtime(Arc::new(prefork_runtime(3, "worker.php", ""))).await;
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let address = server.address;
        tasks.push(tokio::spawn(async move {
            state_of(address, "/state-delay?ms=100").await
        }));
    }
    let mut pids = HashSet::new();
    let mut boot_pids = HashSet::new();
    let mut randoms = HashSet::new();
    for task in tasks {
        let (pid, boot_pid, parent, bootstrap, random) = task.await.unwrap();
        assert_eq!(
            bootstrap, 1,
            "a forked worker must not boot the application again"
        );
        assert_ne!(
            pid, boot_pid,
            "requests must reach forked workers, not the parent"
        );
        assert_eq!(
            parent, boot_pid,
            "every worker is a child of the booted parent"
        );
        pids.insert(pid);
        boot_pids.insert(boot_pid);
        randoms.insert(random);
    }
    assert_eq!(pids.len(), 3);
    assert_eq!(
        boot_pids.len(),
        1,
        "one parent boots the application for the pool"
    );
    assert_eq!(
        randoms.len(),
        3,
        "forked workers must not share a random sequence"
    );
    let pool_pids = server
        .runtime
        .php_worker()
        .unwrap()
        .pids()
        .into_iter()
        .map(u64::from)
        .collect::<HashSet<_>>();
    assert_eq!(pool_pids, pids);
    let parent = *boot_pids.iter().next().unwrap();
    assert!(process_alive(parent));

    server.stop().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while (process_alive(parent) || pids.iter().any(|pid| process_alive(*pid)))
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_alive(parent),
        "the prefork parent must stop with the pool"
    );
    for pid in pids {
        assert!(
            !process_alive(pid),
            "forked worker {pid} must stop with the pool"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php with pcntl"]
async fn a_forked_worker_past_its_deadline_is_killed_and_forked_again() {
    let server = TestServer::start_runtime(Arc::new(prefork_runtime(
        1,
        "worker.php",
        "request_timeout = 1\n",
    )))
    .await;
    let (first, boot_pid, _, _, _) = state_of(server.address, "/state").await;

    let response = server.request(&close_request("/delay?ms=3000")).await;
    assert!(
        response.starts_with(b"HTTP/1.1 504 "),
        "{}",
        String::from_utf8_lossy(&response)
    );
    let pool = server.runtime.php_worker().unwrap();
    wait_for_pool(pool, |snapshot| {
        snapshot.live_workers == 1
            && snapshot.workers[0]
                .pid
                .is_some_and(|pid| u64::from(pid) != first)
    })
    .await;
    let (second, second_boot, parent, bootstrap, _) = state_of(server.address, "/state").await;
    assert_ne!(second, first);
    assert_eq!(
        second_boot, boot_pid,
        "the replacement is forked from the same parent"
    );
    assert_eq!(parent, boot_pid);
    assert_eq!(bootstrap, 1);
    assert!(!process_alive(first), "the timed-out worker must be killed");
    server.stop().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php with pcntl"]
async fn a_prefork_parent_that_died_is_started_again_for_the_next_worker() {
    // Two workers: the one that lives on keeps the dead parent's standard
    // error open, which must not hold up the new parent.
    let server = TestServer::start_runtime(Arc::new(prefork_runtime(2, "worker.php", ""))).await;
    let (first, old_parent, _, _, _) = state_of(server.address, "/state").await;

    let killed = std::process::Command::new("kill")
        .args(["-KILL", &old_parent.to_string()])
        .status()
        .expect("kill");
    assert!(killed.success());
    // The worker forked before the parent died keeps serving.
    let (still, _, _, _, _) = state_of(server.address, "/state").await;
    assert_eq!(still, first);

    let crashed = server.request(&close_request("/crash")).await;
    assert!(
        crashed.starts_with(b"HTTP/1.1 502 "),
        "{}",
        String::from_utf8_lossy(&crashed)
    );
    let pool = server.runtime.php_worker().unwrap();
    wait_for_pool(pool, |snapshot| {
        snapshot.live_workers == 2
            && snapshot
                .workers
                .iter()
                .all(|worker| worker.pid.is_some_and(|pid| u64::from(pid) != first))
    })
    .await;
    // The replacement was idle last, so it is the first to be asked.
    let (replacement, new_parent, parent, bootstrap, _) = state_of(server.address, "/state").await;
    assert_ne!(replacement, first);
    assert_ne!(new_parent, old_parent, "a new parent boots the application");
    assert_eq!(parent, new_parent);
    assert_eq!(bootstrap, 1);
    server.stop().await;
    assert!(!process_alive(new_parent));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php"]
async fn a_script_that_cannot_fork_its_workers_fails_the_pool_at_start() {
    let runtime = prefork_runtime(2, "env_worker.php", "");
    let error = tokio::time::timeout(Duration::from_secs(10), runtime.start_workers())
        .await
        .expect("a failed prefork start must be bounded")
        .expect_err("a script that answers READY cannot run as a prefork parent");
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("hamster_ready()"), "{diagnostic}");
    assert!(runtime.php_worker().unwrap().pids().is_empty());
}

fn php_runtime_with_body_limit(max_request_body: usize, script: &Path) -> config::RuntimeConfig {
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    assert!(
        executable.is_file(),
        "PHP integration test requires repository {PHP_RELATIVE_PATH}"
    );
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\nbody_read_timeout = 10\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nmax_request_body = {max_request_body}\n",
        toml_literal(&executable),
        toml_literal(script)
    );
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP body limit config should compile")
}

/// `php.max_request_body` moves the 413 boundary both ways: a raised limit
/// carries bodies the fixed 1 MiB refused, a lowered one refuses what 1 MiB
/// allowed, and the worker never sees a refused body.
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn the_configured_body_limit_sets_where_413_starts() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    // Refused bodies are declared and never sent, the way curl waits for
    // 100-continue on a large upload, so the 413 is read rather than reset.
    let declared_only = |length: usize| {
        format!(
            "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    };

    let raised = 4 * 1024 * 1024;
    let server =
        TestServer::start_runtime(Arc::new(php_runtime_with_body_limit(raised, &script))).await;
    let body: Vec<u8> = (0..raised).map(|index| (index % 251) as u8).collect();
    let accepted = request_at(server.address, &post_request("/echo", &body)).await;
    assert!(
        accepted.starts_with(b"HTTP/1.1 201 "),
        "a body at the raised limit should reach PHP, got {:?}",
        String::from_utf8_lossy(&accepted[..accepted.len().min(64)])
    );
    let (_, echoed) = split_response(&accepted);
    assert_eq!(
        echoed,
        &body[..],
        "the whole body crosses the protocol intact"
    );
    let refused = request_at(server.address, &declared_only(raised + 1)).await;
    assert!(
        refused.starts_with(b"HTTP/1.1 413 "),
        "one byte over the raised limit is 413, got {:?}",
        String::from_utf8_lossy(&refused[..refused.len().min(64)])
    );
    server.stop().await;

    let lowered = 2048;
    let server =
        TestServer::start_runtime(Arc::new(php_runtime_with_body_limit(lowered, &script))).await;
    let accepted = request_at(server.address, &post_request("/echo", &[b'a'; 2048])).await;
    assert!(
        accepted.starts_with(b"HTTP/1.1 201 "),
        "a body at the lowered limit is served, got {:?}",
        String::from_utf8_lossy(&accepted[..accepted.len().min(64)])
    );
    let refused = request_at(server.address, &declared_only(lowered + 1)).await;
    assert!(
        refused.starts_with(b"HTTP/1.1 413 "),
        "one byte over the lowered limit is 413, got {:?}",
        String::from_utf8_lossy(&refused[..refused.len().min(64)])
    );
    server.stop().await;
}

fn worker_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php")
}

async fn max_worker_memory_recycles_after_growth(options: &str) {
    let runtime = Arc::new(php_runtime_with_env_options(
        1,
        &worker_fixture(),
        &[],
        false,
        &format!("max_worker_memory = 67108864\n{options}"),
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    assert_eq!(pool.max_worker_memory(), Some(64 * 1024 * 1024));
    let initial = pool.snapshot().workers[0].generation;

    // A worker under the limit keeps serving in the same generation.
    for _ in 0..3 {
        assert!(
            server
                .request(&close_request("/hello"))
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
    }
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(pool.snapshot().workers[0].generation, initial);

    // Retaining 96 MiB in a global puts resident memory past 64 MiB; the
    // response still completes, and the generation is replaced after it.
    let retained = server
        .request(&close_request("/retain?bytes=100663296"))
        .await;
    assert!(retained.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let recycled = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial
    })
    .await;
    assert_eq!(recycled.workers[0].generation, initial + 1);
    assert_eq!(
        recycled.workers[0].spawn_reason,
        WorkerSpawnReason::MaxMemory
    );
    assert_eq!(recycled.workers[0].consecutive_failures, 0);
    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn max_worker_memory_recycles_a_worker_past_the_limit() {
    max_worker_memory_recycles_after_growth("").await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn max_worker_memory_recycles_a_forked_worker_past_the_limit() {
    max_worker_memory_recycles_after_growth("prefork = true\n").await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn max_idle_time_recycles_only_a_worker_that_served_and_went_quiet() {
    let runtime = Arc::new(php_runtime_with_env_options(
        1,
        &worker_fixture(),
        &[],
        false,
        "max_idle_time = 1\n",
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    assert_eq!(pool.max_idle_time(), Some(Duration::from_secs(1)));
    let initial = pool.snapshot().workers[0].generation;

    // A worker that has never served is not replaced for idling: a fresh
    // generation would only be as cold as the one it replaces.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(pool.snapshot().workers[0].generation, initial);

    assert!(
        server
            .request(&close_request("/hello"))
            .await
            .starts_with(b"HTTP/1.1 200 OK\r\n")
    );
    let recycled = wait_for_pool(pool, |snapshot| {
        snapshot.ready_workers == 1 && snapshot.workers[0].generation > initial
    })
    .await;
    assert_eq!(recycled.workers[0].generation, initial + 1);
    assert_eq!(recycled.workers[0].spawn_reason, WorkerSpawnReason::MaxIdle);

    // Its replacement has served nothing, so it stays.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(pool.snapshot().workers[0].generation, initial + 1);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn max_idle_time_keeps_a_busy_worker() {
    let runtime = Arc::new(php_runtime_with_env_options(
        1,
        &worker_fixture(),
        &[],
        false,
        "max_idle_time = 2\n",
    ));
    let server = TestServer::start_runtime(runtime).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot().workers[0].generation;

    // A request every 300 ms for three seconds: the worker is never idle for
    // two, so it is never replaced although it outlives the idle limit.
    for _ in 0..10 {
        assert!(
            server
                .request(&close_request("/hello"))
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(pool.snapshot().workers[0].generation, initial);
    server.stop().await;
}

fn response_text(response: &[u8]) -> String {
    String::from_utf8_lossy(response).into_owned()
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn sendfile_root_serves_the_file_a_response_names() {
    let directory = marker_path("sendfile");
    std::fs::create_dir_all(directory.join("files")).unwrap();
    std::fs::write(directory.join("files/report.txt"), "file from disk").unwrap();
    std::fs::write(directory.join("outside.txt"), "outside").unwrap();
    let files = directory.join("files");
    let runtime = Arc::new(php_runtime_with_env_options(
        1,
        &worker_fixture(),
        &[],
        false,
        &format!("sendfile_root = {}\n", toml_literal(&files)),
    ));
    let server = TestServer::start_runtime(runtime).await;

    // A forged X-Sendfile-Type from the client is replaced, so the
    // application sees what Hamster supports, not what the client claims.
    let response = response_text(
        &server
            .request(
                b"GET /sendfile?path=report.txt HTTP/1.1\r\nHost: localhost\r\nX-Sendfile-Type: X-Accel-Redirect\r\nConnection: close\r\n\r\n",
            )
            .await,
    );
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.ends_with("\r\n\r\nfile from disk"), "{response}");
    let lower = response.to_ascii_lowercase();
    assert!(
        lower.contains("\r\nx-sendfile-type-seen: x-sendfile\r\n"),
        "{response}"
    );
    assert!(
        lower.contains("\r\ncontent-disposition: attachment"),
        "{response}"
    );
    assert!(lower.contains("\r\ncontent-length: 14\r\n"), "{response}");
    assert!(lower.contains("\r\netag: "), "{response}");
    assert!(!lower.contains("\r\nx-sendfile:"), "{response}");

    // An absolute value beneath the root is accepted; a range is honoured.
    let absolute = url_encode(&files.canonicalize().unwrap().join("report.txt"));
    let response = response_text(
        &server
            .request(
                format!(
                    "GET /sendfile?path={absolute} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await,
    );
    assert!(
        response.starts_with("HTTP/1.1 206 Partial Content\r\n"),
        "{response}"
    );
    assert!(response.ends_with("\r\n\r\nfile"), "{response}");

    // Nothing outside the root, however it is spelled.
    let outside = url_encode(&directory.join("outside.txt"));
    for path in ["..%2Foutside.txt".to_owned(), outside] {
        let response = response_text(
            &server
                .request(&close_request(&format!("/sendfile?path={path}")))
                .await,
        );
        assert!(
            response.starts_with("HTTP/1.1 500 ") || response.starts_with("HTTP/1.1 404 "),
            "{path}: {response}"
        );
        assert!(!response.contains("outside"), "{path}: {response}");
    }
    let response = response_text(
        &server
            .request(&close_request("/sendfile?path=missing.txt"))
            .await,
    );
    assert!(
        response.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{response}"
    );

    // Any status but 200 keeps the application's body, without the header.
    let response = response_text(
        &server
            .request(&close_request("/sendfile?path=report.txt&status=403"))
            .await,
    );
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "{response}"
    );
    assert!(response.ends_with("\r\n\r\nbody from PHP"), "{response}");
    assert!(!response.to_ascii_lowercase().contains("\r\nx-sendfile:"));

    server.stop().await;
    let _ = std::fs::remove_dir_all(directory);
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn without_sendfile_root_the_header_passes_through() {
    let server = TestServer::start().await;
    let response = response_text(
        &server
            .request(
                b"GET /sendfile?path=report.txt HTTP/1.1\r\nHost: localhost\r\nX-Sendfile-Type: X-Sendfile\r\nConnection: close\r\n\r\n",
            )
            .await,
    );
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.ends_with("\r\n\r\nbody from PHP"), "{response}");
    let lower = response.to_ascii_lowercase();
    assert!(
        lower.contains("\r\nx-sendfile: report.txt\r\n"),
        "{response}"
    );
    // Unchanged from before the key existed: what the client sent.
    assert!(
        lower.contains("\r\nx-sendfile-type-seen: x-sendfile\r\n"),
        "{response}"
    );
    server.stop().await;
}

fn php_stream_runtime(request_timeout: u64, extra: &str) -> config::RuntimeConfig {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n{extra}\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nqueue_capacity = 8\nrequest_timeout = {request_timeout}\n",
        toml_literal(&executable),
        toml_literal(&script)
    );
    config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
        .expect("PHP stream config should compile")
}

/// Reads from `stream` until `needle` has arrived, returning all bytes read.
async fn read_until(stream: &mut TcpStream, received: &mut Vec<u8>, needle: &[u8]) {
    while !received
        .windows(needle.len())
        .any(|window| window == needle)
    {
        let mut chunk = [0_u8; 4096];
        let count = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("stream data should arrive")
            .expect("read stream");
        assert_ne!(
            count,
            0,
            "connection closed before {:?}: {}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(received)
        );
        received.extend_from_slice(&chunk[..count]);
    }
}

/// A streamed response (SSE) reaches the client piece by piece as the worker
/// writes it, chunked and without Content-Length, and ends cleanly; the same
/// worker then serves the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_streamed_response_reaches_the_client_as_it_is_written() {
    let server = TestServer::start_runtime(Arc::new(php_stream_runtime(5, ""))).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();

    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let started = Instant::now();
    stream
        .write_all(&close_request("/sse?chunks=3&ms=400"))
        .await
        .unwrap();
    let mut received = Vec::new();
    read_until(&mut stream, &mut received, b"data: event 0\n\n").await;
    let first = started.elapsed();
    let (head, _) = split_response(&received);
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200 ok\r\n"), "{head}");
    assert!(
        head.contains("content-type: text/event-stream\r\n"),
        "{head}"
    );
    assert!(head.contains("transfer-encoding: chunked\r\n"), "{head}");
    assert!(!head.contains("content-length"), "{head}");
    assert!(
        first < Duration::from_millis(350),
        "the first event must not wait for the rest: {first:?}"
    );
    read_until(&mut stream, &mut received, b"data: event 2\n\n").await;
    // Two pauses of 400 ms, each up to one Windows timer tick shorter.
    assert!(started.elapsed() >= Duration::from_millis(750));
    // The chunked body ends with its last-chunk marker, then the connection closes.
    read_until(&mut stream, &mut received, b"\r\n0\r\n\r\n").await;
    let (_, body) = split_response(&received);
    let body = String::from_utf8_lossy(body);
    assert!(body.contains(": open\n\n"), "{body}");

    let state = server.request(&close_request("/state")).await;
    assert_eq!(json_number(split_response(&state).1, "request"), 2);
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    server.stop().await;
}

/// A large stream piece is split across frames and arrives whole, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_streamed_piece_larger_than_a_frame_arrives_whole() {
    let server = TestServer::start_runtime(Arc::new(php_stream_runtime(30, ""))).await;
    let response = server
        .request(b"GET /stream?chunks=2&bytes=9000000 HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await;
    let (head, body) = split_response(&response);
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    assert!(head.starts_with("http/1.0 200 ok\r\n"), "{head}");
    // HTTP/1.0 has no chunked coding: the body runs to the close.
    assert!(!head.contains("transfer-encoding"), "{head}");
    assert_eq!(body.len(), 18_000_000);
    let pattern = b"0123456789abcdef";
    assert!(
        body[..9_000_000]
            .iter()
            .chain(&body[9_000_000..])
            .enumerate()
            .all(|(index, byte)| *byte == pattern[(index % 9_000_000) % 16])
    );
    server.stop().await;
}

/// A client that leaves a stream is reported to the worker, which stops
/// early; the worker is kept and serves the next request.
///
/// On Windows a pipe cannot be polled, so the worker never learns that its
/// client left (doc/PHP_WORKER.md, "Cancellation"): there the stream is short
/// enough to end by itself, Hamster drops the rest, and the test checks that
/// the worker stayed in step and wrote no cancel marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_client_that_leaves_a_stream_cancels_it_and_keeps_the_worker() {
    let server = TestServer::start_runtime(Arc::new(php_stream_runtime(5, ""))).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    let marker = std::env::temp_dir().join(format!(
        "hamster-stream-cancel-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&marker);
    // About 0.5 s on Windows, where the worker streams to the end; elsewhere
    // long enough that only a CANCEL can end it within the test.
    let chunks = if cfg!(windows) { 50 } else { 100_000 };

    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream
        .write_all(&close_request(&format!(
            "/stream?chunks={chunks}&ms=10&cancel_marker={}",
            marker.display()
        )))
        .await
        .unwrap();
    let mut received = Vec::new();
    read_until(&mut stream, &mut received, b"chunk 2\n").await;
    drop(stream);

    #[cfg(not(windows))]
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let note = loop {
            if let Ok(note) = std::fs::read_to_string(&marker)
                && !note.is_empty()
            {
                break note;
            }
            assert!(
                Instant::now() < deadline,
                "the worker should learn that its client left"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let _ = std::fs::remove_file(&marker);
        let at: u64 = note.trim_start_matches("cancelled at ").parse().unwrap();
        assert!(at < 1000, "{note}");
    }

    // On Windows this waits behind the rest of the stream, which Hamster
    // reads and drops; a worker out of step would fail it or be replaced.
    let state = server.request(&close_request("/state")).await;
    assert!(state.starts_with(b"HTTP/1.1 200 OK\r\n"));
    #[cfg(windows)]
    {
        let wrote_marker = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(
            !wrote_marker,
            "a Windows worker cannot poll its pipe, so it should not learn the client left"
        );
    }
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    assert_eq!(after.workers[0].pid, initial.workers[0].pid);
    server.stop().await;
}

/// A stream that goes quiet for longer than the request timeout is cut, not
/// ended as if complete, and its worker is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_stream_that_goes_quiet_is_cut_and_its_worker_replaced() {
    let server = TestServer::start_runtime(Arc::new(php_stream_runtime(1, ""))).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    let started = Instant::now();
    let response = server
        .request(&close_request(
            "/stream-stall?chunks=2&ms=300&stall_ms=5000",
        ))
        .await;
    let elapsed = started.elapsed();
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.contains("chunk 1\n"), "{text}");
    assert!(
        !text.ends_with("\r\n0\r\n\r\n"),
        "a cut stream must not look whole: {text}"
    );
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    wait_for_pool(pool, |snapshot| {
        snapshot.live_workers == 1 && snapshot.total_respawns > initial.total_respawns
    })
    .await;
    server.stop().await;
}

/// A worker that dies inside a stream cuts the client's body short and is
/// replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_worker_that_dies_inside_a_stream_cuts_it_short() {
    let server = TestServer::start_runtime(Arc::new(php_stream_runtime(5, ""))).await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    let response = server
        .request(&close_request("/stream-exit?chunks=3"))
        .await;
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.contains("chunk 0\n"), "{text}");
    assert!(!text.ends_with("\r\n0\r\n\r\n"), "{text}");
    wait_for_pool(pool, |snapshot| {
        snapshot.live_workers == 1 && snapshot.total_respawns > initial.total_respawns
    })
    .await;
    let small = server.request(&close_request("/stream?chunks=1")).await;
    assert!(String::from_utf8_lossy(&small).contains("chunk 0\n"));
    server.stop().await;
}

/// A compressed stream is flushed per piece, so compression does not hold an
/// event back until the stream ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_compressed_stream_still_arrives_piece_by_piece() {
    let server =
        TestServer::start_runtime(Arc::new(php_stream_runtime(5, "compress = [\"gzip\"]\n"))).await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream
        .write_all(
            b"GET /sse?chunks=2&ms=1500 HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let started = Instant::now();
    let mut received = Vec::new();
    read_until(&mut stream, &mut received, b"\r\n\r\n").await;
    let head = String::from_utf8_lossy(split_response(&received).0).to_ascii_lowercase();
    assert!(head.contains("content-encoding: gzip\r\n"), "{head}");
    // Wait for body bytes past the head before the second event is written.
    let head_length = split_response(&received).0.len();
    let mut body_bytes = received.len() - head_length;
    while body_bytes < 20 {
        let mut chunk = [0_u8; 4096];
        let count = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0);
        body_bytes += count;
    }
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "the first compressed event must be flushed at once: {:?}",
        started.elapsed()
    );
    drop(stream);
    server.stop().await;
}

/// The data of a chunked HTTP/1.1 body.
#[cfg(target_os = "linux")]
fn decode_chunked(mut body: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    loop {
        let line = body
            .windows(2)
            .position(|pair| pair == b"\r\n")
            .expect("chunk size line");
        let size = usize::from_str_radix(std::str::from_utf8(&body[..line]).unwrap().trim(), 16)
            .expect("chunk size");
        body = &body[line + 2..];
        if size == 0 {
            return data;
        }
        data.extend_from_slice(&body[..size]);
        assert_eq!(&body[size..size + 2], b"\r\n");
        body = &body[size + 2..];
    }
}

/// On Linux the payloads of frames of 32 KiB or more go through the worker's
/// bulk socket while smaller frames stay on its stdout pipe: streamed pieces
/// and bodies on both sides of that size, mixed with small frames, arrive
/// exactly and in order, and the worker is kept.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn large_frames_through_the_bulk_socket_arrive_exactly_and_in_order() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let server = TestServer::start_runtime(Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        false,
    )))
    .await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();

    let bulk = server.request(&close_request("/bulk")).await;
    assert_eq!(split_response(&bulk).1, b"yes");
    let pattern = b"0123456789abcdef";
    let expected =
        |bytes: usize| -> Vec<u8> { (0..bytes).map(|index| pattern[index % 16]).collect() };
    for (chunks, bytes) in [
        (3, 32_000),
        (5, 32_760),
        (4, 32_768),
        (3, 100_000),
        (2, 1_048_576),
    ] {
        let response = server
            .request(&close_request(&format!(
                "/stream?chunks={chunks}&bytes={bytes}"
            )))
            .await;
        let (head, body) = split_response(&response);
        let head = String::from_utf8_lossy(head).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200 ok\r\n"), "{head}");
        let body = if head.contains("transfer-encoding: chunked") {
            decode_chunked(body)
        } else {
            body.to_vec()
        };
        assert_eq!(body, expected(bytes).repeat(chunks), "{chunks} x {bytes}");
    }
    for bytes in [32_700, 32_768, 50_000, 3_000_000] {
        let response = server
            .request(&close_request(&format!("/big?bytes={bytes}")))
            .await;
        assert_eq!(split_response(&response).1, &expected(bytes)[..], "{bytes}");
        let small = server.request(&close_request("/")).await;
        assert!(split_response(&small).1.starts_with(b"Hello"));
    }
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    assert_eq!(after.workers[0].pid, initial.workers[0].pid);
    server.stop().await;
}

/// On Linux streamed chunks of 32 KiB or more go through the worker's
/// stream ring: a stream several times the ring's size, read by a client
/// that first stalls until the ring is full and the worker falls back to
/// the bulk socket, arrives exactly; so do others after it, and the worker
/// is kept.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn streams_through_the_ring_wrap_and_fall_back_without_losing_a_byte() {
    streams_through_the_ring(&[], None).await;
}

/// The same through the ring's file, as a worker without FFI writes it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn streams_through_the_ring_file_without_ffi_without_losing_a_byte() {
    streams_through_the_ring(&[("HAMSTER_RING_FFI", "0")], Some("file")).await;
}

/// Streams 12 MiB to a client that stalls, so the ring wraps and fills and
/// chunks fall back to the bulk socket, then streams of other sizes. With
/// `writes` set, the worker must write the ring that way ("file" or
/// "mapped"); otherwise either.
#[cfg(target_os = "linux")]
async fn streams_through_the_ring(env: &[(&str, &str)], writes: Option<&str>) {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let server = TestServer::start_runtime(Arc::new(php_runtime_with_env_and_early_response(
        1, &script, env, false,
    )))
    .await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();
    let ring = server.request(&close_request("/ring")).await;
    let way = String::from_utf8_lossy(split_response(&ring).1).into_owned();
    match writes {
        Some(expected) => assert_eq!(way, expected),
        None => assert!(way == "file" || way == "mapped", "ring: {way}"),
    }
    let pattern = b"0123456789abcdef";
    let piece = |bytes: usize| -> Vec<u8> { (0..bytes).map(|index| pattern[index % 16]).collect() };

    // 12 MiB in pieces of 1 MiB; the client reads nothing for a while.
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream
        .write_all(&close_request("/stream?chunks=12&bytes=1048576"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    let (head, body) = split_response(&received);
    assert!(String::from_utf8_lossy(head).starts_with("HTTP/1.1 200 OK\r\n"));
    assert_eq!(decode_chunked(body), piece(1_048_576).repeat(12));

    for (chunks, bytes) in [(40, 65_536), (3, 3_000_000), (7, 40_000)] {
        let response = server
            .request(&close_request(&format!(
                "/stream?chunks={chunks}&bytes={bytes}"
            )))
            .await;
        let (_, body) = split_response(&response);
        assert_eq!(
            decode_chunked(body),
            piece(bytes).repeat(chunks),
            "{chunks} x {bytes}"
        );
    }
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    assert_eq!(after.workers[0].pid, initial.workers[0].pid);
    server.stop().await;
}

/// On Linux a large body goes through the worker's shared body file
/// (RESPONSE_SHARED): every size around its bounds arrives exactly, before
/// cleanup too, and the worker is kept.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires repository php/8.5/php.exe"]
async fn bodies_through_the_shared_body_file_arrive_exactly() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
    let server = TestServer::start_runtime(Arc::new(php_runtime_with_env_and_early_response(
        1,
        &script,
        &[],
        true,
    )))
    .await;
    let pool = server.runtime.php_worker().unwrap();
    let initial = pool.snapshot();

    let shared = server.request(&close_request("/shared-body")).await;
    assert_eq!(split_response(&shared).1, b"yes");
    let pattern = b"0123456789abcdef";
    for (path, bytes) in [
        ("/big", 65_535),
        ("/big", 65_536),
        ("/big", 2_097_152),
        ("/big", 2_097_153),
        ("/big", 8_000_000),
        ("/big", 100_000),
        ("/early-big", 2_000_000),
        ("/big", 9_000_000),
        ("/big", 70_000),
    ] {
        let response = server
            .request(&close_request(&format!("{path}?bytes={bytes}")))
            .await;
        let (head, body) = split_response(&response);
        let head = String::from_utf8_lossy(head).to_ascii_lowercase();
        assert!(
            head.starts_with("http/1.1 200 ok\r\n"),
            "{path} {bytes}: {head}"
        );
        assert!(
            head.contains(&format!("content-length: {bytes}\r\n")),
            "{head}"
        );
        assert_eq!(body.len(), bytes, "{path} {bytes}");
        assert!(
            body.iter()
                .enumerate()
                .all(|(index, byte)| *byte == pattern[index % 16]),
            "{path} {bytes}: a stale or torn body"
        );
    }
    let after = pool.snapshot();
    assert_eq!(after.total_respawns, initial.total_respawns);
    assert_eq!(after.workers[0].pid, initial.workers[0].pid);
    server.stop().await;
}

/// Laravel's response()->stream() and response()->eventStream() reach the
/// client piece by piece through the Octane adapter's stream frames, and the
/// same worker serves the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a freshly prepared Octane-enabled scratch PMS with HamsterPmsProbeServiceProvider"]
async fn laravel_streamed_responses_reach_the_client_as_they_are_printed() {
    let _app_guard = LARAVEL_APP_TEST_LOCK.lock().await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("fixtures/php-worker/laravel_worker.php");
    let app = PathBuf::from(
        std::env::var_os("HAMSTER_LARAVEL_TEST_PATH")
            .expect("HAMSTER_LARAVEL_TEST_PATH must identify the Octane-enabled test app"),
    );
    let php_ini = std::env::var_os("HAMSTER_LARAVEL_TEST_PHP_INI")
        .map(PathBuf::from)
        .unwrap_or_else(|| app.join("php.ini"));
    let app = app.to_string_lossy().replace('\\', "/");
    let php_ini = php_ini.to_string_lossy().replace('\\', "/");
    let runtime = Arc::new(php_runtime_with_env(
        1,
        &script,
        &[
            ("HAMSTER_LARAVEL_PATH", &app),
            ("PHPRC", &php_ini),
            ("HAMSTER_PMS_PROBE", "1"),
        ],
    ));
    let server = TestServer::start_runtime(runtime).await;
    let initial = server.runtime.php_worker().unwrap().snapshot().workers[0].clone();

    for (path, first, last) in [
        (
            "/__hamster/stream?chunks=3&ms=400",
            &b"line 0\n"[..],
            &b"line 2\n"[..],
        ),
        (
            "/__hamster/event-stream?events=3&ms=400",
            // Laravel writes the data line and its newlines apart, so they
            // arrive as separate chunks.
            &b"data: event 0"[..],
            &b"data: event 2"[..],
        ),
    ] {
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        let started = Instant::now();
        stream.write_all(&close_request(path)).await.unwrap();
        let mut received = Vec::new();
        read_until(&mut stream, &mut received, first).await;
        let first_at = started.elapsed();
        let head = String::from_utf8_lossy(split_response(&received).0).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200 ok\r\n"), "{path}: {head}");
        assert!(
            head.contains("transfer-encoding: chunked\r\n"),
            "{path}: {head}"
        );
        assert!(!head.contains("content-length"), "{path}: {head}");
        read_until(&mut stream, &mut received, last).await;
        let last_at = started.elapsed();
        assert!(
            last_at - first_at >= Duration::from_millis(700),
            "{path}: the first piece must not wait for the rest ({first_at:?}, {last_at:?})"
        );
        read_until(&mut stream, &mut received, b"\r\n0\r\n\r\n").await;
    }

    let response = server
        .request(b"GET /up HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await;
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let after = server.runtime.php_worker().unwrap().snapshot().workers[0].clone();
    assert_eq!(
        (after.generation, after.pid),
        (initial.generation, initial.pid)
    );
    server.stop().await;
}

/// A pool of `release_worker.php`, whose release file starts as `v1`.
struct ReleasePool {
    server: TestServer,
    release: PathBuf,
}

impl ReleasePool {
    async fn start(name: &str, workers: usize, options: &str) -> Self {
        Self::start_with_env(name, workers, options, &[]).await
    }

    async fn start_with_env(
        name: &str,
        workers: usize,
        options: &str,
        env: &[(&str, &str)],
    ) -> Self {
        let release = marker_path(name).with_extension("php");
        std::fs::write(&release, "<?php return 'v1';").unwrap();
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/php-worker/release_worker.php");
        let path = release.to_str().unwrap().replace('\\', "\\\\");
        let env = [&[("HAMSTER_TEST_RELEASE", path.as_str())], env].concat();
        let runtime = php_runtime_with_env_options(workers, &script, &env, false, options);
        Self {
            server: TestServer::start_runtime(Arc::new(runtime)).await,
            release,
        }
    }

    fn deploy(&self, code: &str) {
        std::fs::write(&self.release, code).unwrap();
    }

    /// The status line's code and the body.
    async fn get(&self) -> (String, String) {
        get_release(self.server.address).await
    }

    /// How OPcache runs in a worker, as the worker says.
    async fn opcache(&self) -> String {
        get_release_path(self.server.address, "/opcache").await.1
    }

    async fn stop(self) {
        self.server.stop().await;
        let _ = std::fs::remove_file(&self.release);
    }
}

async fn get_release(address: SocketAddr) -> (String, String) {
    get_release_path(address, "/").await
}

async fn get_release_path(address: SocketAddr, path: &str) -> (String, String) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(&close_request(path)).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8_lossy(&answer).into_owned();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    (
        head.split(' ').nth(1).unwrap_or_default().to_owned(),
        body.to_owned(),
    )
}

async fn a_reload_serves_new_code_and_loses_no_request(workers: usize, options: &str) {
    let pool = ReleasePool::start("reload", workers, options).await;
    assert!(pool.get().await.1.starts_with("v1 "));

    // A deployment changes the files; running workers keep what they loaded.
    pool.deploy("<?php return 'v2';");
    assert!(pool.get().await.1.starts_with("v1 "));

    let done = Arc::new(AtomicBool::new(false));
    let mut clients = Vec::new();
    for _ in 0..4 {
        let (address, done) = (pool.server.address, Arc::clone(&done));
        clients.push(tokio::spawn(async move {
            let mut answers = Vec::new();
            while !done.load(Ordering::Acquire) {
                answers.push(get_release(address).await);
            }
            answers
        }));
    }
    let results = pool.server.runtime.reload_workers().await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].1, Ok(workers));
    for _ in 0..workers * 3 {
        let (status, body) = pool.get().await;
        assert_eq!(status, "200");
        assert!(body.starts_with("v2 "), "old code after the reload: {body}");
    }
    done.store(true, Ordering::Release);
    let mut served = 0;
    for client in clients {
        for (status, body) in client.await.unwrap() {
            assert_eq!(
                status, "200",
                "a request was lost during the reload: {body}"
            );
            served += 1;
        }
    }
    assert!(served > 0);
    let snapshot = pool.server.runtime.php_worker().unwrap().snapshot();
    assert_eq!(snapshot.live_workers, workers);
    for worker in &snapshot.workers {
        assert_eq!(worker.spawn_reason, WorkerSpawnReason::Reload);
        assert_eq!(worker.consecutive_failures, 0);
    }
    pool.stop().await;
}

async fn a_reload_of_broken_code_changes_nothing(options: &str) {
    let pool = ReleasePool::start("broken", 2, options).await;
    let before = pool.server.runtime.php_worker().unwrap().pids();
    pool.deploy("<?php this is not PHP");
    let results = pool.server.runtime.reload_workers().await;
    let error = results[0].1.as_ref().unwrap_err();
    assert!(error.contains("nothing was replaced"), "{error}");
    assert_eq!(pool.server.runtime.php_worker().unwrap().pids(), before);
    let (status, body) = pool.get().await;
    assert_eq!(status, "200");
    assert!(body.starts_with("v1 "), "{body}");

    // The next deployment is not held up by the failed one.
    pool.deploy("<?php return 'v3';");
    assert_eq!(pool.server.runtime.reload_workers().await[0].1, Ok(2));
    assert!(pool.get().await.1.starts_with("v3 "));
    pool.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_worker_reload_serves_new_code_and_loses_no_request() {
    a_reload_serves_new_code_and_loses_no_request(3, "").await;
}

/// With one worker nothing else can serve while it is replaced, so requests
/// wait in the queue.
/// With OPcache on, a new worker must not be handed the old worker's compiled
/// code. On Windows the two share one cache, and PHP looks at a file again
/// only `opcache.revalidate_freq` (2 s) after it last did.
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_worker_reload_serves_new_code_with_opcache_on() {
    let settings = marker_path("opcache-ini");
    std::fs::create_dir(&settings).unwrap();
    std::fs::write(settings.join("hamster.ini"), "opcache.enable_cli=1\n").unwrap();
    let scanned = format!(
        "{}{}",
        default_scan_directory(),
        settings.to_str().unwrap().replace('\\', "\\\\")
    );

    let pool =
        ReleasePool::start_with_env("opcache", 2, "", &[("PHP_INI_SCAN_DIR", &scanned)]).await;
    // Dated back: OPcache keeps no file younger than two seconds.
    let dated = |code: &str, minutes: u64| {
        pool.deploy(code);
        let file = std::fs::File::options()
            .write(true)
            .open(&pool.release)
            .unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(minutes * 60))
            .unwrap();
    };
    dated("<?php return 'v1';", 60);
    assert_eq!(pool.server.runtime.reload_workers().await[0].1, Ok(2));
    assert!(pool.get().await.1.starts_with("v1 "));
    dated("<?php return 'v2';", 30);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(pool.server.runtime.reload_workers().await[0].1, Ok(2));
    for _ in 0..4 {
        let (_, body) = pool.get().await;
        assert!(body.starts_with("v2 "), "old code after the reload: {body}");
    }
    pool.stop().await;
    std::fs::remove_dir_all(&settings).unwrap();
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_reload_of_the_only_worker_loses_no_request() {
    a_reload_serves_new_code_and_loses_no_request(1, "").await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php with pcntl"]
async fn a_reload_of_a_prefork_pool_boots_a_new_parent() {
    a_reload_serves_new_code_and_loses_no_request(3, "prefork = true").await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn a_worker_reload_that_cannot_boot_keeps_the_running_workers() {
    a_reload_of_broken_code_changes_nothing("").await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php with pcntl"]
async fn a_prefork_reload_that_cannot_boot_keeps_the_running_workers() {
    a_reload_of_broken_code_changes_nothing("prefork = true").await;
}

/// A planned recycle of the only worker used to refuse whatever arrived while
/// its replacement booted.
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn requests_wait_while_the_only_worker_is_recycled() {
    let pool = ReleasePool::start("recycle", 1, "max_requests = 1").await;
    let mut pids = HashSet::new();
    for delay in 0..30 {
        // Swept, so that some requests arrive after the old process is gone
        // and before the new one is ready.
        tokio::time::sleep(Duration::from_millis(delay * 2)).await;
        let (status, body) = pool.get().await;
        assert_eq!(status, "200", "{delay}: {body}");
        pids.insert(body);
    }
    assert!(pids.len() >= 5, "the worker was not recycled: {pids:?}");
    pool.stop().await;
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe"]
async fn memory_limit_reaches_every_worker() {
    let pool = ReleasePool::start("memory", 1, "memory_limit = \"192M\"\nmax_requests = 1").await;
    for _ in 0..3 {
        let (_, body) = pool.get().await;
        assert!(body.ends_with(" 192M"), "{body}");
    }
    pool.stop().await;
}

/// `php.opcache` in the workers themselves, over a `php.ini` that says the
/// opposite.
#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe with OPcache"]
async fn opcache_reaches_every_worker_and_wins_over_php_ini() {
    let settings = marker_path("opcache-setting");
    std::fs::create_dir(&settings).unwrap();
    let ini = settings.join("hamster.ini");
    let scanned = format!(
        "{}{}",
        default_scan_directory(),
        settings.to_str().unwrap().replace('\\', "\\\\")
    );
    for (php_ini, options, expected) in [
        ("opcache.enable_cli=0\n", "", "off"),
        ("opcache.enable_cli=1\nopcache.jit=disable\n", "", "on"),
        (
            "opcache.enable_cli=1\nopcache.jit=tracing\nopcache.jit_buffer_size=16M\n",
            "opcache = \"off\"",
            "off",
        ),
        (
            "opcache.enable_cli=1\nopcache.jit=tracing\nopcache.jit_buffer_size=16M\n",
            "opcache = \"on\"",
            "on",
        ),
        (
            "opcache.enable=0\nopcache.enable_cli=0\n",
            "opcache = \"on\"",
            "on",
        ),
    ] {
        std::fs::write(&ini, php_ini).unwrap();
        let options = format!("{options}\nmax_requests = 1");
        let env = [("PHP_INI_SCAN_DIR", scanned.as_str())];
        let pool = ReleasePool::start_with_env("opcache-setting", 1, &options, &env).await;
        // The second answer is a replacement's.
        for _ in 0..2 {
            assert_eq!(pool.opcache().await, expected, "{php_ini} {options}");
        }
        pool.stop().await;
    }
    std::fs::remove_dir_all(&settings).unwrap();
}

/// `opcache = "jit"` runs the tracing JIT, except where workers share a cache
/// on a PHP without the fix for CVE-2026-150691.
async fn the_jit_runs_unless_it_is_unsafe(options: &str, shared: bool) {
    let version: u32 = php_says("echo PHP_VERSION_ID;").parse().unwrap();
    let fixed = match version / 100 {
        802 => 80_237,
        803 => 80_338,
        804 => 80_429,
        805 => 80_514,
        806 => 80_601,
        _ => 0,
    };
    let expected = if shared && version < fixed {
        "on"
    } else {
        "jit tracing"
    };
    // Without the distribution's own files: Xdebug in one of them, as on
    // GitHub's runners, keeps the JIT off.
    let settings = marker_path("opcache-jit-ini");
    std::fs::create_dir(&settings).unwrap();
    if version < 80_500 {
        std::fs::write(settings.join("opcache.ini"), "zend_extension=opcache\n").unwrap();
    }
    let scanned = settings.to_str().unwrap().replace('\\', "\\\\");
    let pool = ReleasePool::start_with_env(
        "opcache-jit",
        1,
        &format!("opcache = \"jit\"\n{options}"),
        &[("PHP_INI_SCAN_DIR", &scanned)],
    )
    .await;
    assert_eq!(pool.opcache().await, expected, "PHP {version}");
    assert_eq!(pool.server.runtime.reload_workers().await[0].1, Ok(1));
    assert_eq!(pool.opcache().await, expected, "PHP {version}, reloaded");
    pool.stop().await;
    std::fs::remove_dir_all(&settings).unwrap();
}

#[tokio::test]
#[ignore = "requires repository php/8.5/php.exe with OPcache"]
async fn opcache_jit_runs_in_spawned_workers() {
    the_jit_runs_unless_it_is_unsafe("", cfg!(windows)).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires repository php/8.5/php with OPcache and pcntl"]
async fn opcache_jit_runs_in_forked_workers_where_php_has_the_fix() {
    the_jit_runs_unless_it_is_unsafe("prefork = true", true).await;
}

fn php_says(code: &str) -> String {
    let php = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let output = std::process::Command::new(php)
        .args(["-r", code])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The start of a `PHP_INI_SCAN_DIR` that adds to the distribution's own
/// files, which load OPcache before PHP 8.5.
fn default_scan_directory() -> String {
    php_says("echo PHP_CONFIG_FILE_SCAN_DIR, PATH_SEPARATOR;").replace('\\', "\\\\")
}

/// Running out of `memory_limit` is the most common way a request kills its
/// worker, and frameworks keep PHP's own message from standard error.
#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn a_fatal_error_is_reported_on_standard_error() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let protocol = root.join("fixtures/php-worker/protocol.php");
    let output = std::process::Command::new(root.join(PHP_RELATIVE_PATH))
        .args(["-d", "memory_limit=16M", "-r"])
        .arg(format!(
            "require '{}'; hamster_report_fatal_errors(); ini_set('display_errors', '0'); \
             ini_set('log_errors', '0'); $data = []; while (true) {{ $data[] = str_repeat('x', 100000); }}",
            protocol.to_str().unwrap().replace('\\', "/")
        ))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("PHP fatal error: Allowed memory size of 16777216 bytes exhausted"),
        "{stderr}"
    );
    assert!(stderr.contains("HAMSTER_PHP_MEMORY_LIMIT"), "{stderr}");
}
