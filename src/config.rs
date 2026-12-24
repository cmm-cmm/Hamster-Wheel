use std::{
    collections::{BTreeMap, HashMap},
    env,
    ffi::OsString,
    fmt, fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::Deserialize;

use crate::access::AccessPolicy;
use crate::body_budget::BodyBudget;
use crate::compression::{self, Compression};
use crate::content_coding::{Encoding, Precompressed};
use crate::fastcgi::{
    DEFAULT_CONNECT_TIMEOUT as FASTCGI_DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_INDEX as FASTCGI_DEFAULT_INDEX, DEFAULT_RESOLVE_CACHE as FASTCGI_DEFAULT_RESOLVE_CACHE,
    DEFAULT_RESPONSE_TIMEOUT as FASTCGI_DEFAULT_RESPONSE_TIMEOUT, FastCgiBackend, FastCgiConfig,
    MAX_CONCURRENCY as FASTCGI_MAX_CONCURRENCY,
    MAX_RESOLVE_CACHE_SECONDS as FASTCGI_MAX_RESOLVE_CACHE_SECONDS,
    MAX_SERVERS as FASTCGI_MAX_SERVERS,
};
use crate::php_opcache::{OpcacheSetting, PoolOpcache};
use crate::php_sizing::{MemoryLimitSetting, Overrides, PoolSizing, WorkersSetting};
use crate::php_worker::{
    DEFAULT_REQUEST_TIMEOUT, DEFAULT_STARTUP_TIMEOUT, MAX_QUEUE_CAPACITY, MAX_REQUEST_BODY,
    MAX_REQUEST_TIMEOUT, MAX_STARTUP_TIMEOUT, MAX_WORKERS, MIN_REQUEST_TIMEOUT,
    MIN_STARTUP_TIMEOUT, PhpWorkerConfig, PhpWorkerError, PhpWorkerPool, PhpWorkerPoolConfig,
    WorkerStart,
};
use crate::proxy::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_FAIL_TIMEOUT, DEFAULT_HEALTH_FAILS, DEFAULT_HEALTH_INTERVAL,
    DEFAULT_HEALTH_PASSES, DEFAULT_HEALTH_TIMEOUT, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_IDLE,
    DEFAULT_PROGRESS_TIMEOUT, DEFAULT_RESPONSE_HEADER_TIMEOUT, DEFAULT_WEBSOCKET_IDLE_TIMEOUT,
    HealthCheck, MAX_FAIL_TIMEOUT_SECONDS, MAX_HEALTH_COUNT, MAX_HEALTH_SECONDS, MAX_IDLE_LIMIT,
    MAX_UPSTREAMS, MAX_WEBSOCKET_IDLE_SECONDS, ProxyConfig, Upstream, UpstreamGroup,
};
use crate::router::{
    Handler, HostRouter, LocationRouter, RouterBuildError, VirtualHost, normalize_location,
    valid_hostname,
};
use crate::sendfile::Sendfile;
use crate::static_files::StaticIo;
use crate::tls::{
    CertificateSource, DEFAULT_HANDSHAKE_TIMEOUT, MAX_HANDSHAKE_TIMEOUT, TlsListener, TlsName,
    TlsSource,
};

pub const SERVER_NAME: &str = concat!("HamsterWheel/", env!("CARGO_PKG_VERSION"));

/// The version this build reports, without the product name.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What tree this build came from: `git describe` at build time, or
/// `unknown` when built outside a repository.
///
/// Deliberately absent from the `Server:` header, which a client reads: a
/// version number is all a client needs, and a commit identifies the build
/// to whoever can already see the machine. It is reported where an operator
/// looks instead — `--validate`, the control endpoint's `status`, the
/// `started` lifecycle record, and the `hamster_build_info` metric.
pub const BUILD_STAMP: &str = env!("HAMSTER_BUILD_STAMP");

const DEFAULT_LISTEN: &str = "127.0.0.1:8080";
const DEFAULT_DOCUMENT_ROOT: &str = "public";
const DEFAULT_MAX_CONNECTIONS: usize = 1_024;
const MAX_CONNECTIONS: usize = 65_536;
const DEFAULT_HEADER_READ_TIMEOUT_SECONDS: u64 = 30;
const MAX_HEADER_READ_TIMEOUT_SECONDS: u64 = 3_600;
const DEFAULT_BODY_READ_TIMEOUT_SECONDS: u64 = 30;
const MAX_BODY_READ_TIMEOUT_SECONDS: u64 = 3_600;
const DEFAULT_WRITE_PROGRESS_TIMEOUT_SECONDS: u64 = 30;
const MAX_WRITE_PROGRESS_TIMEOUT_SECONDS: u64 = 3_600;
/// Request-body bytes Hamster may have buffered process-wide at one time.
///
/// Zero disables the budget and restores the pre-budget path exactly, where
/// the only aggregate bound is `max_connections * MAX_REQUEST_BODY`.
const DEFAULT_MAX_BODY_MEMORY: u64 = 64 * 1_024 * 1_024;
/// Anything below one maximum body would make some legal requests impossible
/// no matter how idle the server is, so the floor is that body limit.
const MIN_MAX_BODY_MEMORY: u64 = MAX_REQUEST_BODY as u64;
const MAX_MAX_BODY_MEMORY: u64 = 64 * 1_024 * 1_024 * 1_024;
const MIN_HTTP1_MAX_BUFFER_SIZE: usize = 8 * 1_024;
const DEFAULT_HTTP1_MAX_BUFFER_SIZE: usize = 64 * 1_024;
const MAX_HTTP1_MAX_BUFFER_SIZE: usize = 1024 * 1_024;
const MAX_PROXY_TIMEOUT_SECONDS: u64 = 3_600;

#[cfg(feature = "profiling")]
pub fn profiling_document_root() -> PathBuf {
    PathBuf::from(DEFAULT_DOCUMENT_ROOT)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfig {
    server: RawServer,
    hosts: Vec<RawHost>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    /// The cleartext HTTP listener. Optional only when `tls` is configured.
    listen: Option<String>,
    tls: Option<RawTls>,
    #[serde(default = "default_max_connections")]
    max_connections: usize,
    #[serde(default = "default_header_read_timeout")]
    header_read_timeout: u64,
    #[serde(default = "default_body_read_timeout")]
    body_read_timeout: u64,
    #[serde(default = "default_write_progress_timeout")]
    write_progress_timeout: u64,
    #[serde(default = "default_max_body_memory")]
    max_body_memory: u64,
    #[serde(default = "default_http1_max_buffer_size")]
    http1_max_buffer_size: usize,
    /// Threads that run connections and the I/O of PHP workers. Absent means
    /// chosen from the CPU count and the PHP workers; see
    /// `RuntimeConfig::runtime_threads`.
    threads: Option<usize>,
    control: Option<RawControl>,
    access_log: Option<RawAccessLog>,
    admin: Option<RawAdmin>,
    log: Option<RawLog>,
    request_id: Option<RawRequestId>,
}

/// The operational log (`src/oplog.rs`). Absent means the output the server
/// has always written: info on stdout, the rest on stderr, unprefixed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLog {
    /// `error`, `warn`, `info` (default) or `debug`. A reload may change it.
    level: Option<String>,
    /// `text` (default) or `json`.
    format: Option<String>,
    /// Log file, resolved beside this configuration file. Absent means stderr.
    path: Option<String>,
    rotate_bytes: Option<u64>,
    keep: Option<usize>,
}

/// Request identifiers (`src/request_id.rs`). Absent means none are made.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRequestId {
    /// The header that carries the identifier. Defaults to `X-Request-Id`.
    header: Option<String>,
    /// Keep an identifier the client sent instead of replacing it. Only for a
    /// server behind a proxy that sets the header itself.
    #[serde(default)]
    trust_incoming: bool,
    /// Send the identifier back on the response. Defaults to true.
    response_header: Option<bool>,
}

/// The administrative listener. Absent means health, readiness and metrics are
/// not served at all, which is the default.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdmin {
    listen: String,
}

/// Per-request logging. Absent means no queue, no writer and no per-request
/// work: a server that was not asked to log does not pay for logging.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccessLog {
    /// Log file, resolved beside this configuration file. Absent means stdout.
    path: Option<String>,
    /// Size at which the file is rotated. Absent or 0 means never.
    rotate_bytes: Option<u64>,
    /// Archives kept beside the active file.
    keep: Option<usize>,
    /// Query strings are omitted by default because they carry credentials in
    /// real deployments. See `src/access_log.rs` for what is replaced.
    #[serde(default)]
    include_query: bool,
    #[serde(default = "default_access_log_queue_capacity")]
    queue_capacity: usize,
}

const fn default_access_log_queue_capacity() -> usize {
    crate::access_log::DEFAULT_QUEUE_CAPACITY
}

/// The local control endpoint. Absent means no endpoint exists at all.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawControl {
    name: String,
}

/// Just enough of a configuration file to find the control endpoint.
///
/// A control client must not compile the configuration: loading certificates,
/// canonicalizing roots and building pools can fail for reasons that have
/// nothing to do with the request, and a certificate that no longer loads is
/// exactly when `reload-certificates` is needed. Unknown fields are ignored
/// here on purpose, so a file the running server accepted stays readable.
#[derive(Debug, Deserialize)]
struct ControlProbe {
    server: ControlProbeServer,
}

#[derive(Debug, Deserialize)]
struct ControlProbeServer {
    control: Option<RawControl>,
}

/// Reads the configured control endpoint name without compiling anything else.
pub fn control_endpoint(selection: &ConfigSelection) -> Result<Option<String>, ConfigError> {
    let ConfigSelection::File(path) = selection else {
        // The built-in configuration has no control endpoint to name.
        return Ok(None);
    };
    let contents = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        context: format!("cannot read config file {}", path.display()),
        source,
    })?;
    let probe: ControlProbe = toml::from_str(&contents).map_err(|source| ConfigError::Parse {
        source_name: path.display().to_string(),
        source,
    })?;
    match probe.server.control {
        None => Ok(None),
        Some(control) => {
            crate::control::validate_name(&control.name).map_err(ConfigError::Validation)?;
            Ok(Some(control.name))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    listen: String,
    handshake_timeout: Option<u64>,
    #[serde(default = "default_tls_http2")]
    http2: bool,
    /// HTTP/3 over QUIC on the same address, UDP (doc/HTTP3.md). Off until
    /// it has had the fuzzing and soak time HTTP/2 had.
    #[serde(default)]
    http3: bool,
    #[serde(default)]
    redirect_cleartext: bool,
    min_version: Option<String>,
    session_cache: Option<usize>,
    #[serde(default)]
    session_tickets: bool,
    client_auth: Option<RawClientAuth>,
    certificates: Vec<RawCertificate>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClientAuth {
    ca: PathBuf,
    /// Lets `server.listen` serve the same sites without a certificate.
    #[serde(default)]
    allow_cleartext: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCertificate {
    cert: PathBuf,
    key: PathBuf,
    names: Vec<String>,
    #[serde(default)]
    default: bool,
    ocsp: Option<PathBuf>,
}

/// The thread count used when `server.threads` is not set.
///
/// Without PHP processes on this machine, one thread per CPU. PHP workers,
/// and the processes behind FastCGI servers reached over loopback or a Unix
/// domain socket, need CPUs of their own, and server threads beyond what is
/// left over only wake each other up: on 4 CPUs with 4 workers, 2 threads
/// served 8 to 15% more worker requests per second than 4 and used less CPU
/// per request (doc/BENCHMARKS.md, 2026-12-13); with 4 local `php-cgi`
/// processes, 2 threads served 8 to 13% more FastCGI requests per second at
/// 4 and 16 connections (2026-12-19). At least 2 remain, so one busy
/// connection never holds up the rest, unless the machine has a single CPU.
pub const fn default_runtime_threads(cpus: usize, php_processes: usize) -> usize {
    let cpus = if cpus == 0 { 1 } else { cpus };
    if php_processes == 0 {
        return cpus;
    }
    let left = cpus.saturating_sub(php_processes);
    let floor = if cpus < 2 { cpus } else { 2 };
    if left < floor { floor } else { left }
}

/// Upper bound on `server.threads`, far above any useful value; it only stops
/// a typo from asking the OS for a million threads.
const MAX_THREADS: usize = 1024;

/// `php.max_response_size` is at least one frame, so it never refuses a
/// response that fits in one, and at most 4 GiB.
const MIN_PHP_MAX_RESPONSE_SIZE: u64 = crate::php_protocol::MAX_FRAME_LEN as u64;
const MAX_PHP_MAX_RESPONSE_SIZE: u64 = 4 * 1024 * 1024 * 1024;
/// A PHP CLI worker at rest is already tens of MiB; below this a limit would
/// replace every worker after every request.
const MIN_WORKER_MEMORY: u64 = 16 * 1024 * 1024;
const MAX_WORKER_MEMORY: u64 = 1024 * 1024 * 1024 * 1024;
/// Largest `php.slow_request_ms`: an hour, as for `request_timeout`.
const MAX_SLOW_REQUEST_MS: u64 = 3_600_000;

const fn default_tls_http2() -> bool {
    true
}

const fn default_max_connections() -> usize {
    DEFAULT_MAX_CONNECTIONS
}

const fn default_header_read_timeout() -> u64 {
    DEFAULT_HEADER_READ_TIMEOUT_SECONDS
}

const fn default_body_read_timeout() -> u64 {
    DEFAULT_BODY_READ_TIMEOUT_SECONDS
}

const fn default_write_progress_timeout() -> u64 {
    DEFAULT_WRITE_PROGRESS_TIMEOUT_SECONDS
}

const fn default_max_body_memory() -> u64 {
    DEFAULT_MAX_BODY_MEMORY
}

const fn default_http1_max_buffer_size() -> usize {
    DEFAULT_HTTP1_MAX_BUFFER_SIZE
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHost {
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    /// Serves requests for names no host has, instead of 404.
    #[serde(default)]
    default: bool,
    #[serde(default)]
    deny_paths: Vec<String>,
    #[serde(default)]
    deny_names: Vec<String>,
    locations: Vec<RawLocation>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocation {
    path: String,
    handler: String,
    root: Option<PathBuf>,
    static_io: Option<String>,
    precompressed: Option<Vec<String>>,
    compress: Option<Vec<String>>,
    compress_min_length: Option<u64>,
    compress_cache: Option<u64>,
    php: Option<RawPhpWorker>,
    proxy: Option<RawProxy>,
    fastcgi: Option<RawFastCgi>,
    redirect: Option<RawRedirect>,
    /// Response headers set on every response from this location.
    headers: Option<BTreeMap<String, String>>,
}

/// The target of a `redirect` location (`src/redirect.rs`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRedirect {
    /// `https://{host}`, an absolute URL, or a path starting with `/`.
    to: String,
    /// 301, 302, 303, 307 or 308 (default).
    status: Option<u16>,
    /// Append the request's path and query to `to`. Defaults to true.
    keep_path: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFastCgi {
    servers: Vec<String>,
    concurrency: Option<usize>,
    index: Option<String>,
    connect_timeout: Option<u64>,
    response_timeout: Option<u64>,
    keep_connections: Option<bool>,
    resolve_cache: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProxy {
    upstream: Option<String>,
    upstreams: Option<Vec<String>>,
    fail_timeout: Option<u64>,
    connect_timeout: Option<u64>,
    response_header_timeout: Option<u64>,
    progress_timeout: Option<u64>,
    idle_timeout: Option<u64>,
    max_idle: Option<usize>,
    preserve_host: Option<bool>,
    websocket: Option<bool>,
    websocket_idle_timeout: Option<u64>,
    websocket_max_connections: Option<usize>,
    health_check: Option<RawHealthCheck>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHealthCheck {
    path: String,
    interval: Option<u64>,
    timeout: Option<u64>,
    fails: Option<u32>,
    passes: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhpWorker {
    executable: PathBuf,
    script: PathBuf,
    /// A number or `"auto"`. Absent, one worker, unless
    /// `HAMSTER_PHP_WORKERS` says otherwise (`src/php_sizing.rs`).
    workers: Option<WorkersSetting>,
    /// PHP's `memory_limit` for every worker, such as `"256M"`. Absent: PHP's
    /// own settings decide.
    memory_limit: Option<String>,
    /// `"on"`, `"jit"` or `"off"`: PHP's OPcache in the workers. Absent: PHP's
    /// own settings decide, which is off when no `php.ini` turns it on.
    opcache: Option<String>,
    queue_capacity: Option<usize>,
    request_timeout: Option<u64>,
    startup_timeout: Option<u64>,
    max_requests: Option<u64>,
    max_worker_age: Option<u64>,
    /// Resident memory, in bytes, past which a worker is replaced after the
    /// request that took it there. Linux and Windows only.
    max_worker_memory: Option<u64>,
    /// Seconds a worker that has served a request may stay idle before it is
    /// replaced.
    max_idle_time: Option<u64>,
    /// Milliseconds after which a request to this pool is written to the
    /// server log with the time it waited and the time PHP took.
    slow_request_ms: Option<u64>,
    /// Directory an `X-Sendfile` response header may name a file beneath.
    /// Absent: the header is passed through untouched, as before.
    sendfile_root: Option<PathBuf>,
    /// Extra environment for the worker process. The server never interprets
    /// these; they let a worker script be told where its application lives
    /// without the server needing to know what kind of application it is.
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Lets the worker send its response before its per-request cleanup.
    /// See `doc/PHP_WORKER.md`; off unless configured.
    #[serde(default)]
    respond_before_cleanup: bool,
    /// Ceiling on one response, in bytes. A response larger than one protocol
    /// frame arrives in parts; this bounds what Hamster will collect.
    max_response_size: Option<u64>,
    /// Largest HTTP request body handed to the worker; larger is `413`.
    max_request_body: Option<u64>,
    /// Boots the application once and forks the workers from that process,
    /// so they share its memory. Linux only; see `doc/PHP_WORKER.md`.
    #[serde(default)]
    prefork: bool,
}

pub struct RuntimeConfig {
    /// Which compilation of the configuration this is, counting from 1.
    ///
    /// A reload publishes the next generation; everything that reports about a
    /// request or about the server names the generation it belongs to, so two
    /// reports can be placed in the same configuration without guessing.
    generation: u64,
    /// Where this generation was compiled from, so a reload can read it again.
    source: ConfigSelection,
    /// What a reload may not change in place, and how carried resources are
    /// recognised. See `ReloadIdentity`.
    identity: ReloadIdentity,
    listen: Option<SocketAddr>,
    tls: Option<Arc<TlsListener>>,
    http_limits: HttpLimits,
    threads: Option<usize>,
    control: Option<String>,
    access_log: Option<crate::access_log::Settings>,
    admin: Option<crate::admin::Settings>,
    log: Option<crate::oplog::Settings>,
    request_id: Option<Arc<crate::request_id::Settings>>,
    router: Arc<HostRouter>,
    php_pools: Vec<Arc<PhpWorkerPool>>,
    /// How each of `php_pools` was sized, in the same order.
    php_sizing: Vec<PoolSizing>,
    upstreams: Vec<Arc<Upstream>>,
    fastcgi_backends: Vec<Arc<FastCgiBackend>>,
    /// Every redirect location, as `host/path` and what it answers.
    redirects: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct PhpPoolFailure {
    label: Arc<str>,
    source: PhpWorkerError,
}

impl PhpPoolFailure {
    fn new(pool: &PhpWorkerPool, source: PhpWorkerError) -> Self {
        Self {
            label: Arc::from(pool.label()),
            source,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub const fn error(&self) -> &PhpWorkerError {
        &self.source
    }
}

impl fmt::Display for PhpPoolFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PHP worker pool {:?}: {}",
            self.label, self.source
        )
    }
}

impl std::error::Error for PhpPoolFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// One primary pool failure plus failures encountered while converging the
/// remaining pools. The primary error always stays first and remains the
/// error source; cleanup evidence must never replace the initiating failure.
#[derive(Debug)]
pub struct PhpPoolsError {
    primary: PhpPoolFailure,
    additional: Vec<PhpPoolFailure>,
}

impl PhpPoolsError {
    fn new(primary: PhpPoolFailure, additional: Vec<PhpPoolFailure>) -> Self {
        Self {
            primary,
            additional,
        }
    }

    pub const fn primary(&self) -> &PhpPoolFailure {
        &self.primary
    }

    pub fn additional(&self) -> &[PhpPoolFailure] {
        &self.additional
    }

    pub(crate) fn append(&mut self, mut other: Self) {
        self.additional.push(other.primary);
        self.additional.append(&mut other.additional);
    }
}

impl fmt::Display for PhpPoolsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.primary)?;
        for failure in &self.additional {
            write!(formatter, "; additional cleanup failure: {failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PhpPoolsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.primary)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    max_connections: usize,
    header_read_timeout: Duration,
    body_read_timeout: Duration,
    write_progress_timeout: Duration,
    max_body_memory: usize,
    http1_max_buffer_size: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            header_read_timeout: Duration::from_secs(DEFAULT_HEADER_READ_TIMEOUT_SECONDS),
            body_read_timeout: Duration::from_secs(DEFAULT_BODY_READ_TIMEOUT_SECONDS),
            write_progress_timeout: Duration::from_secs(DEFAULT_WRITE_PROGRESS_TIMEOUT_SECONDS),
            max_body_memory: DEFAULT_MAX_BODY_MEMORY as usize,
            http1_max_buffer_size: DEFAULT_HTTP1_MAX_BUFFER_SIZE,
        }
    }
}

impl HttpLimits {
    pub const fn max_connections(self) -> usize {
        self.max_connections
    }

    pub const fn header_read_timeout(self) -> Duration {
        self.header_read_timeout
    }

    pub const fn body_read_timeout(self) -> Duration {
        self.body_read_timeout
    }

    pub const fn write_progress_timeout(self) -> Duration {
        self.write_progress_timeout
    }

    /// Zero means the budget is disabled.
    pub const fn max_body_memory(self) -> usize {
        self.max_body_memory
    }

    pub const fn http1_max_buffer_size(self) -> usize {
        self.http1_max_buffer_size
    }

    #[cfg(test)]
    pub(crate) const fn for_test(
        max_connections: usize,
        header_read_timeout: Duration,
        body_read_timeout: Duration,
        http1_max_buffer_size: usize,
    ) -> Self {
        Self {
            max_connections,
            header_read_timeout,
            body_read_timeout,
            write_progress_timeout: Duration::from_secs(DEFAULT_WRITE_PROGRESS_TIMEOUT_SECONDS),
            max_body_memory: DEFAULT_MAX_BODY_MEMORY as usize,
            http1_max_buffer_size,
        }
    }

    #[cfg(test)]
    pub(crate) const fn with_write_progress_timeout(mut self, timeout: Duration) -> Self {
        self.write_progress_timeout = timeout;
        self
    }
}

impl RuntimeConfig {
    /// The cleartext listener, when one is configured.
    pub const fn listen_address(&self) -> Option<SocketAddr> {
        self.listen
    }

    /// The configured control endpoint name, when an operator asked for one.
    pub fn control_name(&self) -> Option<&str> {
        self.control.as_deref()
    }

    /// The compiled per-request log settings, when logging was configured.
    pub fn access_log(&self) -> Option<&crate::access_log::Settings> {
        self.access_log.as_ref()
    }

    /// The operational log settings, when `[server.log]` was configured.
    pub fn log(&self) -> Option<&crate::oplog::Settings> {
        self.log.as_ref()
    }

    /// The request identifier settings, when `[server.request_id]` was
    /// configured. Per generation: a reload may turn them on, off or change
    /// them.
    pub fn request_id(&self) -> Option<&Arc<crate::request_id::Settings>> {
        self.request_id.as_ref()
    }

    /// The administrative listener's settings, when one was configured.
    pub fn admin(&self) -> Option<crate::admin::Settings> {
        self.admin
    }

    #[cfg(unix)]
    pub(crate) fn config_file_path(&self) -> Option<&Path> {
        match &self.source {
            ConfigSelection::File(path) => Some(path.as_path()),
            ConfigSelection::BuiltIn => None,
        }
    }

    #[cfg(unix)]
    pub(crate) fn has_php_env(&self) -> bool {
        self.php_pools.iter().any(|pool| pool.has_env())
    }

    /// Which compilation of the configuration is serving.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// The configuration this generation was compiled from.
    pub fn source(&self) -> &ConfigSelection {
        &self.source
    }

    fn php_worker_pool(&self, label: &str) -> Option<Arc<PhpWorkerPool>> {
        self.php_pools
            .iter()
            .find(|pool| pool.label() == label)
            .map(Arc::clone)
    }

    fn upstream(&self, label: &str) -> Option<Arc<Upstream>> {
        self.upstreams
            .iter()
            .find(|upstream| upstream.label() == label)
            .map(Arc::clone)
    }

    fn fastcgi_backend(&self, label: &str) -> Option<Arc<FastCgiBackend>> {
        self.fastcgi_backends
            .iter()
            .find(|backend| backend.label() == label)
            .map(Arc::clone)
    }

    /// The HTTPS listener, with its certificates already loaded and checked.
    pub fn tls(&self) -> Option<&Arc<TlsListener>> {
        self.tls.as_ref()
    }

    pub fn router(&self) -> &HostRouter {
        self.router.as_ref()
    }

    pub fn router_arc(&self) -> Arc<HostRouter> {
        Arc::clone(&self.router)
    }

    pub const fn http_limits(&self) -> HttpLimits {
        self.http_limits
    }

    /// How many threads the server runs on: `server.threads` when set,
    /// otherwise [`default_runtime_threads`] for this machine's CPUs, this
    /// configuration's PHP workers and the processes of its local FastCGI
    /// servers.
    ///
    /// Decided once at startup. A reload may change the number of PHP
    /// workers but not the threads; `server.threads` itself is part of the
    /// reload identity.
    pub fn runtime_threads(&self) -> usize {
        self.threads.unwrap_or_else(|| {
            let cpus = std::thread::available_parallelism().map_or(1, usize::from);
            let php_workers: usize = self.php_pools.iter().map(|pool| pool.worker_count()).sum();
            let fastcgi: usize = self
                .fastcgi_backends
                .iter()
                .map(|backend| backend.local_processes())
                .sum();
            default_runtime_threads(cpus, php_workers + fastcgi)
        })
    }

    pub async fn start_workers(&self) -> Result<Vec<WorkerStart>, PhpPoolsError> {
        #[cfg(windows)]
        if let Some(first_pool) = self.php_pools.first()
            && let Err(error) = crate::windows_child_containment::establish()
        {
            return Err(PhpPoolsError::new(
                PhpPoolFailure::new(
                    first_pool,
                    PhpWorkerError::Startup(format!(
                        "Windows PHP child containment could not be established: {error}"
                    )),
                ),
                Vec::new(),
            ));
        }

        let mut starts = Vec::new();
        for (index, pool) in self.php_pools.iter().enumerate() {
            match pool.start().await {
                Ok(pool_starts) => starts.extend(pool_starts),
                Err(error) => {
                    let primary = PhpPoolFailure::new(pool, error);
                    let mut cleanup_failures = Vec::new();
                    // Roll acquisition back in reverse order. Every earlier
                    // pool is attempted even when one cleanup reports an
                    // error, because each pool owns independent children.
                    for started_pool in self.php_pools[..index].iter().rev() {
                        if let Err(error) = started_pool.shutdown().await {
                            cleanup_failures.push(PhpPoolFailure::new(started_pool, error));
                        }
                    }
                    return Err(PhpPoolsError::new(primary, cleanup_failures));
                }
            }
        }
        Ok(starts)
    }

    pub async fn shutdown_workers(&self) -> Result<(), PhpPoolsError> {
        let mut failures = Vec::new();
        for pool in &self.php_pools {
            if let Err(error) = pool.shutdown().await {
                failures.push(PhpPoolFailure::new(pool, error));
            }
        }
        let mut failures = failures.into_iter();
        match failures.next() {
            Some(primary) => Err(PhpPoolsError::new(primary, failures.collect())),
            None => Ok(()),
        }
    }

    /// Replaces the workers of every PHP pool with ones running the code on
    /// disk now ([`PhpWorkerPool::reload`]), pool by pool, and says how each
    /// went. One pool's failure does not keep the next from reloading.
    pub async fn reload_workers(&self) -> Vec<(Arc<PhpWorkerPool>, Result<usize, String>)> {
        let mut results = Vec::with_capacity(self.php_pools.len());
        for pool in &self.php_pools {
            let result = pool.reload().await;
            match &result {
                Ok(count) => log_info!(
                    "PHP worker pool {} reloaded: {count} worker(s) run the current code",
                    pool.label()
                ),
                Err(error) => {
                    log_error!("PHP worker pool {} reload failed: {error}", pool.label());
                }
            }
            results.push((Arc::clone(pool), result));
        }
        results
    }

    pub fn php_worker(&self) -> Option<&Arc<PhpWorkerPool>> {
        self.php_pools.first()
    }

    /// Every reverse-proxy upstream, in configuration order.
    pub fn upstreams(&self) -> &[Arc<Upstream>] {
        &self.upstreams
    }

    /// Every redirect location, as `host/path` and its target, in
    /// configuration order.
    pub fn redirects(&self) -> &[(String, String)] {
        &self.redirects
    }

    /// Every FastCGI location's backend, in configuration order.
    pub fn fastcgi_backends(&self) -> &[Arc<FastCgiBackend>] {
        &self.fastcgi_backends
    }

    pub fn php_workers(&self) -> &[Arc<PhpWorkerPool>] {
        &self.php_pools
    }

    /// Every PHP pool with how it was sized.
    pub fn php_sizing(&self) -> impl Iterator<Item = (&Arc<PhpWorkerPool>, &PoolSizing)> {
        self.php_pools.iter().zip(&self.php_sizing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSelection {
    BuiltIn,
    File(PathBuf),
}

#[derive(Debug)]
pub enum ConfigError {
    Arguments(String),
    Io {
        context: String,
        source: io::Error,
    },
    Parse {
        source_name: String,
        source: toml::de::Error,
    },
    Validation(String),
    Compile(String),
    /// A valid configuration that cannot be published into the running
    /// process. The serving generation is untouched.
    Reload(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arguments(message) => write!(formatter, "configuration arguments: {message}"),
            Self::Io { context, source } => {
                write!(formatter, "configuration I/O ({context}): {source}")
            }
            Self::Parse {
                source_name,
                source,
            } => write!(
                formatter,
                "failed to parse configuration {source_name}: {}",
                located_parse_failure(source)
            ),
            Self::Validation(message) => write!(formatter, "invalid configuration: {message}"),
            Self::Compile(message) => {
                write!(formatter, "failed to compile configuration: {message}")
            }
            Self::Reload(message) => {
                write!(formatter, "cannot reload in place: {message}")
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::Arguments(_) | Self::Validation(_) | Self::Compile(_) | Self::Reload(_) => None,
        }
    }
}

pub fn parse_arguments<I, S>(arguments: I) -> Result<ConfigSelection, ConfigError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    match parse_invocation(arguments)? {
        Invocation::Serve(selection) => Ok(selection),
        Invocation::Control { .. } => Err(ConfigError::Arguments(
            "--control is not a server invocation".to_owned(),
        )),
        Invocation::Validate(_) => Err(ConfigError::Arguments(
            "--validate is not a server invocation".to_owned(),
        )),
        Invocation::Version | Invocation::Help => Err(ConfigError::Arguments(
            "--version and --help are not server invocations".to_owned(),
        )),
    }
}

/// What the process was asked to be: the server, or a client of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    Serve(ConfigSelection),
    /// Compile the configuration, report what it would serve, and start
    /// nothing. See `src/validate.rs`.
    Validate(ConfigSelection),
    /// Send one command to the control endpoint the configuration names.
    Control {
        selection: ConfigSelection,
        command: crate::control::Command,
    },
    /// Print the version and build, and exit.
    Version,
    /// Print the usage, and exit.
    Help,
}

const USAGE: &str =
    "usage: hamster-wheel [--config PATH] [--control COMMAND | --validate] | --version | --help";

/// What `--help` prints: the usage, then one line per option.
pub const HELP: &str =
    "usage: hamster-wheel [--config PATH] [--control COMMAND | --validate] | --version | --help

  --config PATH      the configuration file; without it, the built-in configuration
  --validate         compile the configuration, print what it would serve, start nothing
  --control COMMAND  send ping, status, stop, reload, reload-certificates or
                     reload-workers to the running server the configuration names
  --version, -V      print the version and build
  --help, -h         print this

--config may come before or after the other option.";

pub fn parse_invocation<I, S>(arguments: I) -> Result<Invocation, ConfigError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    match arguments.as_slice() {
        [flag] if flag == "--version" || flag == "-V" => return Ok(Invocation::Version),
        [flag] if flag == "--help" || flag == "-h" => return Ok(Invocation::Help),
        _ => {}
    }
    // `--config PATH` may come first or last: `--validate --config x` reads
    // as naturally as `--config x --validate`. Anywhere else it is an error
    // below, as any unknown arrangement is.
    if let [.., flag, path] = arguments.as_slice()
        && flag == "--config"
        && arguments.len() > 2
        && arguments[0] != "--config"
        && arguments[arguments.len() - 3] != "--control"
    {
        let path = path.clone();
        arguments.truncate(arguments.len() - 2);
        arguments.insert(0, path);
        arguments.insert(0, OsString::from("--config"));
    }
    // The control endpoint's name lives in the configuration, so a client
    // invocation reads the same file the server was started with.
    let (selection, rest) = match arguments.as_slice() {
        [flag, path, rest @ ..] if flag == "--config" && !path.is_empty() => {
            (ConfigSelection::File(PathBuf::from(path)), rest)
        }
        [flag] if flag == "--config" => {
            return Err(ConfigError::Arguments(
                "--config requires a file path".to_owned(),
            ));
        }
        rest => (ConfigSelection::BuiltIn, rest),
    };
    match rest {
        [] => Ok(Invocation::Serve(selection)),
        [flag, command] if flag == "--control" => {
            match crate::control::Command::parse(&command.to_string_lossy()) {
                Some(command) => Ok(Invocation::Control { selection, command }),
                None => Err(ConfigError::Arguments(format!(
                    "--control accepts {}",
                    crate::control::Command::ALL
                        .iter()
                        .map(|command| command.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))),
            }
        }
        [flag] if flag == "--control" => Err(ConfigError::Arguments(
            "--control requires a command".to_owned(),
        )),
        [flag] if flag == "--validate" => Ok(Invocation::Validate(selection)),
        _ => Err(ConfigError::Arguments(USAGE.to_owned())),
    }
}

pub fn load(selection: ConfigSelection) -> Result<Arc<RuntimeConfig>, ConfigError> {
    let runtime = match selection {
        ConfigSelection::BuiltIn => load_builtin()?,
        ConfigSelection::File(path) => load_file(&path)?,
    };
    Ok(Arc::new(runtime))
}

pub fn load_file(path: &Path) -> Result<RuntimeConfig, ConfigError> {
    let canonical_path = fs::canonicalize(path).map_err(|source| ConfigError::Io {
        context: format!("cannot resolve config file {}", path.display()),
        source,
    })?;
    let contents = fs::read_to_string(&canonical_path).map_err(|source| ConfigError::Io {
        context: format!("cannot read config file {}", canonical_path.display()),
        source,
    })?;
    let base_directory = canonical_path.parent().ok_or_else(|| {
        ConfigError::Validation(format!(
            "config file {} has no parent directory",
            canonical_path.display()
        ))
    })?;
    compile_str_named(
        &contents,
        base_directory,
        &canonical_path.display().to_string(),
        ConfigSelection::File(canonical_path.clone()),
    )
}

pub fn compile_str(source: &str, base_directory: &Path) -> Result<RuntimeConfig, ConfigError> {
    // An in-memory configuration has no file to re-read, so a reload of the
    // result is refused rather than silently recompiling something else.
    compile_str_named(source, base_directory, "<memory>", ConfigSelection::BuiltIn)
}

fn load_builtin() -> Result<RuntimeConfig, ConfigError> {
    let base_directory = env::current_dir().map_err(|source| ConfigError::Io {
        context: "cannot determine startup working directory for built-in config".to_owned(),
        source,
    })?;
    compile_raw(builtin_raw_config(), &base_directory)
}

fn builtin_raw_config() -> RawConfig {
    RawConfig {
        server: RawServer {
            control: None,
            access_log: None,
            admin: None,
            log: None,
            request_id: None,
            listen: Some(DEFAULT_LISTEN.to_owned()),
            tls: None,
            max_connections: default_max_connections(),
            header_read_timeout: default_header_read_timeout(),
            body_read_timeout: default_body_read_timeout(),
            write_progress_timeout: default_write_progress_timeout(),
            max_body_memory: default_max_body_memory(),
            http1_max_buffer_size: default_http1_max_buffer_size(),
            threads: None,
        },
        hosts: vec![RawHost {
            name: "localhost".to_owned(),
            aliases: vec!["127.0.0.1".to_owned()],
            default: false,
            deny_paths: Vec::new(),
            deny_names: Vec::new(),
            locations: vec![
                RawLocation {
                    path: "/api".to_owned(),
                    handler: "not_found".to_owned(),
                    root: None,
                    static_io: None,
                    precompressed: None,
                    compress: None,
                    compress_min_length: None,
                    compress_cache: None,
                    php: None,
                    proxy: None,
                    fastcgi: None,
                    redirect: None,
                    headers: None,
                },
                RawLocation {
                    path: "/".to_owned(),
                    handler: "static".to_owned(),
                    root: Some(PathBuf::from(DEFAULT_DOCUMENT_ROOT)),
                    static_io: None,
                    precompressed: None,
                    compress: None,
                    compress_min_length: None,
                    compress_cache: None,
                    php: None,
                    proxy: None,
                    fastcgi: None,
                    redirect: None,
                    headers: None,
                },
            ],
        }],
    }
}

fn compile_str_named(
    source: &str,
    base_directory: &Path,
    source_name: &str,
    selection: ConfigSelection,
) -> Result<RuntimeConfig, ConfigError> {
    let raw = parse_raw(source, source_name)?;
    compile_raw_from(raw, base_directory, selection, None)
}

/// A parse failure with its position and reason, and without the line it
/// happened on.
///
/// The TOML error's own text includes a snippet of the source, and a
/// configuration file holds secrets: `[hosts.locations.php] env` is where an
/// application's database password and app key are written. A syntax error on
/// such a line printed it verbatim to stderr, which a supervisor captures and
/// a log shipper can forward off the host. The position and the parser's
/// reason locate the problem for whoever can read the file; the file itself
/// stays in the file.
fn located_parse_failure(error: &toml::de::Error) -> String {
    let text = error.to_string();
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return "unparseable".to_owned();
    };
    // Keeping only the first and last lines is deliberate rather than a
    // filter over the snippet's shape: a future toml release could render the
    // snippet differently, and a filter that stopped matching would start
    // echoing the file again.
    match lines.next_back() {
        Some(reason) if reason != first => format!("{first}: {reason}"),
        _ => first.to_owned(),
    }
}

pub(crate) fn parse_raw(source: &str, source_name: &str) -> Result<RawConfig, ConfigError> {
    toml::from_str(source).map_err(|source| ConfigError::Parse {
        source_name: source_name.to_owned(),
        source,
    })
}

pub(crate) fn compile_raw(
    raw: RawConfig,
    base_directory: &Path,
) -> Result<RuntimeConfig, ConfigError> {
    compile_raw_from(raw, base_directory, ConfigSelection::BuiltIn, None)
}

/// Compiles a configuration, optionally carrying a serving generation.
///
/// With `carry`, every resource that owns operating-system state is taken from
/// that generation instead of being built, and a configuration that disagrees
/// about any of them is refused. Without it, this is an ordinary first
/// compilation.
pub(crate) fn compile_raw_from(
    raw: RawConfig,
    base_directory: &Path,
    source: ConfigSelection,
    carry: Option<&RuntimeConfig>,
) -> Result<RuntimeConfig, ConfigError> {
    let validated = validate_raw(raw, base_directory)?;
    compile_validated_from(validated, source, carry)
}

/// Re-reads and recompiles the configuration a generation was compiled from,
/// carrying that generation's process-owned resources.
///
/// Nothing here touches the running server: the caller publishes the result,
/// or keeps serving the generation it already had.
pub fn reload(previous: &RuntimeConfig) -> Result<RuntimeConfig, ConfigError> {
    let ConfigSelection::File(path) = previous.source() else {
        return Err(ConfigError::Reload(
            "this server was started from the built-in configuration, which has no file to \
             re-read"
                .to_owned(),
        ));
    };
    let canonical_path = fs::canonicalize(path).map_err(|source| ConfigError::Io {
        context: format!("cannot resolve config file {}", path.display()),
        source,
    })?;
    let contents = fs::read_to_string(&canonical_path).map_err(|source| ConfigError::Io {
        context: format!("cannot read config file {}", canonical_path.display()),
        source,
    })?;
    let base_directory = canonical_path.parent().ok_or_else(|| {
        ConfigError::Validation(format!(
            "config file {} has no parent directory",
            canonical_path.display()
        ))
    })?;
    let raw: RawConfig = toml::from_str(&contents).map_err(|source| ConfigError::Parse {
        source_name: canonical_path.display().to_string(),
        source,
    })?;
    let selection = ConfigSelection::File(canonical_path.clone());
    compile_raw_from(raw, base_directory, selection, Some(previous))
}

pub(crate) struct ValidatedConfig {
    listen: Option<SocketAddr>,
    tls: Option<TlsSource>,
    http_limits: HttpLimits,
    threads: Option<usize>,
    control: Option<String>,
    access_log: Option<crate::access_log::Settings>,
    admin: Option<crate::admin::Settings>,
    log: Option<crate::oplog::Settings>,
    request_id: Option<Arc<crate::request_id::Settings>>,
    /// `[server.tls] redirect_cleartext`: what every cleartext request
    /// to a configured host answers instead of being routed.
    cleartext_redirect: Option<Arc<crate::redirect::Redirect>>,
    /// The host with `default = true`, by name.
    default_host: Option<String>,
    hosts: Vec<ValidatedHost>,
}

struct ValidatedHost {
    name: String,
    aliases: Vec<String>,
    access: Arc<AccessPolicy>,
    locations: Vec<ValidatedLocation>,
}

struct ValidatedLocation {
    path: String,
    handler: ValidatedHandler,
    compression: Option<Compression>,
    /// `compress_cache` in bytes, for a static location that compresses.
    compress_cache: u64,
    headers: Option<crate::handler::LocationHeaders>,
}

enum ValidatedHandler {
    Static {
        resolved_root: PathBuf,
        io: StaticIo,
        precompressed: Precompressed,
    },
    NotFound,
    PhpWorker {
        executable: PathBuf,
        script: PathBuf,
        /// Boxed only to keep the variants of similar size.
        sizing: Box<PoolSizing>,
        queue_capacity: usize,
        /// Whether `queue_capacity` follows the worker count.
        queue_follows_workers: bool,
        request_timeout: Duration,
        startup_timeout: Duration,
        max_requests: Option<u64>,
        max_worker_age: Option<Duration>,
        max_worker_memory: Option<u64>,
        max_idle_time: Option<Duration>,
        slow_request: Option<Duration>,
        env: BTreeMap<String, String>,
        respond_before_cleanup: bool,
        max_response_size: usize,
        max_request_body: usize,
        prefork: bool,
        sendfile_root: Option<PathBuf>,
    },
    Proxy {
        /// `(host, port, authority)` of each upstream, in configuration order.
        endpoints: Vec<(String, u16, String)>,
        fail_timeout: Duration,
        connect_timeout: Duration,
        response_header_timeout: Duration,
        progress_timeout: Duration,
        idle_timeout: Duration,
        max_idle: usize,
        preserve_host: bool,
        websocket: bool,
        websocket_idle_timeout: Duration,
        websocket_max_connections: Option<usize>,
        health: Option<HealthCheck>,
    },
    FastCgi {
        resolved_root: PathBuf,
        servers: Vec<crate::fastcgi::FastCgiAddress>,
        concurrency: usize,
        index: String,
        connect_timeout: Duration,
        response_timeout: Duration,
        keep_connections: bool,
        resolve_cache: Duration,
    },
    Redirect(crate::redirect::Redirect),
}

#[derive(Clone, Copy)]
enum HostnameRole {
    Primary(usize),
    Alias { host: usize, alias: usize },
}

pub(crate) fn validate_raw(
    raw: RawConfig,
    base_directory: &Path,
) -> Result<ValidatedConfig, ConfigError> {
    let php_pool_count = raw
        .hosts
        .iter()
        .flat_map(|host| &host.locations)
        .filter(|location| location.handler == "php_worker")
        .count();
    // Read only when there is a pool they apply to.
    let php_overrides = if php_pool_count == 0 {
        Overrides::default()
    } else {
        Overrides::from_environment().map_err(ConfigError::Validation)?
    };
    let host_limits = std::cell::OnceCell::new();
    let listen = raw
        .server
        .listen
        .as_deref()
        .map(|listen| parse_listen(listen, "server.listen"))
        .transpose()?;
    let redirect_cleartext = raw
        .server
        .tls
        .as_ref()
        .is_some_and(|tls| tls.redirect_cleartext);
    let cleartext_bypasses_client_auth = raw.server.tls.as_ref().is_some_and(|tls| {
        tls.client_auth
            .as_ref()
            .is_some_and(|auth| !auth.allow_cleartext)
    }) && listen.is_some()
        && !redirect_cleartext;
    if cleartext_bypasses_client_auth {
        // Every site is served on both listeners, so a client certificate
        // required on HTTPS would protect nothing while plain HTTP answers
        // the same requests without one.
        return Err(ConfigError::Validation(
            "server.tls.client_auth requires a client certificate over HTTPS, but \
             server.listen serves the same sites over plain HTTP without one; set \
             server.tls.redirect_cleartext = true, remove server.listen, or set \
             server.tls.client_auth.allow_cleartext = true if plain HTTP is meant \
             to stay open"
                .to_owned(),
        ));
    }
    let tls = raw
        .server
        .tls
        .map(|tls| validate_tls(tls, base_directory))
        .transpose()?;
    let cleartext_redirect = match (&tls, redirect_cleartext) {
        (Some(_), false) | (None, _) => None,
        (Some(_), true) if listen.is_none() => {
            return Err(ConfigError::Validation(
                "server.tls.redirect_cleartext needs server.listen; without a cleartext \
                 listener there is nothing to redirect"
                    .to_owned(),
            ));
        }
        (Some(tls), true) => {
            let to = match tls.listen.port() {
                443 => "https://{host}".to_owned(),
                port => format!("https://{{host}}:{port}"),
            };
            Some(Arc::new(
                crate::redirect::Redirect::new(&to, Some(308), true)
                    .map_err(|error| ConfigError::Validation(format!("server.tls.{error}")))?,
            ))
        }
    };
    if let (Some(listen), Some(tls)) = (listen, &tls)
        && listen.port() == tls.listen.port()
        && (listen.ip() == tls.listen.ip()
            || listen.ip().is_unspecified()
            || tls.listen.ip().is_unspecified())
    {
        return Err(ConfigError::Validation(format!(
            "server.listen {listen} and server.tls.listen {} overlap",
            tls.listen
        )));
    }
    if listen.is_none() && tls.is_none() {
        return Err(ConfigError::Validation(
            "server.listen or server.tls must be configured".to_owned(),
        ));
    }
    if !(1..=MAX_CONNECTIONS).contains(&raw.server.max_connections) {
        return Err(ConfigError::Validation(format!(
            "server.max_connections must be between 1 and {MAX_CONNECTIONS}"
        )));
    }
    if !(1..=MAX_HEADER_READ_TIMEOUT_SECONDS).contains(&raw.server.header_read_timeout) {
        return Err(ConfigError::Validation(format!(
            "server.header_read_timeout must be between 1 and {MAX_HEADER_READ_TIMEOUT_SECONDS} seconds"
        )));
    }
    if !(1..=MAX_BODY_READ_TIMEOUT_SECONDS).contains(&raw.server.body_read_timeout) {
        return Err(ConfigError::Validation(format!(
            "server.body_read_timeout must be between 1 and {MAX_BODY_READ_TIMEOUT_SECONDS} seconds"
        )));
    }
    if !(1..=MAX_WRITE_PROGRESS_TIMEOUT_SECONDS).contains(&raw.server.write_progress_timeout) {
        return Err(ConfigError::Validation(format!(
            "server.write_progress_timeout must be between 1 and {MAX_WRITE_PROGRESS_TIMEOUT_SECONDS} seconds"
        )));
    }
    if raw.server.max_body_memory != 0
        && !(MIN_MAX_BODY_MEMORY..=MAX_MAX_BODY_MEMORY).contains(&raw.server.max_body_memory)
    {
        return Err(ConfigError::Validation(format!(
            "server.max_body_memory must be 0 (disabled) or between {MIN_MAX_BODY_MEMORY} and {MAX_MAX_BODY_MEMORY} bytes"
        )));
    }
    if !(MIN_HTTP1_MAX_BUFFER_SIZE..=MAX_HTTP1_MAX_BUFFER_SIZE)
        .contains(&raw.server.http1_max_buffer_size)
    {
        return Err(ConfigError::Validation(format!(
            "server.http1_max_buffer_size must be between {MIN_HTTP1_MAX_BUFFER_SIZE} and {MAX_HTTP1_MAX_BUFFER_SIZE} bytes"
        )));
    }
    if let Some(threads) = raw.server.threads
        && !(1..=MAX_THREADS).contains(&threads)
    {
        return Err(ConfigError::Validation(format!(
            "server.threads must be between 1 and {MAX_THREADS}"
        )));
    }
    let http_limits = HttpLimits {
        max_connections: raw.server.max_connections,
        header_read_timeout: Duration::from_secs(raw.server.header_read_timeout),
        body_read_timeout: Duration::from_secs(raw.server.body_read_timeout),
        write_progress_timeout: Duration::from_secs(raw.server.write_progress_timeout),
        max_body_memory: raw.server.max_body_memory as usize,
        http1_max_buffer_size: raw.server.http1_max_buffer_size,
    };
    let control = match raw.server.control {
        None => None,
        Some(control) => {
            if !cfg!(windows) {
                return Err(ConfigError::Validation(
                    "server.control is a Windows named pipe and is not available on this platform"
                        .to_owned(),
                ));
            }
            crate::control::validate_name(&control.name).map_err(ConfigError::Validation)?;
            Some(control.name)
        }
    };
    let access_log = match raw.server.access_log {
        None => None,
        Some(settings) => Some(validate_access_log(settings, base_directory)?),
    };
    let admin = match raw.server.admin {
        None => None,
        Some(settings) => Some(validate_admin(settings, listen, tls.as_ref())?),
    };
    let log = match raw.server.log {
        None => None,
        Some(settings) => Some(validate_log(settings, base_directory)?),
    };
    let request_id = match raw.server.request_id {
        None => None,
        Some(settings) => Some(Arc::new(validate_request_id(settings)?)),
    };
    if raw.hosts.is_empty() {
        return Err(ConfigError::Validation(
            "hosts must contain at least one virtual host".to_owned(),
        ));
    }

    let mut names = HashMap::<String, HostnameRole>::new();
    let mut default_host: Option<String> = None;
    let mut hosts = Vec::with_capacity(raw.hosts.len());
    for (host_index, host) in raw.hosts.into_iter().enumerate() {
        let access = Arc::new(
            AccessPolicy::compile(host.deny_paths, host.deny_names).map_err(|error| {
                ConfigError::Validation(format!("hosts[{host_index}] ({:?}): {error}", host.name))
            })?,
        );
        validate_hostname_field(&host.name, &format!("hosts[{host_index}].name"))?;
        register_hostname(
            &mut names,
            &host.name,
            HostnameRole::Primary(host_index),
            &format!("hosts[{host_index}].name"),
        )?;

        if host.default
            && let Some(first) = default_host.replace(host.name.clone())
        {
            return Err(ConfigError::Validation(format!(
                "hosts[{host_index}] ({:?}).default: only one host may be the default, and {first:?} is",
                host.name
            )));
        }

        // `{host}` is safe to send back only because routing has matched it
        // against configured names, which a default host does not do.
        if host.default
            && let Some(location) = host.locations.iter().find(|location| {
                location
                    .redirect
                    .as_ref()
                    .is_some_and(|redirect| redirect.to.contains("{host}"))
            })
        {
            return Err(ConfigError::Validation(format!(
                "hosts[{host_index}] ({:?}).default: location {:?} redirects to {{host}}, which on the default host is any name a client sends; name the target host",
                host.name, location.path
            )));
        }

        for (alias_index, alias) in host.aliases.iter().enumerate() {
            let field = format!("hosts[{host_index}].aliases[{alias_index}]");
            validate_hostname_field(alias, &field)?;
            register_hostname(
                &mut names,
                alias,
                HostnameRole::Alias {
                    host: host_index,
                    alias: alias_index,
                },
                &field,
            )?;
        }

        if host.locations.is_empty() {
            return Err(ConfigError::Validation(format!(
                "hosts[{host_index}] ({:?}).locations must contain at least one location",
                host.name
            )));
        }
        let mut locations = Vec::with_capacity(host.locations.len());
        for (location_index, location) in host.locations.into_iter().enumerate() {
            let context = format!(
                "hosts[{host_index}] ({:?}).locations[{location_index}]",
                host.name
            );
            let path = normalize_location(&location.path).map_err(|error| {
                ConfigError::Validation(format!("{context}.path {:?}: {error}", location.path))
            })?;
            if locations
                .iter()
                .any(|existing: &ValidatedLocation| existing.path == path)
            {
                return Err(ConfigError::Validation(format!(
                    "{context}.path {:?} duplicates normalized location {path:?}",
                    location.path
                )));
            }
            if location.fastcgi.is_some() && location.handler != "fastcgi" {
                return Err(ConfigError::Validation(format!(
                    "{context}.fastcgi is not valid for handler {:?}",
                    location.handler
                )));
            }
            if location.static_io.is_some() && location.handler != "static" {
                return Err(ConfigError::Validation(format!(
                    "{context}.static_io is not valid for handler {:?}",
                    location.handler
                )));
            }
            if location.redirect.is_some() && location.handler != "redirect" {
                return Err(ConfigError::Validation(format!(
                    "{context}.redirect is not valid for handler {:?}",
                    location.handler
                )));
            }
            let headers = location
                .headers
                .as_ref()
                .map(|headers| validate_location_headers(&context, headers))
                .transpose()?;
            if location.precompressed.is_some() && location.handler != "static" {
                return Err(ConfigError::Validation(format!(
                    "{context}.precompressed is not valid for handler {:?}",
                    location.handler
                )));
            }
            let compression = validate_compress(
                &context,
                &location.handler,
                location.compress.as_deref(),
                location.compress_min_length,
            )?;
            let compress_cache = validate_compress_cache(
                &context,
                &location.handler,
                compression.is_some(),
                location.compress_cache,
            )?;
            let handler = match location.handler.as_str() {
                "redirect" => {
                    for (key, present) in [
                        ("root", location.root.is_some()),
                        ("php", location.php.is_some()),
                        ("proxy", location.proxy.is_some()),
                    ] {
                        if present {
                            return Err(ConfigError::Validation(format!(
                                "{context}.{key} is not valid for handler \"redirect\""
                            )));
                        }
                    }
                    let redirect = location.redirect.ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "{context}.redirect is required for handler \"redirect\""
                        ))
                    })?;
                    let redirect = crate::redirect::Redirect::new(
                        &redirect.to,
                        redirect.status,
                        redirect.keep_path.unwrap_or(true),
                    )
                    .map_err(|error| {
                        ConfigError::Validation(format!("{context}.redirect.{error}"))
                    })?;
                    // Both listeners share this router, so a location that
                    // sends every path to HTTPS on the same host would also
                    // answer HTTPS requests with themselves.
                    if let Some(tls) = &tls
                        && redirect.repeats_every_path_over_https(tls.listen.port())
                    {
                        return Err(ConfigError::Validation(format!(
                            "{context}.redirect.to {:?} would also answer HTTPS requests and \
                             redirect them to themselves; use server.tls.redirect_cleartext \
                             = true instead",
                            redirect.target()
                        )));
                    }
                    ValidatedHandler::Redirect(redirect)
                }
                "static" => {
                    if location.php.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php is not valid for handler \"static\""
                        )));
                    }
                    if location.proxy.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.proxy is not valid for handler \"static\""
                        )));
                    }
                    let root = location.root.ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "{context}.root is required for handler \"static\""
                        ))
                    })?;
                    if root.as_os_str().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.root must not be empty"
                        )));
                    }
                    let resolved_root = if root.is_absolute() {
                        root
                    } else {
                        base_directory.join(root)
                    };
                    let io = match location.static_io.as_deref() {
                        None => StaticIo::Auto,
                        Some(value) => StaticIo::parse(value).ok_or_else(|| {
                            ConfigError::Validation(format!(
                                "{context}.static_io {value:?} is unknown; expected \"auto\", \"inline\", or \"blocking_pool\""
                            ))
                        })?,
                    };
                    let precompressed = validate_precompressed(
                        &context,
                        location.precompressed.as_deref().unwrap_or_default(),
                    )?;
                    ValidatedHandler::Static {
                        resolved_root,
                        io,
                        precompressed,
                    }
                }
                "not_found" => {
                    if location.root.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.root is not valid for handler \"not_found\""
                        )));
                    }
                    if location.php.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php is not valid for handler \"not_found\""
                        )));
                    }
                    if location.proxy.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.proxy is not valid for handler \"not_found\""
                        )));
                    }
                    ValidatedHandler::NotFound
                }
                "php_worker" => {
                    if location.root.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.root is not valid for handler \"php_worker\""
                        )));
                    }
                    if location.proxy.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.proxy is not valid for handler \"php_worker\""
                        )));
                    }
                    let php = location.php.ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "{context}.php is required for handler \"php_worker\""
                        ))
                    })?;
                    if php.executable.as_os_str().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.executable must not be empty"
                        )));
                    }
                    if php.script.as_os_str().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.script must not be empty"
                        )));
                    }
                    if let Some(WorkersSetting::Count(count)) = php.workers
                        && !(1..=MAX_WORKERS).contains(&count)
                    {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.workers must be between 1 and {MAX_WORKERS}, or \"auto\""
                        )));
                    }
                    let memory_limit = php
                        .memory_limit
                        .as_deref()
                        .map(MemoryLimitSetting::parse)
                        .transpose()
                        .map_err(|error| {
                            ConfigError::Validation(format!("{context}.php.memory_limit {error}"))
                        })?;
                    let opcache = php
                        .opcache
                        .as_deref()
                        .map(OpcacheSetting::parse)
                        .transpose()
                        .map_err(|error| {
                            ConfigError::Validation(format!("{context}.php.opcache {error}"))
                        })?;
                    let sizing = PoolSizing::new(
                        php.workers,
                        memory_limit,
                        opcache,
                        &php_overrides,
                        *host_limits.get_or_init(crate::host_limits::detect),
                        php_pool_count,
                    );
                    let queue_capacity = php.queue_capacity.unwrap_or_else(|| {
                        sizing.workers.saturating_mul(8).min(MAX_QUEUE_CAPACITY)
                    });
                    if !(1..=MAX_QUEUE_CAPACITY).contains(&queue_capacity) {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.queue_capacity must be between 1 and {MAX_QUEUE_CAPACITY}"
                        )));
                    }
                    let request_timeout = match php.request_timeout {
                        None => DEFAULT_REQUEST_TIMEOUT,
                        Some(seconds) => {
                            let configured = Duration::from_secs(seconds);
                            if !(MIN_REQUEST_TIMEOUT..=MAX_REQUEST_TIMEOUT).contains(&configured) {
                                return Err(ConfigError::Validation(format!(
                                    "{context}.php.request_timeout must be between {} and {} seconds",
                                    MIN_REQUEST_TIMEOUT.as_secs(),
                                    MAX_REQUEST_TIMEOUT.as_secs()
                                )));
                            }
                            configured
                        }
                    };
                    let startup_timeout = match php.startup_timeout {
                        None => DEFAULT_STARTUP_TIMEOUT,
                        Some(seconds) => {
                            let configured = Duration::from_secs(seconds);
                            if !(MIN_STARTUP_TIMEOUT..=MAX_STARTUP_TIMEOUT).contains(&configured) {
                                return Err(ConfigError::Validation(format!(
                                    "{context}.php.startup_timeout must be between {} and {} seconds",
                                    MIN_STARTUP_TIMEOUT.as_secs(),
                                    MAX_STARTUP_TIMEOUT.as_secs()
                                )));
                            }
                            configured
                        }
                    };
                    if php.max_requests == Some(0) {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.max_requests must be at least 1 when configured"
                        )));
                    }
                    if php.max_worker_age == Some(0) {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.max_worker_age must be at least 1 second when configured"
                        )));
                    }
                    if let Some(bytes) = php.max_worker_memory {
                        if !cfg!(any(target_os = "linux", windows)) {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.max_worker_memory is supported only on Linux and Windows"
                            )));
                        }
                        if !(MIN_WORKER_MEMORY..=MAX_WORKER_MEMORY).contains(&bytes) {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.max_worker_memory must be between {MIN_WORKER_MEMORY} and {MAX_WORKER_MEMORY} bytes"
                            )));
                        }
                    }
                    if php
                        .slow_request_ms
                        .is_some_and(|value| !(1..=MAX_SLOW_REQUEST_MS).contains(&value))
                    {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.slow_request_ms must be between 1 and {MAX_SLOW_REQUEST_MS}"
                        )));
                    }
                    if php.max_idle_time == Some(0) {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.max_idle_time must be at least 1 second when configured"
                        )));
                    }
                    if php
                        .sendfile_root
                        .as_ref()
                        .is_some_and(|root| root.as_os_str().is_empty())
                    {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.sendfile_root must not be empty"
                        )));
                    }
                    for name in php.env.keys() {
                        if name.is_empty() {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.env has an empty variable name"
                            )));
                        }
                        if name.contains('=') || name.contains('\0') {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.env name {name:?} must not contain \"=\" or NUL"
                            )));
                        }
                        if name == crate::php_worker::MAX_RESPONSE_SIZE_ENV {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.env must not set {name}; use {context}.php.max_response_size"
                            )));
                        }
                        if name == crate::php_worker::RESPOND_BEFORE_CLEANUP_ENV {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.env must not set {name}; use {context}.php.respond_before_cleanup"
                            )));
                        }
                        if name == crate::php_worker::PREFORK_ENV {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.env must not set {name}; use {context}.php.prefork"
                            )));
                        }
                    }
                    let max_response_size = match php.max_response_size {
                        None => crate::php_worker::DEFAULT_MAX_RESPONSE_SIZE,
                        Some(size)
                            if (MIN_PHP_MAX_RESPONSE_SIZE..=MAX_PHP_MAX_RESPONSE_SIZE)
                                .contains(&size) =>
                        {
                            usize::try_from(size).map_err(|_| {
                                ConfigError::Validation(format!(
                                    "{context}.php.max_response_size {size} does not fit this platform"
                                ))
                            })?
                        }
                        Some(_) => {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.max_response_size must be between {MIN_PHP_MAX_RESPONSE_SIZE} and {MAX_PHP_MAX_RESPONSE_SIZE} bytes"
                            )));
                        }
                    };
                    let max_request_body = match php.max_request_body {
                        None => crate::php_worker::MAX_REQUEST_BODY,
                        Some(size)
                            if (crate::php_worker::MIN_CONFIGURABLE_REQUEST_BODY as u64
                                ..=crate::php_worker::MAX_CONFIGURABLE_REQUEST_BODY as u64)
                                .contains(&size) =>
                        {
                            // Within 6 MiB, so it fits every platform.
                            size as usize
                        }
                        Some(_) => {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.max_request_body must be between {} and {} bytes",
                                crate::php_worker::MIN_CONFIGURABLE_REQUEST_BODY,
                                crate::php_worker::MAX_CONFIGURABLE_REQUEST_BODY
                            )));
                        }
                    };
                    // A body is charged to the memory budget before it is read,
                    // so one larger than the whole budget could never be admitted.
                    if http_limits.max_body_memory != 0
                        && max_request_body > http_limits.max_body_memory
                    {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.max_request_body {max_request_body} is larger than server.max_body_memory {}",
                            http_limits.max_body_memory
                        )));
                    }
                    for (name, value) in &php.env {
                        if value.contains('\0') {
                            return Err(ConfigError::Validation(format!(
                                "{context}.php.env[{name:?}] must not contain NUL"
                            )));
                        }
                    }
                    if php.prefork && !cfg!(target_os = "linux") {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php.prefork is supported only on Linux"
                        )));
                    }
                    ValidatedHandler::PhpWorker {
                        executable: resolve_path(base_directory, php.executable),
                        script: resolve_path(base_directory, php.script),
                        sizing: Box::new(sizing),
                        queue_capacity,
                        queue_follows_workers: php.queue_capacity.is_none(),
                        request_timeout,
                        startup_timeout,
                        max_requests: php.max_requests,
                        max_worker_age: php.max_worker_age.map(Duration::from_secs),
                        max_worker_memory: php.max_worker_memory,
                        max_idle_time: php.max_idle_time.map(Duration::from_secs),
                        slow_request: php.slow_request_ms.map(Duration::from_millis),
                        env: php.env,
                        respond_before_cleanup: php.respond_before_cleanup,
                        max_response_size,
                        max_request_body,
                        prefork: php.prefork,
                        sendfile_root: php
                            .sendfile_root
                            .map(|root| resolve_path(base_directory, root)),
                    }
                }
                "proxy" => {
                    if location.root.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.root is not valid for handler \"proxy\""
                        )));
                    }
                    if location.php.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php is not valid for handler \"proxy\""
                        )));
                    }
                    let proxy = location.proxy.ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "{context}.proxy is required for handler \"proxy\""
                        ))
                    })?;
                    validate_proxy(proxy, &context, http_limits.max_connections)?
                }
                "fastcgi" => {
                    if location.php.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.php is not valid for handler \"fastcgi\""
                        )));
                    }
                    if location.proxy.is_some() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.proxy is not valid for handler \"fastcgi\""
                        )));
                    }
                    let root = location.root.ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "{context}.root is required for handler \"fastcgi\""
                        ))
                    })?;
                    if root.as_os_str().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "{context}.root must not be empty"
                        )));
                    }
                    let resolved_root = if root.is_absolute() {
                        root
                    } else {
                        base_directory.join(root)
                    };
                    let fastcgi = location.fastcgi.ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "{context}.fastcgi is required for handler \"fastcgi\""
                        ))
                    })?;
                    validate_fastcgi(fastcgi, resolved_root, &context)?
                }
                handler => {
                    return Err(ConfigError::Validation(format!(
                        "{context}.handler {handler:?} is unknown; expected \"static\", \"not_found\", \"php_worker\", \"proxy\", \"fastcgi\", or \"redirect\""
                    )));
                }
            };
            locations.push(ValidatedLocation {
                path,
                handler,
                compression,
                compress_cache,
                headers,
            });
        }

        hosts.push(ValidatedHost {
            name: host.name,
            aliases: host.aliases,
            access,
            locations,
        });
    }
    Ok(ValidatedConfig {
        listen,
        tls,
        http_limits,
        threads: raw.server.threads,
        control,
        access_log,
        admin,
        log,
        request_id,
        cleartext_redirect,
        default_host,
        hosts,
    })
}

/// Longest Unix domain socket path `connect` accepts, excluding the NUL:
/// `sun_path` holds 108 bytes on Linux and 104 on the BSDs and macOS.
#[cfg(target_os = "linux")]
const UNIX_SOCKET_PATH_MAX: usize = 107;
#[cfg(all(unix, not(target_os = "linux")))]
const UNIX_SOCKET_PATH_MAX: usize = 103;

/// One `fastcgi.servers` entry: a numeric `ip:port`, or `unix:/absolute/path`
/// on Unix. Names are not resolved, so validation never touches the network.
fn fastcgi_address(
    server: &str,
    field: &str,
) -> Result<crate::fastcgi::FastCgiAddress, ConfigError> {
    if let Some(path) = server.strip_prefix("unix:") {
        #[cfg(unix)]
        {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err(ConfigError::Validation(format!(
                    "{field} {server:?} must name an absolute socket path"
                )));
            }
            if path.as_os_str().len() > UNIX_SOCKET_PATH_MAX {
                return Err(ConfigError::Validation(format!(
                    "{field} {server:?} is longer than the {UNIX_SOCKET_PATH_MAX} bytes a Unix socket path allows"
                )));
            }
            return Ok(crate::fastcgi::FastCgiAddress::Unix(path));
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            return Err(ConfigError::Validation(format!(
                "{field} {server:?}: Unix domain sockets are supported only on Unix; use a numeric ip:port"
            )));
        }
    }
    let address = server.parse::<SocketAddr>().map_err(|error| {
        ConfigError::Validation(format!(
            "{field} {server:?} is not a numeric IP socket address or unix:/path: {error}"
        ))
    })?;
    if address.port() == 0 {
        return Err(ConfigError::Validation(format!(
            "{field} {server:?} must name a port"
        )));
    }
    Ok(crate::fastcgi::FastCgiAddress::Tcp(address))
}

/// Validates a `fastcgi` location without touching the filesystem or the
/// network: the root is canonicalized and the servers are used only at
/// compilation and request time.
fn validate_fastcgi(
    fastcgi: RawFastCgi,
    resolved_root: PathBuf,
    context: &str,
) -> Result<ValidatedHandler, ConfigError> {
    if fastcgi.servers.is_empty() || fastcgi.servers.len() > FASTCGI_MAX_SERVERS {
        return Err(ConfigError::Validation(format!(
            "{context}.fastcgi.servers must list between 1 and {FASTCGI_MAX_SERVERS} addresses"
        )));
    }
    let mut servers = Vec::with_capacity(fastcgi.servers.len());
    for (index, server) in fastcgi.servers.iter().enumerate() {
        let field = format!("{context}.fastcgi.servers[{index}]");
        let address = fastcgi_address(server, &field)?;
        if servers.contains(&address) {
            return Err(ConfigError::Validation(format!(
                "{field} {server:?} is listed twice"
            )));
        }
        servers.push(address);
    }
    let concurrency = fastcgi.concurrency.unwrap_or(1);
    if !(1..=FASTCGI_MAX_CONCURRENCY).contains(&concurrency) {
        return Err(ConfigError::Validation(format!(
            "{context}.fastcgi.concurrency must be between 1 and {FASTCGI_MAX_CONCURRENCY}"
        )));
    }
    let index = fastcgi
        .index
        .unwrap_or_else(|| FASTCGI_DEFAULT_INDEX.to_owned());
    let plain_segments = !index.is_empty()
        && !index.starts_with('/')
        && index.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && !segment.contains(['\\', ':', '\0'])
        });
    let script = index.len() > 4 && index[index.len() - 4..].eq_ignore_ascii_case(".php");
    if !plain_segments || !script {
        return Err(ConfigError::Validation(format!(
            "{context}.fastcgi.index {index:?} must be a relative path to a .php script inside the root"
        )));
    }
    let seconds = |value: Option<u64>, default: Duration, name: &str| match value {
        None => Ok(default),
        Some(value @ 1..=3600) => Ok(Duration::from_secs(value)),
        Some(_) => Err(ConfigError::Validation(format!(
            "{context}.fastcgi.{name} must be between 1 and 3600 seconds"
        ))),
    };
    Ok(ValidatedHandler::FastCgi {
        resolved_root,
        servers,
        concurrency,
        index,
        connect_timeout: seconds(
            fastcgi.connect_timeout,
            FASTCGI_DEFAULT_CONNECT_TIMEOUT,
            "connect_timeout",
        )?,
        response_timeout: seconds(
            fastcgi.response_timeout,
            FASTCGI_DEFAULT_RESPONSE_TIMEOUT,
            "response_timeout",
        )?,
        keep_connections: fastcgi.keep_connections.unwrap_or(true),
        resolve_cache: match fastcgi.resolve_cache {
            None => FASTCGI_DEFAULT_RESOLVE_CACHE,
            Some(value @ 0..=FASTCGI_MAX_RESOLVE_CACHE_SECONDS) => Duration::from_secs(value),
            Some(_) => {
                return Err(ConfigError::Validation(format!(
                    "{context}.fastcgi.resolve_cache must be between 0 and {FASTCGI_MAX_RESOLVE_CACHE_SECONDS} seconds"
                )));
            }
        },
    })
}

fn parse_listen(listen: &str, field: &str) -> Result<SocketAddr, ConfigError> {
    listen.parse::<SocketAddr>().map_err(|error| {
        ConfigError::Validation(format!(
            "{field} {listen:?} is not a numeric IP socket address: {error}"
        ))
    })
}

/// Validates `[server.tls]` without reading any file. Loading and checking
/// the certificates is compilation, which happens before any socket is bound.
fn validate_tls(tls: RawTls, base_directory: &Path) -> Result<TlsSource, ConfigError> {
    let listen = parse_listen(&tls.listen, "server.tls.listen")?;
    let handshake_timeout = match tls.handshake_timeout {
        None => DEFAULT_HANDSHAKE_TIMEOUT,
        Some(seconds) if (1..=MAX_HANDSHAKE_TIMEOUT.as_secs()).contains(&seconds) => {
            Duration::from_secs(seconds)
        }
        Some(_) => {
            return Err(ConfigError::Validation(format!(
                "server.tls.handshake_timeout must be between 1 and {} seconds",
                MAX_HANDSHAKE_TIMEOUT.as_secs()
            )));
        }
    };
    if tls.certificates.is_empty() {
        return Err(ConfigError::Validation(
            "server.tls.certificates must contain at least one certificate".to_owned(),
        ));
    }
    let mut seen = HashMap::<TlsName, String>::new();
    let mut default = None::<String>;
    let mut certificates = Vec::with_capacity(tls.certificates.len());
    for (index, certificate) in tls.certificates.into_iter().enumerate() {
        let field = format!("server.tls.certificates[{index}]");
        for (path, name) in [(&certificate.cert, "cert"), (&certificate.key, "key")] {
            if path.as_os_str().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "{field}.{name} must not be empty"
                )));
            }
        }
        if certificate.names.is_empty() {
            return Err(ConfigError::Validation(format!(
                "{field}.names must contain at least one name"
            )));
        }
        let mut names = Vec::with_capacity(certificate.names.len());
        for (name_index, name) in certificate.names.iter().enumerate() {
            let name_field = format!("{field}.names[{name_index}]");
            let parsed = TlsName::parse(name).map_err(|reason| {
                ConfigError::Validation(format!("{name_field} {name:?} {reason}"))
            })?;
            if let Some(prior) = seen.insert(parsed.clone(), name_field.clone()) {
                return Err(ConfigError::Validation(format!(
                    "{name_field} {name:?} duplicates {prior}"
                )));
            }
            names.push(parsed);
        }
        if certificate.default
            && let Some(prior) = default.replace(field.clone())
        {
            return Err(ConfigError::Validation(format!(
                "{field}.default conflicts with {prior}.default; at most one certificate is the default"
            )));
        }
        certificates.push(CertificateSource {
            cert: resolve_path(base_directory, certificate.cert),
            key: resolve_path(base_directory, certificate.key),
            names,
            default: certificate.default,
            ocsp: match certificate.ocsp {
                Some(path) if path.as_os_str().is_empty() => {
                    return Err(ConfigError::Validation(format!(
                        "{field}.ocsp must not be empty"
                    )));
                }
                path => path.map(|path| resolve_path(base_directory, path)),
            },
            field,
        });
    }
    let min_version = match tls.min_version.as_deref() {
        None | Some("1.2") => crate::tls::MinVersion::Tls12,
        Some("1.3") => crate::tls::MinVersion::Tls13,
        Some(other) => {
            return Err(ConfigError::Validation(format!(
                "server.tls.min_version must be \"1.2\" or \"1.3\", got {other:?}"
            )));
        }
    };
    let session_cache = match tls.session_cache {
        None => crate::tls::DEFAULT_SESSION_CACHE,
        Some(size) if size <= crate::tls::MAX_SESSION_CACHE => size,
        Some(_) => {
            return Err(ConfigError::Validation(format!(
                "server.tls.session_cache must be between 0 and {}",
                crate::tls::MAX_SESSION_CACHE
            )));
        }
    };
    let client_ca = match tls.client_auth {
        None => None,
        Some(auth) if auth.ca.as_os_str().is_empty() => {
            return Err(ConfigError::Validation(
                "server.tls.client_auth.ca must not be empty".to_owned(),
            ));
        }
        Some(auth) => Some(resolve_path(base_directory, auth.ca)),
    };
    Ok(TlsSource {
        listen,
        handshake_timeout,
        http2: tls.http2,
        http3: tls.http3,
        options: crate::tls::TlsOptions {
            min_version,
            session_cache,
            session_tickets: tls.session_tickets,
            client_ca,
        },
        certificates,
    })
}

/// Parses one `http://host[:port]` upstream into `(host, port, authority)`.
fn parse_upstream(upstream: &str, field: &str) -> Result<(String, u16, String), ConfigError> {
    let invalid = |reason: &str| ConfigError::Validation(format!("{field} {upstream:?} {reason}"));
    let uri = upstream
        .parse::<hyper::Uri>()
        .map_err(|error| invalid(&format!("is not a valid URL: {error}")))?;
    match uri.scheme_str() {
        Some("http") => {}
        Some("https") => {
            return Err(invalid(
                "uses https; TLS upstreams are not supported, only http://host:port",
            ));
        }
        _ => return Err(invalid("must be an absolute http:// URL")),
    }
    let authority = uri
        .authority()
        .ok_or_else(|| invalid("has no host"))?
        .clone();
    if authority.as_str().contains('@') {
        return Err(invalid("must not contain user information"));
    }
    // One endpoint, forwarded verbatim: a path would imply prefix rewriting,
    // which v1 deliberately does not do.
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err(invalid(
            "must not have a path or query; the request path is forwarded unchanged",
        ));
    }
    let host = authority.host();
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return Err(invalid("has no host"));
    }
    // `http::uri::Authority` accepts an explicit non-numeric or out-of-range
    // port but reports it as `None`. Do not silently connect to port 80 while
    // retaining that invalid authority in the upstream Host header.
    let port = match authority.as_str().strip_prefix(authority.host()) {
        Some("") => 80,
        Some(suffix) if suffix.starts_with(':') => authority
            .port_u16()
            .ok_or_else(|| invalid("has an invalid port"))?,
        _ => return Err(invalid("has an invalid authority")),
    };
    if port == 0 {
        return Err(invalid("must not use port 0"));
    }
    Ok((host.to_owned(), port, authority.as_str().to_owned()))
}

fn validate_proxy(
    proxy: RawProxy,
    context: &str,
    max_connections: usize,
) -> Result<ValidatedHandler, ConfigError> {
    let (endpoints, fail_timeout) = match (&proxy.upstream, &proxy.upstreams) {
        (Some(upstream), None) => {
            if proxy.fail_timeout.is_some() {
                return Err(ConfigError::Validation(format!(
                    "{context}.proxy.fail_timeout is set but there is only one upstream; it needs upstreams"
                )));
            }
            (
                vec![parse_upstream(
                    upstream,
                    &format!("{context}.proxy.upstream"),
                )?],
                DEFAULT_FAIL_TIMEOUT,
            )
        }
        (None, Some(upstreams)) => {
            if upstreams.is_empty() || upstreams.len() > MAX_UPSTREAMS {
                return Err(ConfigError::Validation(format!(
                    "{context}.proxy.upstreams must list between 1 and {MAX_UPSTREAMS} upstreams"
                )));
            }
            let mut endpoints = Vec::with_capacity(upstreams.len());
            for (index, upstream) in upstreams.iter().enumerate() {
                let endpoint =
                    parse_upstream(upstream, &format!("{context}.proxy.upstreams[{index}]"))?;
                if endpoints
                    .iter()
                    .any(|(host, port, _): &(String, u16, String)| {
                        host.eq_ignore_ascii_case(&endpoint.0) && *port == endpoint.1
                    })
                {
                    return Err(ConfigError::Validation(format!(
                        "{context}.proxy.upstreams[{index}] {upstream:?} is listed twice"
                    )));
                }
                endpoints.push(endpoint);
            }
            let fail_timeout = match proxy.fail_timeout {
                None => DEFAULT_FAIL_TIMEOUT,
                Some(seconds) if (1..=MAX_FAIL_TIMEOUT_SECONDS).contains(&seconds) => {
                    Duration::from_secs(seconds)
                }
                Some(_) => {
                    return Err(ConfigError::Validation(format!(
                        "{context}.proxy.fail_timeout must be between 1 and {MAX_FAIL_TIMEOUT_SECONDS} seconds"
                    )));
                }
            };
            (endpoints, fail_timeout)
        }
        (Some(_), Some(_)) => {
            return Err(ConfigError::Validation(format!(
                "{context}.proxy sets both upstream and upstreams; use one"
            )));
        }
        (None, None) => {
            return Err(ConfigError::Validation(format!(
                "{context}.proxy needs upstream or upstreams"
            )));
        }
    };
    let seconds = |value: Option<u64>, default: Duration, name: &str| match value {
        None => Ok(default),
        Some(seconds) if (1..=MAX_PROXY_TIMEOUT_SECONDS).contains(&seconds) => {
            Ok(Duration::from_secs(seconds))
        }
        Some(_) => Err(ConfigError::Validation(format!(
            "{context}.proxy.{name} must be between 1 and {MAX_PROXY_TIMEOUT_SECONDS} seconds"
        ))),
    };
    let connect_timeout = seconds(
        proxy.connect_timeout,
        DEFAULT_CONNECT_TIMEOUT,
        "connect_timeout",
    )?;
    let response_header_timeout = seconds(
        proxy.response_header_timeout,
        DEFAULT_RESPONSE_HEADER_TIMEOUT,
        "response_header_timeout",
    )?;
    let progress_timeout = seconds(
        proxy.progress_timeout,
        DEFAULT_PROGRESS_TIMEOUT,
        "progress_timeout",
    )?;
    let idle_timeout = seconds(proxy.idle_timeout, DEFAULT_IDLE_TIMEOUT, "idle_timeout")?;
    let max_idle = proxy.max_idle.unwrap_or(DEFAULT_MAX_IDLE);
    if max_idle > MAX_IDLE_LIMIT {
        return Err(ConfigError::Validation(format!(
            "{context}.proxy.max_idle must be between 0 and {MAX_IDLE_LIMIT}"
        )));
    }
    let websocket = proxy.websocket.unwrap_or(false);
    let websocket_idle_timeout = match proxy.websocket_idle_timeout {
        None => DEFAULT_WEBSOCKET_IDLE_TIMEOUT,
        Some(seconds) if (1..=MAX_WEBSOCKET_IDLE_SECONDS).contains(&seconds) => {
            if !websocket {
                return Err(ConfigError::Validation(format!(
                    "{context}.proxy.websocket_idle_timeout is set but websocket is not enabled"
                )));
            }
            Duration::from_secs(seconds)
        }
        Some(_) => {
            return Err(ConfigError::Validation(format!(
                "{context}.proxy.websocket_idle_timeout must be between 1 and {MAX_WEBSOCKET_IDLE_SECONDS} seconds"
            )));
        }
    };
    let websocket_max_connections = match proxy.websocket_max_connections {
        None => None,
        Some(limit) => {
            if !websocket {
                return Err(ConfigError::Validation(format!(
                    "{context}.proxy.websocket_max_connections is set but websocket is not enabled"
                )));
            }
            if limit == 0 || limit > max_connections {
                return Err(ConfigError::Validation(format!(
                    "{context}.proxy.websocket_max_connections must be between 1 and server.max_connections ({max_connections})"
                )));
            }
            Some(limit)
        }
    };
    let health = match proxy.health_check {
        None => None,
        Some(_) if proxy.upstreams.is_none() => {
            return Err(ConfigError::Validation(format!(
                "{context}.proxy.health_check is set but there is only one upstream; it needs upstreams"
            )));
        }
        Some(raw) => Some(validate_health_check(raw, context)?),
    };
    Ok(ValidatedHandler::Proxy {
        endpoints,
        fail_timeout,
        health,
        connect_timeout,
        response_header_timeout,
        progress_timeout,
        idle_timeout,
        max_idle,
        preserve_host: proxy.preserve_host.unwrap_or(true),
        websocket,
        websocket_idle_timeout,
        websocket_max_connections,
    })
}

fn validate_health_check(raw: RawHealthCheck, context: &str) -> Result<HealthCheck, ConfigError> {
    let field = format!("{context}.proxy.health_check");
    // Origin form only: it is written verbatim into the probe's request line.
    let valid_path = raw.path.starts_with('/')
        && raw.path.len() <= 1_024
        && !raw.path.contains('#')
        && raw.path.parse::<hyper::http::uri::PathAndQuery>().is_ok()
        && raw.path.bytes().all(|byte| byte.is_ascii_graphic());
    if !valid_path {
        return Err(ConfigError::Validation(format!(
            "{field}.path {:?} must be an origin-form path such as \"/health\": it starts with /, holds no spaces, control characters or fragment, and is at most 1024 bytes",
            raw.path
        )));
    }
    let seconds = |value: Option<u64>, default: Duration, name: &str| match value {
        None => Ok(default),
        Some(seconds) if (1..=MAX_HEALTH_SECONDS).contains(&seconds) => {
            Ok(Duration::from_secs(seconds))
        }
        Some(_) => Err(ConfigError::Validation(format!(
            "{field}.{name} must be between 1 and {MAX_HEALTH_SECONDS} seconds"
        ))),
    };
    let count = |value: Option<u32>, default: u32, name: &str| match value {
        None => Ok(default),
        Some(count) if (1..=MAX_HEALTH_COUNT).contains(&count) => Ok(count),
        Some(_) => Err(ConfigError::Validation(format!(
            "{field}.{name} must be between 1 and {MAX_HEALTH_COUNT}"
        ))),
    };
    let interval = seconds(raw.interval, DEFAULT_HEALTH_INTERVAL, "interval")?;
    let timeout = seconds(raw.timeout, DEFAULT_HEALTH_TIMEOUT, "timeout")?;
    if timeout > interval {
        return Err(ConfigError::Validation(format!(
            "{field}.timeout must not be longer than {field}.interval"
        )));
    }
    Ok(HealthCheck {
        path: raw.path,
        interval,
        timeout,
        fails: count(raw.fails, DEFAULT_HEALTH_FAILS, "fails")?,
        passes: count(raw.passes, DEFAULT_HEALTH_PASSES, "passes")?,
    })
}

/// Resolves an upstream once, at startup. The first address wins and is
/// printed at startup; there is no re-resolution and no fallback address.
fn resolve_upstream(host: &str, port: u16, field: &str) -> Result<SocketAddr, ConfigError> {
    use std::net::ToSocketAddrs;
    let mut addresses = (host, port).to_socket_addrs().map_err(|error| {
        ConfigError::Compile(format!("{field} host {host:?} cannot be resolved: {error}"))
    })?;
    addresses.next().ok_or_else(|| {
        ConfigError::Compile(format!("{field} host {host:?} resolved to no address"))
    })
}

fn resolve_path(base_directory: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base_directory.join(path)
    }
}

fn validate_hostname_field(hostname: &str, field: &str) -> Result<(), ConfigError> {
    if hostname.contains(':') {
        return Err(ConfigError::Validation(format!(
            "{field} {hostname:?} must not contain a port"
        )));
    }
    if !valid_hostname(hostname) {
        return Err(ConfigError::Validation(format!(
            "{field} {hostname:?} is not a valid hostname"
        )));
    }
    Ok(())
}

fn register_hostname(
    names: &mut HashMap<String, HostnameRole>,
    hostname: &str,
    role: HostnameRole,
    field: &str,
) -> Result<(), ConfigError> {
    let normalized = hostname.to_ascii_lowercase();
    if let Some(existing) = names.insert(normalized, role) {
        let prior = match existing {
            HostnameRole::Primary(host) => format!("hosts[{host}].name"),
            HostnameRole::Alias { host, alias } => {
                format!("hosts[{host}].aliases[{alias}]")
            }
        };
        return Err(ConfigError::Validation(format!(
            "{field} {hostname:?} collides case-insensitively with {prior}"
        )));
    }
    Ok(())
}

/// Only the configuration profiling bench compiles a validated configuration
/// without a source file.
#[cfg(feature = "profiling")]
pub(crate) fn compile_validated(validated: ValidatedConfig) -> Result<RuntimeConfig, ConfigError> {
    compile_validated_from(validated, ConfigSelection::BuiltIn, None)
}

pub(crate) fn compile_validated_from(
    validated: ValidatedConfig,
    source: ConfigSelection,
    carry: Option<&RuntimeConfig>,
) -> Result<RuntimeConfig, ConfigError> {
    let mut identity = ReloadIdentity::from_validated(&validated);
    // Refused before anything is built, so a configuration that needs a
    // restart costs the serving generation nothing at all.
    if let Some(previous) = carry
        && let Some(reason) = previous.identity.refuse_process_change(&identity)
    {
        return Err(ConfigError::Reload(reason));
    }
    let tls = match carry {
        // The identity above proved the TLS section identical, so the serving
        // listener is carried with its certificate generation and its
        // handshake counters intact. Certificate *contents* are reloaded by
        // the separate transactional certificate reload.
        Some(previous) => previous.tls.clone(),
        None => validated
            .tls
            .map(|source| TlsListener::compile(source).map(Arc::new))
            .transpose()
            .map_err(ConfigError::Compile)?,
    };
    let mut virtual_hosts = Vec::new();
    let mut php_pools = Vec::new();
    let mut php_sizing = Vec::new();
    let mut upstreams = Vec::new();
    let mut fastcgi_backends = Vec::new();
    let mut redirects = Vec::new();
    // One budget for the whole process. Every PHP pool shares it, because the
    // resource it protects is this process's memory, not a pool's queue.
    let body_budget = BodyBudget::new(validated.http_limits.max_body_memory());
    for (host_index, host) in validated.hosts.into_iter().enumerate() {
        let mut locations = Vec::with_capacity(host.locations.len());
        for (location_index, location) in host.locations.into_iter().enumerate() {
            let label = format!("{}{}", host.name, location.path);
            let handler = match location.handler {
                ValidatedHandler::Redirect(redirect) => {
                    redirects.push((label, redirect.description()));
                    Handler::redirect(redirect)
                }
                ValidatedHandler::Static {
                    resolved_root,
                    io,
                    precompressed,
                } => {
                    let canonical_root = canonical_directory(
                        &resolved_root,
                        &format!(
                            "hosts[{host_index}] ({:?}).locations[{location_index}].root",
                            host.name
                        ),
                    )?;
                    Handler::static_files_with_options(
                        Arc::new(canonical_root),
                        Arc::clone(&host.access),
                        io,
                        precompressed,
                    )
                }
                ValidatedHandler::FastCgi {
                    resolved_root,
                    servers,
                    concurrency,
                    index,
                    connect_timeout,
                    response_timeout,
                    keep_connections,
                    resolve_cache,
                } => {
                    let document_root = canonical_directory(
                        &resolved_root,
                        &format!(
                            "hosts[{host_index}] ({:?}).locations[{location_index}].root",
                            host.name
                        ),
                    )?;
                    let label = format!("{}{}", host.name, location.path);
                    let fingerprint = format!(
                        "{}|{index:?}|{servers:?}|{concurrency}|{connect_timeout:?}|{response_timeout:?}|{keep_connections}|{resolve_cache:?}",
                        document_root.display()
                    );
                    identity.fastcgi.insert(label.clone(), fingerprint.clone());
                    let backend = match carry {
                        Some(previous) => carried(
                            previous.fastcgi_backend(&label),
                            &previous.identity.fastcgi,
                            &label,
                            &fingerprint,
                            "fastcgi endpoint",
                        )?,
                        None => FastCgiBackend::new(FastCgiConfig {
                            label: Arc::from(label.as_str()),
                            document_root,
                            index,
                            servers,
                            concurrency,
                            connect_timeout,
                            response_timeout,
                            keep_connections,
                            resolve_cache,
                        }),
                    };
                    fastcgi_backends.push(Arc::clone(&backend));
                    Handler::fastcgi_with_access(backend, Arc::clone(&host.access))
                }
                ValidatedHandler::NotFound => Handler::not_found(),
                ValidatedHandler::PhpWorker {
                    executable,
                    script,
                    sizing,
                    queue_capacity,
                    queue_follows_workers,
                    request_timeout,
                    startup_timeout,
                    max_requests,
                    max_worker_age,
                    max_worker_memory,
                    max_idle_time,
                    slow_request,
                    env,
                    respond_before_cleanup,
                    max_response_size,
                    max_request_body,
                    prefork,
                    sendfile_root,
                } => {
                    // Outside the pool's fingerprint: it changes what the
                    // handler does with a response, not the workers, so a
                    // reload may change it without replacing the pool.
                    let sendfile = sendfile_root
                        .map(|configured| {
                            canonical_directory(
                                &configured,
                                &format!(
                                    "hosts[{host_index}] ({:?}).locations[{location_index}].php.sendfile_root",
                                    host.name
                                ),
                            )
                            .map(|root| {
                                Arc::new(Sendfile::new(root, configured, Arc::clone(&host.access)))
                            })
                        })
                        .transpose()?;
                    let executable = canonical_file(
                        &executable,
                        &format!(
                            "hosts[{host_index}] ({:?}).locations[{location_index}].php.executable",
                            host.name
                        ),
                    )?;
                    let script = canonical_file(
                        &script,
                        &format!(
                            "hosts[{host_index}] ({:?}).locations[{location_index}].php.script",
                            host.name
                        ),
                    )?;
                    // Host and location together, so the label stays unique
                    // once more than one pool can exist, and matches strings
                    // the operator already wrote in their configuration.
                    let label: Arc<str> =
                        Arc::from(format!("{}{}", host.name, location.path).as_str());
                    // `"auto"` is compared as written: the count it gave at
                    // start holds until a restart, so a container whose
                    // limits were changed since can still reload.
                    let automatic = sizing.setting == WorkersSetting::Auto;
                    let size = match (automatic, queue_follows_workers) {
                        (true, true) => "auto|auto".to_owned(),
                        (true, false) => format!("auto|{queue_capacity}"),
                        (false, _) => format!("{}|{queue_capacity}", sizing.workers),
                    };
                    let memory_limit = sizing
                        .memory_limit
                        .as_ref()
                        .map(|limit| Arc::<str>::from(limit.as_str()));
                    let opcache = sizing.opcache;
                    let fingerprint = format!(
                        "{}|{}|{size}|{memory_limit:?}|{opcache:?}|{request_timeout:?}|{startup_timeout:?}|{max_requests:?}|{max_worker_age:?}|{max_worker_memory:?}|{max_idle_time:?}|{slow_request:?}|{env:?}|{respond_before_cleanup}|{max_response_size}|{max_request_body}|{prefork}",
                        executable.display(),
                        script.display()
                    );
                    identity
                        .pools
                        .insert(label.to_string(), fingerprint.clone());
                    let pool = match carry {
                        Some(previous) => carried(
                            previous.php_worker_pool(&label),
                            &previous.identity.pools,
                            &label,
                            &fingerprint,
                            "php pool",
                        )?,
                        None => Arc::new(PhpWorkerPool::new(PhpWorkerPoolConfig {
                            worker: PhpWorkerConfig {
                                executable,
                                script,
                                env,
                                respond_before_cleanup,
                                max_response_size,
                                max_request_body,
                                prefork,
                                memory_limit,
                                opcache: PoolOpcache::new(opcache),
                            },
                            label,
                            workers: sizing.workers,
                            queue_capacity,
                            request_timeout,
                            startup_timeout,
                            max_requests,
                            max_worker_age,
                            max_worker_memory,
                            max_idle_time,
                            slow_request,
                            body_budget: Arc::clone(&body_budget),
                        })),
                    };
                    php_pools.push(Arc::clone(&pool));
                    php_sizing.push(*sizing);
                    Handler::php_worker_with_sendfile(pool, sendfile)
                }
                ValidatedHandler::Proxy {
                    endpoints,
                    fail_timeout,
                    connect_timeout,
                    response_header_timeout,
                    progress_timeout,
                    idle_timeout,
                    max_idle,
                    preserve_host,
                    websocket,
                    websocket_idle_timeout,
                    websocket_max_connections,
                    health,
                } => {
                    let several = endpoints.len() > 1;
                    let location_label = format!("{}{}", host.name, location.path);
                    let mut members = Vec::with_capacity(endpoints.len());
                    for (index, (upstream_host, upstream_port, authority)) in
                        endpoints.into_iter().enumerate()
                    {
                        let field = if several {
                            format!(
                                "hosts[{host_index}] ({:?}).locations[{location_index}].proxy.upstreams[{index}]",
                                host.name
                            )
                        } else {
                            format!(
                                "hosts[{host_index}] ({:?}).locations[{location_index}].proxy.upstream",
                                host.name
                            )
                        };
                        let address = resolve_upstream(&upstream_host, upstream_port, &field)?;
                        let authority =
                            hyper::header::HeaderValue::from_str(&authority).map_err(|error| {
                                ConfigError::Compile(format!("{field} authority: {error}"))
                            })?;
                        // One upstream keeps the location's own label, so
                        // existing dashboards see no change.
                        let label = if several {
                            format!("{location_label}[{index}]")
                        } else {
                            location_label.clone()
                        };
                        let fingerprint = format!(
                            "{address}|{authority:?}|{connect_timeout:?}|{response_header_timeout:?}|{progress_timeout:?}|{idle_timeout:?}|{max_idle}|{preserve_host}|{websocket}|{websocket_idle_timeout:?}|{websocket_max_connections:?}|{health:?}"
                        );
                        identity
                            .upstreams
                            .insert(label.clone(), fingerprint.clone());
                        let upstream = match carry {
                            Some(previous) => carried(
                                previous.upstream(&label),
                                &previous.identity.upstreams,
                                &label,
                                &fingerprint,
                                "proxy upstream",
                            )?,
                            None => Upstream::new(ProxyConfig {
                                label: Arc::from(label.as_str()),
                                address,
                                authority,
                                connect_timeout,
                                response_header_timeout,
                                progress_timeout,
                                idle_timeout,
                                max_idle,
                                preserve_host,
                                websocket,
                                websocket_idle_timeout,
                                max_buf_size: validated.http_limits.http1_max_buffer_size(),
                                health: health.clone(),
                            }),
                        };
                        upstreams.push(Arc::clone(&upstream));
                        members.push(upstream);
                    }
                    Handler::proxy_group(UpstreamGroup::with_websocket_limit(
                        members,
                        fail_timeout,
                        websocket_max_connections,
                    ))
                }
            };
            let handler = match location.compression {
                Some(compression) => {
                    Handler::compressed_with_cache(handler, compression, location.compress_cache)
                }
                None => handler,
            };
            let handler = match location.headers {
                Some(headers) => Handler::with_headers(handler, headers),
                None => handler,
            };
            locations.push((location.path, handler));
        }
        let location_refs = locations
            .iter()
            .map(|(path, handler)| (path.as_str(), handler.clone()))
            .collect();
        let location_router = Arc::new(
            LocationRouter::with_access(
                location_refs,
                Handler::not_found(),
                Arc::clone(&host.access),
            )
            .map_err(|error| compile_router_error(&host.name, "locations", error))?,
        );
        for hostname in
            std::iter::once(host.name.as_str()).chain(host.aliases.iter().map(String::as_str))
        {
            virtual_hosts.push(
                VirtualHost::new(hostname, Arc::clone(&location_router))
                    .map_err(|error| compile_router_error(&host.name, "hostname", error))?,
            );
        }
    }
    let router = HostRouter::new(virtual_hosts)
        .map_err(|error| ConfigError::Compile(format!("host router: {error}")))?
        .with_default_host(validated.default_host.as_deref())
        .with_cleartext_redirect(validated.cleartext_redirect);
    if let Some(previous) = carry {
        // A resource the serving generation owns and the new configuration
        // does not would have to be destroyed, which is the same decision as
        // creating one: it needs a restart, not a reload.
        for (kind, serving, published) in [
            ("php pool", &previous.identity.pools, &identity.pools),
            (
                "proxy upstream",
                &previous.identity.upstreams,
                &identity.upstreams,
            ),
            (
                "fastcgi endpoint",
                &previous.identity.fastcgi,
                &identity.fastcgi,
            ),
        ] {
            if let Some(label) = serving.keys().find(|label| !published.contains_key(*label)) {
                return Err(ConfigError::Reload(format!(
                    "{kind} {label} is no longer configured; a reload cannot retire a running \
                     resource, so restart to apply it"
                )));
            }
        }
    }
    let generation = carry.map_or(1, |previous| previous.generation + 1);
    Ok(RuntimeConfig {
        generation,
        source,
        identity,
        listen: validated.listen,
        tls,
        http_limits: validated.http_limits,
        threads: validated.threads,
        control: validated.control,
        access_log: validated.access_log,
        admin: validated.admin,
        log: validated.log,
        request_id: validated.request_id,
        router: Arc::new(router),
        php_pools,
        php_sizing,
        upstreams,
        fastcgi_backends,
        redirects,
    })
}

/// Takes a resource from the serving generation, or says why it cannot.
///
/// `existing` is the resource with this label in the serving generation and
/// `serving` its fingerprints. A label that is new, or whose settings differ,
/// means the published generation would have to build something that owns
/// operating-system state.
fn carried<T>(
    existing: Option<T>,
    serving: &BTreeMap<String, String>,
    label: &str,
    fingerprint: &str,
    kind: &str,
) -> Result<T, ConfigError> {
    match (existing, serving.get(label)) {
        (Some(resource), Some(previous)) if previous == fingerprint => Ok(resource),
        (Some(_), _) => Err(ConfigError::Reload(format!(
            "{kind} {label} changed; its settings are held by a running resource, so restart to \
             apply them"
        ))),
        (None, _) => Err(ConfigError::Reload(format!(
            "{kind} {label} is new; a reload cannot start one, so restart to apply it"
        ))),
    }
}

/// What a reload may not change in place, plus a fingerprint per resource.
///
/// A reload must never create or destroy something that owns operating-system
/// state: a listening socket, a named pipe, a log file, a PHP worker process,
/// an upstream connection pool. Those are carried from the serving generation
/// into the published one, unchanged, which is also what keeps warm PHP
/// workers warm across a reload. So every such resource is fingerprinted from
/// the settings it was built with, and a reload whose configuration disagrees
/// with the fingerprint is refused, naming the resource, rather than quietly
/// restarting it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReloadIdentity {
    listen: Option<SocketAddr>,
    tls: Option<String>,
    control: Option<String>,
    admin: Option<SocketAddr>,
    access_log: Option<String>,
    /// The log's destination and format; its level may change on reload.
    log: Option<String>,
    /// The body budget is one allocation shared by every pool, so its size is
    /// fixed for the life of the process.
    max_body_memory: usize,
    /// Buffer size is baked into each upstream's client at construction.
    http1_max_buffer_size: usize,
    /// The runtime is built once, before the first configuration is served.
    threads: Option<usize>,
    pools: BTreeMap<String, String>,
    upstreams: BTreeMap<String, String>,
    fastcgi: BTreeMap<String, String>,
}

impl ReloadIdentity {
    /// The parts that are decided before any host is walked.
    fn from_validated(validated: &ValidatedConfig) -> Self {
        Self {
            listen: validated.listen,
            tls: validated.tls.as_ref().map(fingerprint_tls),
            control: validated.control.clone(),
            admin: validated.admin.map(|admin| admin.listen()),
            access_log: validated.access_log.as_ref().map(fingerprint_access_log),
            log: validated
                .log
                .as_ref()
                .map(crate::oplog::Settings::fingerprint),
            max_body_memory: validated.http_limits.max_body_memory(),
            http1_max_buffer_size: validated.http_limits.http1_max_buffer_size(),
            threads: validated.threads,
            pools: BTreeMap::new(),
            upstreams: BTreeMap::new(),
            fastcgi: BTreeMap::new(),
        }
    }

    /// Why a reload cannot publish this configuration in place, if it cannot.
    ///
    /// Only the process-owned parts are compared here; resources are compared
    /// one at a time as they are reached, so the refusal can name the exact
    /// pool, upstream or endpoint rather than the whole section.
    fn refuse_process_change(&self, next: &Self) -> Option<String> {
        let changed = [
            (self.listen != next.listen, "server.listen"),
            (self.tls != next.tls, "server.tls"),
            (self.control != next.control, "server.control"),
            (self.admin != next.admin, "server.admin"),
            (self.access_log != next.access_log, "server.access_log"),
            (self.log != next.log, "server.log (other than level)"),
            (
                self.max_body_memory != next.max_body_memory,
                "server.max_body_memory",
            ),
            (
                self.http1_max_buffer_size != next.http1_max_buffer_size,
                "server.http1_max_buffer_size",
            ),
            (self.threads != next.threads, "server.threads"),
        ];
        changed
            .into_iter()
            .find_map(|(differs, field)| differs.then_some(field))
            .map(|field| {
                format!(
                    "{field} changed, which owns a socket, a pipe, a file or a client that a reload must not replace; restart to apply it"
                )
            })
    }
}

fn fingerprint_tls(source: &TlsSource) -> String {
    let certificates = source
        .certificates
        .iter()
        .map(|certificate| {
            format!(
                "{}:{}:{}:{:?}:{}:{}",
                certificate.field,
                certificate.cert.display(),
                certificate.key.display(),
                certificate.ocsp,
                certificate
                    .names
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
                certificate.default
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "{}|{:?}|{}|{}|{:?}|{certificates}",
        source.listen, source.handshake_timeout, source.http2, source.http3, source.options
    )
}

fn fingerprint_access_log(settings: &crate::access_log::Settings) -> String {
    format!(
        "{:?}|{}|{}|{:?}|{}",
        settings.path(),
        settings.include_query(),
        settings.queue_capacity(),
        settings.rotate_bytes(),
        settings.keep()
    )
}

/// Validates `[server.admin]`.
///
/// The address is bound in `server::run`, before workers start, so a clash
/// with another process fails startup. What is checked here is a clash an
/// operator can only have meant as a mistake: naming the address an
/// application listener already uses, which would make the administrative
/// surface and the application fight for the same socket.
fn validate_admin(
    raw: RawAdmin,
    listen: Option<SocketAddr>,
    tls: Option<&TlsSource>,
) -> Result<crate::admin::Settings, ConfigError> {
    let address: SocketAddr = raw.listen.parse().map_err(|_| {
        ConfigError::Validation(format!(
            "server.admin.listen must be host:port, got {}",
            raw.listen
        ))
    })?;
    // Port 0 asks the operating system for a free port, so two port-0
    // addresses are not the same socket and must not be read as a clash.
    let clashes = address.port() != 0
        && (Some(address) == listen || tls.map(|tls| tls.listen) == Some(address));
    if clashes {
        return Err(ConfigError::Validation(format!(
            "server.admin.listen {address} is already an application listener"
        )));
    }
    Ok(crate::admin::Settings::new(address))
}

/// Validates `[server.access_log]` without creating or opening anything.
///
/// The file is opened once at startup by `server::run`, which fails closed on
/// a path that cannot be written. Validation here is about values a
/// configuration can get wrong: an unusable queue depth, or a path that names
/// a directory that is already there.
fn validate_log(raw: RawLog, base_directory: &Path) -> Result<crate::oplog::Settings, ConfigError> {
    use crate::oplog::{Format, Level};
    let level = match raw.level.as_deref() {
        None => Level::Info,
        Some(name) => Level::parse(name).ok_or_else(|| {
            ConfigError::Validation(format!(
                "server.log.level {name:?} is not one of \"error\", \"warn\", \"info\", \"debug\""
            ))
        })?,
    };
    let format = match raw.format.as_deref() {
        None => Format::Text,
        Some(name) => Format::parse(name).ok_or_else(|| {
            ConfigError::Validation(format!(
                "server.log.format {name:?} is not \"text\" or \"json\""
            ))
        })?,
    };
    let (path, rotate_bytes, keep) = validate_log_file(
        "server.log",
        "stderr",
        raw.path,
        raw.rotate_bytes,
        raw.keep,
        base_directory,
    )?;
    Ok(crate::oplog::Settings::new(
        level,
        format,
        path,
        rotate_bytes,
        keep,
    ))
}

/// The file, rotation and retention keys shared by `server.log` and
/// `server.access_log`, checked the same way for both.
fn validate_log_file(
    section: &str,
    otherwise: &str,
    path: Option<String>,
    rotate_bytes: Option<u64>,
    keep: Option<usize>,
    base_directory: &Path,
) -> Result<(Option<PathBuf>, Option<u64>, usize), ConfigError> {
    let rotate = match rotate_bytes {
        None | Some(0) => None,
        Some(bytes) if bytes < crate::access_log::MIN_ROTATE_BYTES => {
            return Err(ConfigError::Validation(format!(
                "{section}.rotate_bytes must be 0 or at least {}",
                crate::access_log::MIN_ROTATE_BYTES
            )));
        }
        Some(bytes) => Some(bytes),
    };
    let kept = match keep {
        None => crate::access_log::DEFAULT_KEEP,
        Some(keep) if keep > crate::access_log::MAX_KEEP => {
            return Err(ConfigError::Validation(format!(
                "{section}.keep must be at most {}",
                crate::access_log::MAX_KEEP
            )));
        }
        Some(keep) => keep,
    };
    if rotate.is_none() && keep.is_some() {
        return Err(ConfigError::Validation(format!(
            "{section}.keep needs {section}.rotate_bytes"
        )));
    }
    if rotate.is_some() && path.is_none() {
        return Err(ConfigError::Validation(format!(
            "{section}.rotate_bytes needs {section}.path; {otherwise} is rotated by whoever owns it"
        )));
    }
    let path = match path {
        None => None,
        Some(path) if path.trim().is_empty() => {
            return Err(ConfigError::Validation(format!(
                "{section}.path must not be empty; omit it to log to {otherwise}"
            )));
        }
        Some(path) => {
            let resolved = resolve_path(base_directory, PathBuf::from(path));
            if resolved.is_dir() {
                return Err(ConfigError::Validation(format!(
                    "{section}.path {} is a directory",
                    resolved.display()
                )));
            }
            Some(resolved)
        }
    };
    Ok((path, rotate, kept))
}

fn validate_request_id(raw: RawRequestId) -> Result<crate::request_id::Settings, ConfigError> {
    let name = raw
        .header
        .as_deref()
        .unwrap_or(crate::request_id::DEFAULT_HEADER);
    let header = hyper::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
        ConfigError::Validation(format!(
            "server.request_id.header {name:?} is not a valid header name"
        ))
    })?;
    if crate::header_names::has_unusual_punctuation(&header) {
        return Err(ConfigError::Validation(format!(
            "server.request_id.header {name:?} may only use ASCII letters, digits and '-'"
        )));
    }
    if crate::request_id::RESERVED.contains(&header.as_str())
        || crate::header_names::is_decided_here(&header)
    {
        return Err(ConfigError::Validation(format!(
            "server.request_id.header {name:?} is a header the server itself manages"
        )));
    }
    Ok(crate::request_id::Settings::new(
        header,
        raw.trust_incoming,
        raw.response_header.unwrap_or(true),
    ))
}

fn validate_access_log(
    raw: RawAccessLog,
    base_directory: &Path,
) -> Result<crate::access_log::Settings, ConfigError> {
    use crate::access_log::{MAX_QUEUE_CAPACITY, MIN_QUEUE_CAPACITY};
    if !(MIN_QUEUE_CAPACITY..=MAX_QUEUE_CAPACITY).contains(&raw.queue_capacity) {
        return Err(ConfigError::Validation(format!(
            "server.access_log.queue_capacity must be between {MIN_QUEUE_CAPACITY} and {MAX_QUEUE_CAPACITY}"
        )));
    }
    // Keeping archives of a file that never rotates is a configuration an
    // operator cannot have meant, and silently ignoring the key would leave
    // them believing in rotation they do not have: `validate_log_file`
    // refuses it, for this log and for `server.log`.
    let (path, rotate_bytes, keep) = validate_log_file(
        "server.access_log",
        "stdout",
        raw.path,
        raw.rotate_bytes,
        raw.keep,
        base_directory,
    )?;
    Ok(crate::access_log::Settings::new(
        path,
        raw.include_query,
        raw.queue_capacity,
        rotate_bytes,
        keep,
    ))
}

/// `compress = ["zstd", "br", "gzip"]`: the encodings a location may compress
/// its responses with at request time, in the server's order of preference,
/// and `compress_min_length`, the smallest known-length body worth it.
/// Header names a location may not set: the server owns them, and setting
/// one would break framing, compression or the redirect itself.
const MANAGED_RESPONSE_HEADERS: &[&str] = &[
    "connection",
    "content-encoding",
    "content-length",
    "content-range",
    "date",
    "keep-alive",
    "location",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "vary",
];

fn validate_location_headers(
    context: &str,
    headers: &BTreeMap<String, String>,
) -> Result<crate::handler::LocationHeaders, ConfigError> {
    use hyper::header::{HeaderName, HeaderValue};
    if headers.is_empty() {
        return Err(ConfigError::Validation(format!(
            "{context}.headers lists no header; leave it out instead"
        )));
    }
    let mut out: Vec<(HeaderName, HeaderValue)> = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let parsed = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            ConfigError::Validation(format!("{context}.headers: {name:?} is not a header name"))
        })?;
        if MANAGED_RESPONSE_HEADERS.contains(&parsed.as_str()) {
            return Err(ConfigError::Validation(format!(
                "{context}.headers: {name:?} is a header the server itself manages"
            )));
        }
        if out.iter().any(|(existing, _)| *existing == parsed) {
            return Err(ConfigError::Validation(format!(
                "{context}.headers names {name:?} twice"
            )));
        }
        let parsed_value = HeaderValue::from_str(value).map_err(|_| {
            ConfigError::Validation(format!(
                "{context}.headers.{name}: the value must be visible ASCII, spaces or tabs"
            ))
        })?;
        out.push((parsed, parsed_value));
    }
    Ok(out.into())
}

fn validate_compress(
    context: &str,
    handler: &str,
    values: Option<&[String]>,
    min_length: Option<u64>,
) -> Result<Option<Compression>, ConfigError> {
    let Some(values) = values else {
        if min_length.is_some() {
            return Err(ConfigError::Validation(format!(
                "{context}.compress_min_length needs {context}.compress"
            )));
        }
        return Ok(None);
    };
    if handler == "not_found" || handler == "redirect" {
        return Err(ConfigError::Validation(format!(
            "{context}.compress is not valid for handler {handler:?}"
        )));
    }
    if values.is_empty() {
        return Err(ConfigError::Validation(format!(
            "{context}.compress lists no encoding; leave it out to send responses as they are"
        )));
    }
    let mut encodings = Vec::with_capacity(values.len());
    for value in values {
        let encoding = Encoding::parse(value).ok_or_else(|| {
            ConfigError::Validation(format!(
                "{context}.compress {value:?} is unknown; expected \"br\", \"zstd\", or \"gzip\""
            ))
        })?;
        encodings.push(encoding);
    }
    Compression::new(
        &encodings,
        min_length.unwrap_or(compression::DEFAULT_MIN_LENGTH),
    )
    .map(Some)
    .ok_or_else(|| ConfigError::Validation(format!("{context}.compress lists an encoding twice")))
}

/// `compress_cache`: bytes of compressed copies a static location with
/// `compress` keeps (doc/COMPRESSION.md, "Cache"). Absent: the default there;
/// 0: none. Refused without `compress` and on any other handler.
fn validate_compress_cache(
    context: &str,
    handler: &str,
    compresses: bool,
    value: Option<u64>,
) -> Result<u64, ConfigError> {
    let Some(value) = value else {
        return Ok(if compresses && handler == "static" {
            compression::DEFAULT_CACHE_BYTES
        } else {
            0
        });
    };
    if !compresses {
        return Err(ConfigError::Validation(format!(
            "{context}.compress_cache needs {context}.compress"
        )));
    }
    if handler != "static" {
        return Err(ConfigError::Validation(format!(
            "{context}.compress_cache is only for handler \"static\": other responses are not files with a version to key on"
        )));
    }
    if value > compression::MAX_CACHE_BYTES {
        return Err(ConfigError::Validation(format!(
            "{context}.compress_cache must be at most {} bytes",
            compression::MAX_CACHE_BYTES
        )));
    }
    Ok(value)
}

/// `precompressed = ["br", "zstd", "gzip"]`: the sidecar suffixes a static
/// location may serve, in the server's order of preference.
fn validate_precompressed(context: &str, values: &[String]) -> Result<Precompressed, ConfigError> {
    let mut encodings = Vec::with_capacity(values.len());
    for value in values {
        let encoding = Encoding::parse(value).ok_or_else(|| {
            ConfigError::Validation(format!(
                "{context}.precompressed {value:?} is unknown; expected \"br\", \"zstd\", or \"gzip\""
            ))
        })?;
        encodings.push(encoding);
    }
    Precompressed::new(&encodings).ok_or_else(|| {
        ConfigError::Validation(format!("{context}.precompressed lists an encoding twice"))
    })
}

fn canonical_directory(path: &Path, field: &str) -> Result<PathBuf, ConfigError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        ConfigError::Compile(format!(
            "{field} {} cannot be canonicalized: {error}",
            path.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ConfigError::Compile(format!(
            "{field} {} cannot be inspected: {error}",
            canonical.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(ConfigError::Compile(format!(
            "{field} {} is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn canonical_file(path: &Path, field: &str) -> Result<PathBuf, ConfigError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        ConfigError::Compile(format!(
            "{field} {} cannot be canonicalized: {error}",
            path.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ConfigError::Compile(format!(
            "{field} {} cannot be inspected: {error}",
            canonical.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(ConfigError::Compile(format!(
            "{field} {} is not a file",
            canonical.display()
        )));
    }
    Ok(process_compatible_path(canonical))
}

#[cfg(windows)]
fn process_compatible_path(canonical: PathBuf) -> PathBuf {
    let display = canonical.to_string_lossy();
    if let Some(path) = display.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{path}"))
    } else if let Some(path) = display.strip_prefix(r"\\?\") {
        PathBuf::from(path)
    } else {
        canonical
    }
}

#[cfg(not(windows))]
fn process_compatible_path(canonical: PathBuf) -> PathBuf {
    canonical
}

fn compile_router_error(hostname: &str, field: &str, error: RouterBuildError) -> ConfigError {
    ConfigError::Compile(format!("host {hostname:?} {field}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `doc/hamster.reference.toml` is the one place an operator sees every
    /// key. This fails when a field is added to a `Raw*` struct and not to
    /// the reference, when a `Raw*` struct is added without a table here, and
    /// (through `deny_unknown_fields`) when the reference lists a key the
    /// server no longer accepts.
    /// The configuration schema is a stable surface from 1.0
    /// (doc/PACKAGING_UPGRADE_ROLLBACK.md, "Compatibility"): every key listed
    /// in `doc/stable_1_0/config_keys.txt` must stay in the reference, which
    /// the test above proves the server accepts, with the same TOML type.
    /// Adding a key is fine; removing one or changing its type needs 2.0.
    #[test]
    fn the_keys_kept_for_1_x_are_still_accepted_with_their_types() {
        fn kind(value: &toml::Value) -> &'static str {
            match value {
                toml::Value::String(_) => "string",
                toml::Value::Integer(_) => "integer",
                toml::Value::Float(_) => "float",
                toml::Value::Boolean(_) => "boolean",
                toml::Value::Datetime(_) => "datetime",
                toml::Value::Array(_) => "array",
                toml::Value::Table(_) => "table",
            }
        }
        fn collect(
            value: &toml::Value,
            path: &str,
            kinds: &mut std::collections::BTreeMap<
                String,
                std::collections::BTreeSet<&'static str>,
            >,
        ) {
            let toml::Value::Table(table) = value else {
                return;
            };
            for (key, child) in table {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match child {
                    toml::Value::Array(items)
                        if !items.is_empty() && items.iter().all(toml::Value::is_table) =>
                    {
                        kinds.entry(child_path.clone()).or_default().insert("table");
                        for item in items {
                            collect(item, &child_path, kinds);
                        }
                    }
                    _ => {
                        kinds
                            .entry(child_path.clone())
                            .or_default()
                            .insert(kind(child));
                        collect(child, &child_path, kinds);
                    }
                }
            }
        }

        let reference: toml::Value = toml::from_str(include_str!("../doc/hamster.reference.toml"))
            .expect("reference is TOML");
        let mut kinds = std::collections::BTreeMap::new();
        collect(&reference, "", &mut kinds);
        let mut broken = Vec::new();
        let kept = include_str!("../doc/stable_1_0/config_keys.txt").replace("\r\n", "\n");
        for line in kept
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            let (path, types) = line.split_once(' ').expect("path and type");
            for wanted in types.split('|') {
                if !kinds.get(path).is_some_and(|found| found.contains(wanted)) {
                    broken.push(format!("{path} ({wanted}), now {:?}", kinds.get(path)));
                }
            }
        }
        assert!(broken.is_empty(), "1.x keys removed or retyped: {broken:?}");
    }

    #[test]
    fn the_reference_lists_every_key() {
        const TABLES: &[(&str, &str)] = &[
            ("RawConfig", ""),
            ("RawServer", "server"),
            ("RawLog", "server.log"),
            ("RawRequestId", "server.request_id"),
            ("RawAdmin", "server.admin"),
            ("RawAccessLog", "server.access_log"),
            ("RawControl", "server.control"),
            ("RawTls", "server.tls"),
            ("RawCertificate", "server.tls.certificates"),
            ("RawClientAuth", "server.tls.client_auth"),
            ("RawHost", "hosts"),
            ("RawLocation", "hosts.locations"),
            ("RawFastCgi", "hosts.locations.fastcgi"),
            ("RawProxy", "hosts.locations.proxy"),
            ("RawHealthCheck", "hosts.locations.proxy.health_check"),
            ("RawPhpWorker", "hosts.locations.php"),
            ("RawRedirect", "hosts.locations.redirect"),
        ];
        fn collect(value: &toml::Value, path: &str, keys: &mut std::collections::BTreeSet<String>) {
            match value {
                toml::Value::Table(table) => {
                    for (key, child) in table {
                        let child_path = if path.is_empty() {
                            key.clone()
                        } else {
                            format!("{path}.{key}")
                        };
                        keys.insert(child_path.clone());
                        collect(child, &child_path, keys);
                    }
                }
                toml::Value::Array(items) => {
                    for item in items {
                        collect(item, path, keys);
                    }
                }
                _ => {}
            }
        }

        let reference = include_str!("../doc/hamster.reference.toml");
        let raw: Result<RawConfig, _> = toml::from_str(reference);
        assert!(raw.is_ok(), "the reference is not accepted: {raw:?}");
        let value: toml::Value = toml::from_str(reference).expect("reference is TOML");
        let mut keys = std::collections::BTreeSet::new();
        collect(&value, "", &mut keys);

        let source = include_str!("config.rs").replace("\r\n", "\n");
        let mut missing = Vec::new();
        let mut structs = 0;
        for (name, prefix) in TABLES {
            let opening = format!("struct {name} {{\n");
            let start = source
                .find(&opening)
                .unwrap_or_else(|| panic!("struct {name} not found"))
                + opening.len();
            let body = &source[start..start + source[start..].find("\n}\n").expect("end")];
            for line in body.lines().map(str::trim) {
                if line.starts_with("//") || line.starts_with('#') {
                    continue;
                }
                let Some((field, _)) = line.split_once(": ") else {
                    continue;
                };
                let path = if prefix.is_empty() {
                    field.to_owned()
                } else {
                    format!("{prefix}.{field}")
                };
                if !keys.contains(&path) {
                    missing.push(path);
                }
            }
            structs += 1;
        }
        assert!(
            missing.is_empty(),
            "missing from the reference: {missing:?}"
        );
        let declared =
            source.matches("\nstruct Raw").count() + source.matches("\npub struct Raw").count();
        assert_eq!(
            declared, structs,
            "a Raw* struct has no entry in TABLES, so its keys are unchecked"
        );
    }

    fn localhost() -> hyper::HeaderMap {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::HOST,
            hyper::header::HeaderValue::from_static("localhost"),
        );
        headers
    }

    fn minimal(root: &Path) -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = {:?}\n",
            root.to_string_lossy()
        )
    }

    #[test]
    fn parses_cli_selection_without_fallback_magic() {
        assert_eq!(
            parse_arguments(Vec::<OsString>::new()).unwrap(),
            ConfigSelection::BuiltIn
        );
        assert_eq!(
            parse_arguments(["--config", "custom.toml"]).unwrap(),
            ConfigSelection::File(PathBuf::from("custom.toml"))
        );
        assert!(parse_arguments(["--config"]).is_err());
        assert!(parse_arguments(["unknown"]).is_err());
        // A control invocation is not a server invocation.
        assert!(parse_arguments(["--config", "custom.toml", "--control", "stop"]).is_err());
    }

    #[test]
    fn parses_control_invocations_beside_the_server_one() {
        assert_eq!(
            parse_invocation(["--config", "custom.toml", "--control", "stop"]).unwrap(),
            Invocation::Control {
                selection: ConfigSelection::File(PathBuf::from("custom.toml")),
                command: crate::control::Command::Stop,
            }
        );
        for command in crate::control::Command::ALL {
            assert_eq!(
                parse_invocation(["--control", command.name()]).unwrap(),
                Invocation::Control {
                    selection: ConfigSelection::BuiltIn,
                    command,
                }
            );
        }
        assert_eq!(
            parse_invocation(Vec::<OsString>::new()).unwrap(),
            Invocation::Serve(ConfigSelection::BuiltIn)
        );
        assert!(parse_invocation(["--control"]).is_err());
        assert!(parse_invocation(["--control", "restart"]).is_err());
        assert!(parse_invocation(["--control", "stop", "extra"]).is_err());
    }

    #[test]
    fn parses_validate_invocations_and_keeps_them_out_of_serving() {
        assert_eq!(
            parse_invocation(["--config", "custom.toml", "--validate"]).unwrap(),
            Invocation::Validate(ConfigSelection::File(PathBuf::from("custom.toml")))
        );
        assert_eq!(
            parse_invocation(["--validate"]).unwrap(),
            Invocation::Validate(ConfigSelection::BuiltIn)
        );
        // Validation is not a server invocation, and not a control one.
        assert!(parse_arguments(["--config", "custom.toml", "--validate"]).is_err());
        assert!(parse_invocation(["--validate", "extra"]).is_err());
        assert!(parse_invocation(["--validate", "--control", "stop"]).is_err());
    }

    #[test]
    fn takes_config_after_the_other_option_and_answers_version_and_help() {
        assert_eq!(
            parse_invocation(["--validate", "--config", "custom.toml"]).unwrap(),
            Invocation::Validate(ConfigSelection::File(PathBuf::from("custom.toml")))
        );
        assert_eq!(
            parse_invocation(["--control", "reload", "--config", "custom.toml"]).unwrap(),
            Invocation::Control {
                selection: ConfigSelection::File(PathBuf::from("custom.toml")),
                command: crate::control::Command::Reload,
            }
        );
        // Twice, or with nothing to read, is still an error.
        assert!(parse_invocation(["--config", "a.toml", "--config", "b.toml"]).is_err());
        assert!(parse_invocation(["--validate", "--config"]).is_err());
        assert!(parse_invocation(["--validate", "--config", "a.toml", "extra"]).is_err());
        for flag in ["--version", "-V"] {
            assert_eq!(parse_invocation([flag]).unwrap(), Invocation::Version);
        }
        for flag in ["--help", "-h"] {
            assert_eq!(parse_invocation([flag]).unwrap(), Invocation::Help);
        }
        assert!(parse_invocation(["--version", "--config", "a.toml"]).is_err());
        assert!(parse_arguments(["--version"]).is_err());
        assert!(HELP.starts_with(USAGE), "--help opens with the usage line");
    }

    #[test]
    fn reads_the_control_endpoint_without_compiling_the_configuration() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let directory = std::env::temp_dir().join(format!(
            "hamster-control-endpoint-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let temporary = Scratch(directory);
        let path = temporary.0.join("hamster.toml");
        // A certificate path that cannot load: the client must still be able to
        // ask the running server to reload, which is the whole point.
        fs::write(
            &path,
            "[server]
listen = \"127.0.0.1:0\"

[server.control]
name = \"edge\"

             [[server.tls.certificates]]
cert = \"missing.pem\"
key = \"missing.key\"
             names = [\"localhost\"]

[[hosts]]
name = \"localhost\"
locations = []
",
        )
        .unwrap();
        let selection = ConfigSelection::File(path);
        assert!(load(selection.clone()).is_err());
        assert_eq!(
            control_endpoint(&selection).unwrap(),
            Some("edge".to_owned())
        );
        assert_eq!(control_endpoint(&ConfigSelection::BuiltIn).unwrap(), None);
    }

    #[test]
    fn rejects_an_unusable_control_endpoint_name() {
        let base = "[server]
listen = \"127.0.0.1:8080\"

[[hosts]]
name = \"localhost\"
                    locations = [{ path = \"/\", handler = \"not_found\" }]

[server.control]
";
        for name in ["", "a b", "pipe/name", "x!"] {
            let source = format!(
                "{base}name = \"{name}\"
"
            );
            assert!(
                matches!(
                    compile_str(&source, Path::new(".")),
                    Err(ConfigError::Validation(_))
                ),
                "{name}"
            );
        }
        // An unknown key under [server.control] is a configuration error.
        assert!(matches!(
            compile_str(
                &format!(
                    "{base}name = \"edge\"
path = \"ignored\"
"
                ),
                Path::new(".")
            ),
            Err(ConfigError::Parse { .. })
        ));
        let compiled = compile_str(
            &format!(
                "{base}name = \"edge\"
"
            ),
            Path::new("."),
        );
        #[cfg(windows)]
        assert_eq!(compiled.unwrap().control_name(), Some("edge"));
        // The endpoint is a named pipe, so even a valid name is refused here.
        #[cfg(not(windows))]
        assert!(matches!(compiled, Err(ConfigError::Validation(_))));
    }

    #[test]
    fn rejects_malformed_toml() {
        assert!(matches!(
            compile_str("[server", Path::new(".")),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn rejects_invalid_listen_and_unknown_fields() {
        let invalid = "[server]\nlisten = \"localhost:8080\"\n\n[[hosts]]\nname = \"localhost\"\nlocations = []\n";
        assert!(matches!(
            compile_str(invalid, Path::new(".")),
            Err(ConfigError::Validation(_))
        ));
        let unknown = "[server]\nlisten = \"127.0.0.1:8080\"\ntypo = true\n\nhosts = []\n";
        assert!(matches!(
            compile_str(unknown, Path::new(".")),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn rejects_host_collisions_and_ports() {
        let duplicate = "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"example.test\"\naliases = [\"EXAMPLE.TEST\"]\nlocations = [{ path = \"/\", handler = \"not_found\" }]\n";
        assert!(matches!(
            compile_str(duplicate, Path::new(".")),
            Err(ConfigError::Validation(_))
        ));
        let port = duplicate.replace("example.test", "example.test:80");
        assert!(matches!(
            compile_str(&port, Path::new(".")),
            Err(ConfigError::Validation(_))
        ));
    }

    /// A configuration file this test owns, so a reload has something to read.
    struct ReloadScratch(PathBuf);

    impl ReloadScratch {
        fn new(tag: &str) -> Self {
            let directory = std::env::temp_dir().join(format!(
                "hamster-reload-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(directory.join("public")).unwrap();
            fs::create_dir_all(directory.join("other")).unwrap();
            Self(directory)
        }

        fn write(&self, body: &str) -> PathBuf {
            let path = self.0.join("hamster.toml");
            fs::write(&path, body).unwrap();
            path
        }
    }

    impl Drop for ReloadScratch {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    /// A configuration whose only resources are a listener and static roots.
    fn reloadable(address: &str, root: &str) -> String {
        format!(
            "[server]\nlisten = \"{address}\"\n\n[[hosts]]\nname = \"localhost\"\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = \"{root}\"\n"
        )
    }

    #[test]
    fn a_reload_publishes_the_next_generation_and_keeps_serving_the_old_one_on_refusal() {
        let scratch = ReloadScratch::new("generation");
        let path = scratch.write(&reloadable("127.0.0.1:8080", "public"));
        let first = load_file(&path).unwrap();
        assert_eq!(first.generation(), 1);

        // A change that owns nothing: the published generation is next, and
        // the serving one is untouched because the caller still holds it.
        fs::write(&path, reloadable("127.0.0.1:8080", "other")).unwrap();
        let second = reload(&first).unwrap();
        assert_eq!(second.generation(), 2);
        assert_eq!(first.generation(), 1);
        let third = reload(&second).unwrap();
        assert_eq!(third.generation(), 3);

        // A file that no longer compiles is an ordinary error, and the
        // generation that asked for the reload is still complete.
        fs::write(&path, "[server]\nlisten = \"nonsense\"\n").unwrap();
        assert!(matches!(
            reload(&third),
            Err(ConfigError::Validation(_) | ConfigError::Parse { .. })
        ));
        assert_eq!(third.generation(), 3);
    }

    #[test]
    fn a_reload_cannot_change_anything_that_owns_process_state() {
        let scratch = ReloadScratch::new("refuse");
        let base = format!(
            "{}\n[server.admin]\nlisten = \"127.0.0.1:9090\"\n\n[server.access_log]\npath = \"access.jsonl\"\n",
            reloadable("127.0.0.1:8080", "public")
        );
        let path = scratch.write(&base);
        let serving = load_file(&path).unwrap();

        for (change, replacement, field) in [
            (
                "listener",
                base.replace("127.0.0.1:8080", "127.0.0.1:8081"),
                "server.listen",
            ),
            (
                "admin",
                base.replace("127.0.0.1:9090", "127.0.0.1:9091"),
                "server.admin",
            ),
            (
                "access log",
                base.replace("access.jsonl", "other.jsonl"),
                "server.access_log",
            ),
            (
                "body budget",
                format!("{base}max_body_memory_marker = 0\n").replace(
                    "[server]\nlisten",
                    "[server]\nmax_body_memory = 1048576\nlisten",
                ),
                "server.max_body_memory",
            ),
        ] {
            fs::write(
                &path,
                replacement.replace("max_body_memory_marker = 0\n", ""),
            )
            .unwrap();
            let refusal = reload(&serving);
            match refusal {
                Err(ConfigError::Reload(message)) => assert!(
                    message.contains(field),
                    "{change}: expected {field} in {message}"
                ),
                Err(other) => panic!("{change}: {other}"),
                Ok(_) => panic!("{change} was not refused"),
            }
            // Refused before anything was built, so the serving generation is
            // exactly as it was.
            assert_eq!(serving.generation(), 1);
            // A refusal is read by a person in a terminal, so it stays one
            // sentence on one line: a lost string continuation once left a run
            // of indentation inside this message.
            if let Err(ConfigError::Reload(message)) = reload(&serving) {
                assert!(!message.contains("  "), "{message:?}");
                assert!(!message.contains('\n'), "{message:?}");
            }
        }
    }

    #[test]
    fn a_reload_turns_redirect_cleartext_on_and_off_without_touching_tls() {
        let scratch = ReloadScratch::new("cleartext");
        let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        fs::write(scratch.0.join("site.crt"), generated.cert.pem()).unwrap();
        fs::write(
            scratch.0.join("site.key"),
            generated.signing_key.serialize_pem(),
        )
        .unwrap();
        let with = |redirect: bool| {
            format!(
                "{}
[server.tls]
listen = \"127.0.0.1:8443\"
redirect_cleartext = {redirect}
\
                 [[server.tls.certificates]]\ncert = \"site.crt\"\nkey = \"site.key\"\n\
                 names = [\"localhost\"]\n",
                reloadable("127.0.0.1:8080", "public")
            )
        };
        let path = scratch.write(&with(false));
        let serving = load_file(&path).unwrap();
        assert!(serving.router().cleartext_redirect().is_none());

        fs::write(&path, with(true)).unwrap();
        let on = reload(&serving).unwrap();
        assert_eq!(
            on.router()
                .cleartext_redirect()
                .map(crate::redirect::Redirect::description),
            Some("308 https://{host}:8443 +path".to_owned())
        );
        // The listener is carried, not rebuilt: TLS itself did not change.
        assert!(Arc::ptr_eq(serving.tls().unwrap(), on.tls().unwrap()));

        fs::write(&path, with(false)).unwrap();
        assert!(reload(&on).unwrap().router().cleartext_redirect().is_none());
    }

    #[test]
    fn a_reload_carries_a_proxy_upstream_and_refuses_to_change_one() {
        let scratch = ReloadScratch::new("upstream");
        let proxy = |upstream: &str, root: &str| {
            format!(
                "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n\
                 [[hosts.locations]]\npath = \"/static\"\nhandler = \"static\"\nroot = \"{root}\"\n\n\
                 [[hosts.locations]]\npath = \"/\"\nhandler = \"proxy\"\n\n\
                 [hosts.locations.proxy]\nupstream = \"{upstream}\"\n"
            )
        };
        let path = scratch.write(&proxy("http://127.0.0.1:3000", "public"));
        let serving = load_file(&path).unwrap();
        let before = Arc::clone(&serving.upstreams()[0]);

        // A static change beside an upstream: the upstream is the same object,
        // so its idle connections and counters survive the reload.
        fs::write(&path, proxy("http://127.0.0.1:3000", "other")).unwrap();
        let published = reload(&serving).unwrap();
        assert!(
            Arc::ptr_eq(&before, &published.upstreams()[0]),
            "the upstream was rebuilt instead of carried"
        );

        // Changing it is refused by name.
        fs::write(&path, proxy("http://127.0.0.1:3001", "public")).unwrap();
        match reload(&serving) {
            Err(ConfigError::Reload(message)) => {
                assert!(message.contains("proxy upstream localhost/"), "{message}");
                assert!(message.contains("changed"), "{message}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a changed upstream was not refused"),
        }

        // So is removing it.
        fs::write(&path, reloadable("127.0.0.1:8080", "public")).unwrap();
        match reload(&serving) {
            Err(ConfigError::Reload(message)) => {
                assert!(message.contains("no longer configured"), "{message}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a retired upstream was not refused"),
        }

        // And adding one.
        let with_two = format!(
            "{}\n[[hosts.locations]]\npath = \"/api\"\nhandler = \"proxy\"\n\n\
             [hosts.locations.proxy]\nupstream = \"http://127.0.0.1:3002\"\n",
            proxy("http://127.0.0.1:3000", "public")
        );
        fs::write(&path, with_two).unwrap();
        match reload(&serving) {
            Err(ConfigError::Reload(message)) => {
                assert!(message.contains("is new"), "{message}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a new upstream was not refused"),
        }
    }

    #[test]
    fn the_built_in_configuration_has_no_file_to_reload() {
        let built_in = load_builtin().unwrap();
        match reload(&built_in) {
            Err(ConfigError::Reload(message)) => {
                assert!(message.contains("built-in"), "{message}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("the built-in configuration was reloaded"),
        }
        // An in-memory compilation is in the same position, and must not
        // silently reload something else.
        let in_memory = compile_str(&reloadable("127.0.0.1:8080", "."), Path::new(".")).unwrap();
        assert!(matches!(reload(&in_memory), Err(ConfigError::Reload(_))));
    }

    #[test]
    fn a_parse_failure_names_where_it_happened_without_echoing_the_file() {
        // `[hosts.locations.php] env` is where an application's database
        // password and app key are written, and a configuration error is
        // printed to stderr, which a supervisor captures and a log shipper
        // can forward off the host. A syntax error on such a line used to
        // print the line.
        let secret = "s3cret-production-password";
        let source = format!(
            "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n\
             [hosts.locations.php]\nexecutable = \"php\"\nscript = \"worker.php\"\n\
             env = {{ DB_PASSWORD = \"{secret}\\q\" }}\n"
        );
        let reported = match compile_str(&source, Path::new(".")) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the source should not parse"),
        };
        assert!(
            !reported.contains(secret),
            "the configuration was echoed: {reported}"
        );
        // What is left still locates the problem and says what it was.
        assert!(reported.contains("line 14"), "{reported}");
        assert!(reported.contains("column"), "{reported}");
        assert!(reported.contains("escaped value"), "{reported}");
        assert!(
            !reported.contains('|'),
            "a source snippet survived: {reported}"
        );
    }

    #[test]
    fn compiles_an_admin_listener_and_rejects_one_that_takes_an_application_address() {
        let hosts = "

[[hosts]]
name = \"localhost\"
locations = [{ path = \"/\", handler = \"not_found\" }]
";

        let without = compile_str(
            &format!(
                "[server]
listen = \"127.0.0.1:8080\"{hosts}"
            ),
            Path::new("."),
        )
        .unwrap();
        assert!(without.admin().is_none(), "admin is off unless configured");

        let configured = compile_str(
            &format!(
                "[server]
listen = \"127.0.0.1:8080\"

[server.admin]
listen = \"127.0.0.1:9090\"{hosts}"
            ),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(
            configured.admin().map(|admin| admin.listen()),
            Some("127.0.0.1:9090".parse().unwrap())
        );

        // The same socket as the application listener is a mistake, not a
        // configuration: it would make the two fight for one address.
        assert!(matches!(
            compile_str(
                &format!(
                    "[server]
listen = \"127.0.0.1:8080\"

[server.admin]
listen = \"127.0.0.1:8080\"{hosts}"
                ),
                Path::new(".")
            ),
            Err(ConfigError::Validation(_))
        ));
        // But port 0 asks for a free port, so two of them are two sockets.
        let both_ephemeral = compile_str(
            &format!(
                "[server]
listen = \"127.0.0.1:0\"

[server.admin]
listen = \"127.0.0.1:0\"{hosts}"
            ),
            Path::new("."),
        )
        .unwrap();
        assert!(both_ephemeral.admin().is_some());

        assert!(matches!(
            compile_str(
                &format!(
                    "[server]
listen = \"127.0.0.1:8080\"

[server.admin]
listen = \"not-an-address\"{hosts}"
                ),
                Path::new(".")
            ),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn compiles_an_access_log_and_rejects_values_that_cannot_work() {
        let base = "[server]
listen = \"127.0.0.1:8080\"

[server.access_log]
";
        let hosts = "

[[hosts]]
name = \"localhost\"
locations = [{ path = \"/\", handler = \"not_found\" }]
";

        // Absent section: no settings at all, so no queue and no writer.
        let without = compile_str(
            &format!(
                "[server]
listen = \"127.0.0.1:8080\"{hosts}"
            ),
            Path::new("."),
        )
        .unwrap();
        assert!(without.access_log().is_none());

        // Present with no path: stdout, query omitted, default queue.
        let stdout = compile_str(&format!("{base}{hosts}"), Path::new(".")).unwrap();
        let settings = stdout.access_log().expect("the section was present");
        assert!(settings.path().is_none());
        assert!(!settings.include_query());
        assert_eq!(
            settings.queue_capacity(),
            crate::access_log::DEFAULT_QUEUE_CAPACITY
        );
        assert_eq!(settings.target_description(), "stdout");

        // A relative path resolves beside the configuration file.
        let relative = compile_str(
            &format!("{base}path = \"logs/access.jsonl\"{hosts}"),
            Path::new("D:/deployment"),
        )
        .unwrap();
        assert_eq!(
            relative.access_log().unwrap().path(),
            Some(
                Path::new("D:/deployment")
                    .join("logs/access.jsonl")
                    .as_path()
            )
        );

        for rejected in [
            "queue_capacity = 0",
            "queue_capacity = 8",
            "queue_capacity = 65537",
            "path = \"\"",
            // A directory is never a log file, and the error belongs in
            // validation rather than in the first write.
            "path = \".\"",
        ] {
            assert!(
                matches!(
                    compile_str(&format!("{base}{rejected}{hosts}"), Path::new(".")),
                    Err(ConfigError::Validation(_))
                ),
                "{rejected} was accepted"
            );
        }
        // An unknown key in the section is still a configuration error.
        assert!(matches!(
            compile_str(&format!("{base}rotate = true{hosts}"), Path::new(".")),
            Err(ConfigError::Parse { .. })
        ));

        // Rotation: on with a size, off without one, and every combination
        // that cannot mean what it says is refused rather than ignored.
        let rotating = compile_str(
            &format!("{base}path = \"logs/access.jsonl\"\nrotate_bytes = 1048576\nkeep = 7{hosts}"),
            Path::new("."),
        )
        .unwrap();
        let settings = rotating.access_log().unwrap();
        assert_eq!(settings.rotate_bytes(), Some(1_048_576));
        assert_eq!(settings.keep(), 7);
        assert_eq!(settings.rotation_description(), "1048576 bytes, 7 kept");

        let plain = compile_str(
            &format!("{base}path = \"logs/access.jsonl\"{hosts}"),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(plain.access_log().unwrap().rotate_bytes(), None);
        assert_eq!(plain.access_log().unwrap().rotation_description(), "off");

        for rejected in [
            // Below the floor, where one batch would rotate repeatedly.
            "path = \"a.jsonl\"\nrotate_bytes = 1024",
            "path = \"a.jsonl\"\nrotate_bytes = 4096\nkeep = 65",
            // Archives of a file that never rotates.
            "path = \"a.jsonl\"\nkeep = 2",
            // Rotation of stdout, which belongs to whoever owns it.
            "rotate_bytes = 8192",
        ] {
            assert!(
                matches!(
                    compile_str(&format!("{base}{rejected}{hosts}"), Path::new(".")),
                    Err(ConfigError::Validation(_))
                ),
                "{rejected} was accepted"
            );
        }
        // Zero is how rotation is turned off explicitly.
        let explicit_off = compile_str(
            &format!("{base}path = \"logs/access.jsonl\"\nrotate_bytes = 0{hosts}"),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(explicit_off.access_log().unwrap().rotate_bytes(), None);
    }

    #[test]
    fn rejects_duplicate_locations_and_invalid_handlers() {
        let duplicate = "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\nlocations = [{ path = \"/api\", handler = \"not_found\" }, { path = \"/api/\", handler = \"not_found\" }]\n";
        assert!(matches!(
            compile_str(duplicate, Path::new(".")),
            Err(ConfigError::Validation(_))
        ));
        let unknown = duplicate.replace(
            "/api/\", handler = \"not_found",
            "/other\", handler = \"proxy",
        );
        assert!(matches!(
            compile_str(&unknown, Path::new(".")),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn accepts_existing_absolute_static_root() {
        let current = env::current_dir().unwrap();
        let runtime = compile_str(&minimal(&current), Path::new("unused")).unwrap();
        assert_eq!(
            runtime.listen_address(),
            Some("127.0.0.1:8080".parse().unwrap())
        );
        assert!(runtime.tls().is_none());
        assert_eq!(runtime.http_limits(), HttpLimits::default());
    }

    #[test]
    fn static_io_is_a_static_only_choice_of_three() {
        let current = env::current_dir().unwrap();
        for value in ["auto", "inline", "blocking_pool"] {
            let source = minimal(&current).replace(
                "handler = \"static\"",
                &format!("handler = \"static\"\nstatic_io = \"{value}\""),
            );
            compile_str(&source, Path::new("unused")).unwrap();
        }
        let unknown = minimal(&current).replace(
            "handler = \"static\"",
            "handler = \"static\"\nstatic_io = \"threads\"",
        );
        assert!(matches!(
            compile_str(&unknown, Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("static_io \"threads\" is unknown")
        ));
        let elsewhere = "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"not_found\"\nstatic_io = \"inline\"\n";
        assert!(matches!(
            compile_str(elsewhere, Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("static_io is not valid for handler \"not_found\"")
        ));
    }

    #[test]
    fn compress_is_an_opt_in_list_of_known_encodings() {
        let current = env::current_dir().unwrap();
        let with = |extra: &str| {
            minimal(&current).replace(
                "handler = \"static\"",
                &format!("handler = \"static\"\n{extra}"),
            )
        };
        for extra in [
            "compress = [\"gzip\"]",
            "compress = [\"zstd\", \"br\", \"gzip\"]\ncompress_min_length = 0",
        ] {
            let runtime = compile_str(&with(extra), Path::new("unused")).unwrap();
            let router = runtime.router_arc();
            let handler = router.route(&localhost(), "/").unwrap();
            assert!(matches!(handler, Handler::Compressed { .. }), "{extra}");
            assert_eq!(handler.kind(), crate::router::HandlerKind::Static);
        }
        let plain = compile_str(&minimal(&current), Path::new("unused")).unwrap();
        let router = plain.router_arc();
        assert!(matches!(
            router.route(&localhost(), "/").unwrap(),
            Handler::Static { .. }
        ));
        for (extra, error) in [
            ("compress = []", "compress lists no encoding"),
            (
                "compress = [\"deflate\"]",
                "compress \"deflate\" is unknown",
            ),
            (
                "compress = [\"gzip\", \"gzip\"]",
                "compress lists an encoding twice",
            ),
            ("compress_min_length = 10", "compress_min_length needs"),
        ] {
            assert!(
                matches!(
                    compile_str(&with(extra), Path::new("unused")),
                    Err(ConfigError::Validation(ref message)) if message.contains(error)
                ),
                "{extra}"
            );
        }
        let not_found = "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"not_found\"\ncompress = [\"gzip\"]\n";
        assert!(matches!(
            compile_str(not_found, Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("compress is not valid for handler \"not_found\"")
        ));
    }

    #[test]
    fn compress_cache_defaults_on_for_static_compression_and_is_bounded() {
        let current = env::current_dir().unwrap();
        let with = |extra: &str| {
            minimal(&current).replace(
                "handler = \"static\"",
                &format!("handler = \"static\"\n{extra}"),
            )
        };
        let cached = |source: &str| {
            let runtime = compile_str(source, Path::new("unused")).unwrap();
            let router = runtime.router_arc();
            match router.route(&localhost(), "/").unwrap() {
                Handler::Compressed { cache, inner, .. } => {
                    let versioned = matches!(
                        **inner,
                        Handler::Static {
                            versioned: true,
                            ..
                        }
                    );
                    assert_eq!(cache.is_some(), versioned, "{source}");
                    cache.is_some()
                }
                other => panic!("not compressed: {:?}", other.kind()),
            }
        };
        assert!(cached(&with("compress = [\"gzip\"]")), "on by default");
        assert!(cached(&with(
            "compress = [\"gzip\"]\ncompress_cache = 1024"
        )));
        assert!(!cached(&with("compress = [\"gzip\"]\ncompress_cache = 0")));
        for (extra, error) in [
            ("compress_cache = 1024", "compress_cache needs"),
            (
                "compress = [\"gzip\"]\ncompress_cache = 1073741825",
                "compress_cache must be at most 1073741824 bytes",
            ),
        ] {
            assert!(
                matches!(
                    compile_str(&with(extra), Path::new("unused")),
                    Err(ConfigError::Validation(ref message)) if message.contains(error)
                ),
                "{extra}"
            );
        }
        let proxy = "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"proxy\"\ncompress = [\"gzip\"]\ncompress_cache = 1024\n[hosts.locations.proxy]\nupstream = \"http://127.0.0.1:9\"\n";
        assert!(matches!(
            compile_str(proxy, Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("compress_cache is only for handler \"static\"")
        ));
    }

    #[test]
    fn precompressed_is_a_static_only_list_of_known_encodings() {
        let current = env::current_dir().unwrap();
        let with = |list: &str| {
            minimal(&current).replace(
                "handler = \"static\"",
                &format!("handler = \"static\"\nprecompressed = {list}"),
            )
        };
        for list in ["[]", "[\"br\"]", "[\"zstd\", \"br\", \"gzip\"]"] {
            compile_str(&with(list), Path::new("unused")).unwrap();
        }
        assert!(matches!(
            compile_str(&with("[\"br\", \"deflate\"]"), Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("precompressed \"deflate\" is unknown")
        ));
        assert!(matches!(
            compile_str(&with("[\"gzip\", \"gzip\"]"), Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("lists an encoding twice")
        ));
        let elsewhere = "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"not_found\"\nprecompressed = [\"br\"]\n";
        assert!(matches!(
            compile_str(elsewhere, Path::new("unused")),
            Err(ConfigError::Validation(message)) if message.contains("precompressed is not valid for handler \"not_found\"")
        ));
    }

    #[test]
    fn compiles_explicit_http_limits() {
        let current = env::current_dir().unwrap();
        let source = minimal(&current).replace(
            "listen = \"127.0.0.1:8080\"",
            "listen = \"127.0.0.1:8080\"\nmax_connections = 77\nheader_read_timeout = 12\nbody_read_timeout = 14\nwrite_progress_timeout = 16\nmax_body_memory = 4194304\nhttp1_max_buffer_size = 32768",
        );
        let runtime = compile_str(&source, Path::new("unused")).unwrap();
        let limits = runtime.http_limits();
        assert_eq!(limits.max_connections(), 77);
        assert_eq!(limits.header_read_timeout(), Duration::from_secs(12));
        assert_eq!(limits.body_read_timeout(), Duration::from_secs(14));
        assert_eq!(limits.write_progress_timeout(), Duration::from_secs(16));
        assert_eq!(limits.max_body_memory(), 4 * 1_024 * 1_024);
        assert_eq!(limits.http1_max_buffer_size(), 32_768);
    }

    #[test]
    fn accepts_a_disabled_body_budget() {
        let current = env::current_dir().unwrap();
        let source = minimal(&current).replace(
            "listen = \"127.0.0.1:8080\"",
            "listen = \"127.0.0.1:8080\"
max_body_memory = 0",
        );
        let runtime = compile_str(&source, Path::new("unused")).unwrap();
        assert_eq!(
            runtime.http_limits().max_body_memory(),
            0,
            "zero must stay an explicit opt out, not fall back to the default"
        );
    }

    #[test]
    fn threads_default_to_the_cpus_php_workers_leave_over() {
        // No PHP: one thread per CPU.
        assert_eq!(default_runtime_threads(4, 0), 4);
        assert_eq!(default_runtime_threads(16, 0), 16);
        // PHP workers take CPUs of their own; at least 2 threads remain.
        assert_eq!(default_runtime_threads(4, 1), 3);
        assert_eq!(default_runtime_threads(4, 4), 2);
        assert_eq!(default_runtime_threads(16, 4), 12);
        assert_eq!(default_runtime_threads(2, 8), 2);
        // A single CPU gets a single thread whatever runs on it.
        assert_eq!(default_runtime_threads(1, 4), 1);
        assert_eq!(default_runtime_threads(0, 0), 1);

        let current = env::current_dir().unwrap();
        let source = minimal(&current).replace(
            "listen = \"127.0.0.1:8080\"",
            "listen = \"127.0.0.1:8080\"\nthreads = 3",
        );
        let runtime = compile_str(&source, Path::new("unused")).unwrap();
        assert_eq!(runtime.runtime_threads(), 3);
        let runtime = compile_str(&minimal(&current), Path::new("unused")).unwrap();
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        assert_eq!(runtime.runtime_threads(), cpus);

        // The runtime is built once: a reload may not change the count.
        let serving = compile_str(&source, Path::new("unused")).unwrap();
        let next = minimal(&current).replace(
            "listen = \"127.0.0.1:8080\"",
            "listen = \"127.0.0.1:8080\"\nthreads = 2",
        );
        let raw = parse_raw(&next, "<memory>").unwrap();
        match compile_raw_from(raw, &current, ConfigSelection::BuiltIn, Some(&serving)) {
            Err(ConfigError::Reload(reason)) => assert!(reason.contains("server.threads")),
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("a reload that changes server.threads was not refused"),
        }
    }

    #[test]
    fn rejects_http_limits_that_cannot_bound_the_server() {
        let current = env::current_dir().unwrap();
        for (field, value) in [
            ("max_connections", "0"),
            ("max_connections", "65537"),
            ("header_read_timeout", "0"),
            ("header_read_timeout", "3601"),
            ("body_read_timeout", "0"),
            ("body_read_timeout", "3601"),
            ("write_progress_timeout", "0"),
            ("write_progress_timeout", "3601"),
            // One byte under a single maximum body would make some legal
            // requests impossible even on a completely idle server.
            ("max_body_memory", "1048575"),
            ("max_body_memory", "68719476737"),
            ("http1_max_buffer_size", "8191"),
            ("http1_max_buffer_size", "1048577"),
            ("threads", "0"),
            ("threads", "1025"),
        ] {
            let source = minimal(&current).replace(
                "listen = \"127.0.0.1:8080\"",
                &format!("listen = \"127.0.0.1:8080\"\n{field} = {value}"),
            );
            assert!(
                matches!(
                    compile_str(&source, Path::new("unused")),
                    Err(ConfigError::Validation(_))
                ),
                "{field}={value} should be rejected"
            );
        }
    }
}
