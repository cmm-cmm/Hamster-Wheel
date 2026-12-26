use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    future::pending,
    io,
    path::PathBuf,
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex as StdMutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use http_body_util::BodyExt;
use hyper::{
    Request, Response, StatusCode, Version,
    body::Body,
    header::{HeaderName, HeaderValue, SERVER},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use crate::{
    body_budget::{BodyBudget, BodyReservation},
    config::SERVER_NAME,
    handler::{HandlerResponse, simple_response},
    php_opcache::PoolOpcache,
    php_protocol::{
        MAX_HEADERS, PartReader, ProtocolError, ResponseCommit, ResponseStart, StreamFrame,
        WorkerHttpVersion, WorkerRequest, WorkerResponse, decode_cleanup_done, decode_ready,
        decode_shutdown_ack, encode_cancel, encode_request_frame, encode_shutdown, read_frame,
        read_response, read_stream_frame, write_frame, write_request_frame_tracked,
    },
    request_body::RequestBody,
    response_body::{ResponseBody, WorkerBody, WorkerBodySender, WorkerStreamSender},
    transport::ConnectionInfo,
};

/// Default `php.max_request_body`: the largest HTTP request body handed to a
/// worker. A larger one is answered `413` before the worker sees it.
pub const MAX_REQUEST_BODY: usize = 1024 * 1024;
/// Largest configurable `php.max_request_body`. The whole request travels in
/// one 8 MiB protocol frame, and its head can take up to the 1 MiB of
/// `server.http1_max_buffer_size`; 6 MiB leaves that room with margin.
pub const MAX_CONFIGURABLE_REQUEST_BODY: usize = 6 * 1024 * 1024;
/// Smallest configurable `php.max_request_body`.
pub const MIN_CONFIGURABLE_REQUEST_BODY: usize = 1024;
pub const MAX_WORKERS: usize = 64;
pub const MAX_QUEUE_CAPACITY: usize = 128;

/// Default budget for a new generation to reach READY: spawn, application
/// bootstrap and the READY frame, for the initial workers and every
/// replacement. Warm bootstraps measured 60-400 ms, but the first start of an
/// application whose files the machine has not opened recently is dominated by
/// that first open: on the Windows development machine, with on-access
/// antivirus scanning enabled, reading 10,072 vendor files took 100.7 s the
/// first time and 0.47 s the second, and a Laravel stand-in's READY went from
/// 0.25 s warm to 3.4-3.8 s cold. `startup_timeout` lets a pool whose
/// application opens many files wait longer; see `doc/CONFIGURATION.md`.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Smallest configurable `startup_timeout`.
pub const MIN_STARTUP_TIMEOUT: Duration = Duration::from_secs(1);
/// Largest configurable `startup_timeout`. A supervisor waits this long for a
/// replacement before it counts the failure, so the ceiling also bounds how
/// long one stuck bootstrap can keep a slot out of service.
pub const MAX_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
/// Default ceiling on one application transaction, from the REQUEST frame
/// write through the RESPONSE read.
///
/// Kept at the historical five seconds so making the value configurable does
/// not silently change any existing deployment. No measurement establishes
/// five seconds as correct for a given application; it is a compatibility
/// default, and `doc/PHP_WORKER.md` says so.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Smallest configurable `request_timeout`.
///
/// This is not a taste threshold; it is derived from two measurements in
/// `benchmarks/results/worker_request_timeout_floor_20260917.md`.
///
/// The deadline covers the REQUEST frame write, PHP execution and the RESPONSE
/// frame read, so it must not be able to expire on Hamster's own protocol I/O
/// and be reported as an application timeout. The worst legal payload, a 1 MiB
/// body echoed back, round-tripped in 18.1 ms worst of twelve samples, so one
/// second leaves the application over 98% of the smallest allowed deadline.
///
/// Exceeding the deadline kills the worker, so the configured value is also
/// what bounds a slot's worst-case respawn rate at
/// `1 / (request_timeout + bootstrap)`. That model was measured and holds
/// exactly: 56.5 respawns per minute per slot at one second against 56.6
/// predicted. One second keeps a slot's bootstrap duty cycle under 30% even
/// against the worst real-application bootstrap this repository has measured
/// (403 ms), and that worst case only occurs when every request is already
/// timing out.
pub const MIN_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
/// Largest configurable `request_timeout`. An application that legitimately
/// runs longer than an hour does not belong behind a synchronous HTTP request.
pub const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(3600);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// `CREATE_NO_WINDOW` process creation flag; see the worker spawn.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How long a generation must stay READY, with at least one successful
/// request, before its slot's failure history is forgiven.
///
/// Measured from the instant the generation reached READY, so bootstrap time
/// is excluded. Three times the default `request_timeout`: a generation that has served
/// successfully for longer than its own worst-case single-request budget,
/// three times over, has demonstrated more than "did not crash immediately".
///
/// This stays time based on purpose. Resetting on successful request *count*
/// would tie the respawn rate to application throughput, because a crash loop
/// reaches any request threshold sooner the faster the pool serves. A time
/// threshold bounds the worst-case respawn rate at `60 / 15 = 4` spawns per
/// minute per slot regardless of load.
const STABILITY_RESET_PERIOD: Duration = Duration::from_secs(15);
/// Failure count after which replacement leaves the fast backoff ladder and
/// enters the bounded cooldown band. Slots are never permanently retired.
const MAX_CONSECUTIVE_FAILURES: usize = 10;
/// First cooldown delay once the backoff ladder is exhausted.
const COOLDOWN_BASE: Duration = Duration::from_secs(30);
/// Ceiling for the cooldown band. A slot that can never start is retried at
/// this interval forever, which is the entire cost of never requiring an
/// operator restart after a transient host problem.
const COOLDOWN_MAX: Duration = Duration::from_secs(300);
/// How long a failed transaction waits for its worker's exit status.
const EXIT_STATUS_WAIT: Duration = Duration::from_millis(200);
/// Least time between two reports of a full queue by one pool.
const QUEUE_FULL_NOTICE_INTERVAL: Duration = Duration::from_secs(10);
/// How often a reload looks whether every worker has been replaced.
const RELOAD_POLL_INTERVAL: Duration = Duration::from_millis(25);
const RECYCLE_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Least time between two readings of one worker's resident memory.
const MEMORY_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a pool must have no live worker before that is worth reporting.
///
/// A pool briefly drops to zero live workers during any ordinary replacement,
/// for exactly as long as the new child takes to reach READY. That is measured
/// at 38 ms for the test fixture and 58-403 ms for real Laravel applications
/// (`doc/BENCHMARKS.md`), so a threshold above the worst of those keeps routine
/// churn silent while still reporting anything a client could notice: the
/// backoff ladder holds a slot down for up to 5 s and the cooldown band for 30
/// to 300 s. One second is about 2.5 times the worst measured bootstrap.
const POOL_OUTAGE_NOTICE_AFTER: Duration = Duration::from_secs(1);
/// How many times a single job may be queued again after a worker proved it
/// never received the request. One covers the case this exists for -- a worker
/// that died while idle, detected by the next request -- while keeping a
/// crash-looping pool from bouncing one job between dead generations.
const MAX_NOT_STARTED_REDISPATCHES: u8 = 1;

#[derive(Clone)]
pub struct PhpWorkerConfig {
    pub executable: PathBuf,
    pub script: PathBuf,
    /// Extra environment for the child, on top of the server's own environment.
    /// The pool never reads these; they exist so a worker script can be told
    /// where its application lives without the server knowing what it is.
    /// A `BTreeMap` keeps the spawn order deterministic.
    pub env: BTreeMap<String, String>,
    /// Lets the worker send its response before its per-request cleanup
    /// (`php.respond_before_cleanup`). The child is told through
    /// [`RESPOND_BEFORE_CLEANUP_ENV`]; the slot stays busy until the worker
    /// reports the cleanup done, so no request reaches a generation whose
    /// cleanup has not finished.
    pub respond_before_cleanup: bool,
    /// Largest response, in bytes, the worker may send (`php.max_response_size`).
    /// A response larger than one frame arrives in parts; a worker that goes
    /// past this ceiling fails its request and is replaced.
    pub max_response_size: usize,
    /// Largest HTTP request body, in bytes, handed to a worker
    /// (`php.max_request_body`); a larger one is `413`.
    pub max_request_body: usize,
    /// Boots the application once and forks the workers from that process
    /// (`php.prefork`, Linux only). See `php_prefork`.
    pub prefork: bool,
    /// PHP's `memory_limit`, passed as `-d memory_limit=`. `None` leaves it to
    /// the PHP binary's own settings.
    pub memory_limit: Option<Arc<str>>,
    /// OPcache and JIT in the workers (`php.opcache`).
    pub opcache: PoolOpcache,
}

/// Default `php.max_response_size`: 512 MiB. A response larger than one
/// protocol frame (8 MiB) is collected from parts up to this size.
pub const DEFAULT_MAX_RESPONSE_SIZE: usize = 512 * 1024 * 1024;

impl Default for PhpWorkerConfig {
    fn default() -> Self {
        Self {
            executable: PathBuf::new(),
            script: PathBuf::new(),
            env: BTreeMap::new(),
            respond_before_cleanup: false,
            max_response_size: DEFAULT_MAX_RESPONSE_SIZE,
            max_request_body: MAX_REQUEST_BODY,
            prefork: false,
            memory_limit: None,
            opcache: PoolOpcache::default(),
        }
    }
}

/// The variable that tells a worker script it may answer before its cleanup.
/// Set only from `php.respond_before_cleanup` and removed otherwise, so an
/// inherited or `php.env` value cannot turn the mode on by itself.
pub const RESPOND_BEFORE_CLEANUP_ENV: &str = "HAMSTER_RESPOND_BEFORE_CLEANUP";

/// The variable that tells a worker script how large a response the pool
/// accepts (`php.max_response_size`), so an adapter can answer 500 for a
/// response it cannot send instead of sending it and losing its generation.
/// Always set from the configuration; `php.env` cannot set it.
pub const MAX_RESPONSE_SIZE_ENV: &str = "HAMSTER_MAX_RESPONSE_SIZE";

/// The variable that tells a worker script to boot once and fork its workers
/// (`php.prefork`). Set only for the prefork parent; `php.env` cannot set it.
pub const PREFORK_ENV: &str = "HAMSTER_PREFORK";

/// Redacts environment values. Operators put database and cache credentials in
/// `php.env`, so a derived `Debug` would put them in whatever log or panic
/// message first formats a configuration. Names stay visible because they are
/// what makes a misconfiguration diagnosable.
impl fmt::Debug for PhpWorkerConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PhpWorkerConfig")
            .field("executable", &self.executable)
            .field("script", &self.script)
            .field("env", &RedactedEnv(&self.env))
            .field("respond_before_cleanup", &self.respond_before_cleanup)
            .field("max_response_size", &self.max_response_size)
            .field("max_request_body", &self.max_request_body)
            .field("prefork", &self.prefork)
            .field("memory_limit", &self.memory_limit)
            .field("opcache", &self.opcache)
            .finish()
    }
}

struct RedactedEnv<'a>(&'a BTreeMap<String, String>);

impl fmt::Debug for RedactedEnv<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_map()
            .entries(self.0.keys().map(|name| (name, "<redacted>")))
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct PhpWorkerPoolConfig {
    pub worker: PhpWorkerConfig,
    /// How this pool names itself in diagnostics, normally its location path.
    ///
    /// Only one `php_worker` location is permitted today, so every line this
    /// appears on is currently unambiguous without it. It exists so that the
    /// diagnostics do not have to be revisited when more than one pool becomes
    /// possible, and so an operator greps one pool's lines by the same string
    /// they configured.
    pub label: Arc<str>,
    pub workers: usize,
    pub queue_capacity: usize,
    /// Ceiling on one application transaction for this pool. Exceeding it
    /// kills the worker, so the value also bounds the slot's worst-case
    /// respawn rate; `config` enforces the floor that keeps that bound useful.
    pub request_timeout: Duration,
    /// Budget for each generation of this pool to reach READY, initial and
    /// replacement alike.
    pub startup_timeout: Duration,
    pub max_requests: Option<u64>,
    pub max_worker_age: Option<Duration>,
    /// Resident memory, in bytes, past which a generation is replaced once the
    /// request that took it there has finished. Soft: a request is never cut
    /// short for it. Linux and Windows; `config` rejects it elsewhere.
    pub max_worker_memory: Option<u64>,
    /// How long a generation that has served a request may stay idle before
    /// it is replaced. PHP rarely returns memory to the system, so a worker
    /// that once served a heavy request keeps it until replaced.
    pub max_idle_time: Option<Duration>,
    /// A request answered later than this is written to the server log.
    pub slow_request: Option<Duration>,
    /// The process-wide request-body ceiling. Every PHP pool compiled from one
    /// configuration shares one budget, because the resource being bounded is
    /// process memory, not a pool.
    pub body_budget: Arc<BodyBudget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerLifecycleState {
    Starting,
    Backoff,
    Bootstrapping,
    Ready,
    Busy,
    Recycling,
    Unavailable,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerSpawnReason {
    Initial,
    Respawn,
    MaxRequests,
    MaxAge,
    /// The previous generation passed `max_worker_memory`.
    MaxMemory,
    /// The previous generation stayed idle for `max_idle_time`.
    MaxIdle,
    /// A worker reload replaced the previous generation
    /// ([`PhpWorkerPool::reload`]).
    Reload,
}

impl WorkerSpawnReason {
    /// A planned recycle, which holds the pool's one recycle permit until the
    /// replacement is ready, as opposed to a first start or a respawn.
    pub fn is_planned(self) -> bool {
        matches!(
            self,
            Self::MaxRequests | Self::MaxAge | Self::MaxMemory | Self::MaxIdle | Self::Reload
        )
    }
}

#[derive(Clone, Debug)]
pub struct WorkerSnapshot {
    pub slot: usize,
    pub generation: u64,
    pub pid: Option<u32>,
    pub state: WorkerLifecycleState,
    pub spawn_reason: WorkerSpawnReason,
    pub request_count: u64,
    pub spawned_at: Option<Instant>,
    pub consecutive_failures: usize,
    /// When the slot's first generation after its last counted failure
    /// reached READY; `None` from a counted failure until then.
    ///
    /// Failure history is forgiven from this instant, not from the current
    /// generation's own READY, because a generation replaced by an execution
    /// timeout or a planned recycle is not a failure: with `max_requests`
    /// under load, or a slow route that times out, generations rarely live 15
    /// seconds, and history measured per generation was never forgiven, so a
    /// rare crash per slot climbed to the multi-minute cooldown.
    pub failure_free_since: Option<Instant>,
    /// Generations of this slot killed by the application execution timeout.
    ///
    /// Deliberately separate from `consecutive_failures`: it never decays and
    /// never schedules anything, so it stays a faithful count of how often the
    /// application ran past its deadline on this slot.
    pub execution_timeouts: u64,
    pub last_exit_reason: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PoolSnapshot {
    pub target_workers: usize,
    /// Workers that exist and have reached READY, whether idle or serving.
    ///
    /// This is the pool's health signal and the one `execute` gates its 503
    /// on. Compare it against `target_workers`, never `ready_workers`.
    pub live_workers: usize,
    /// Workers that are READY *and idle*.
    ///
    /// `mark_busy` decrements this, so it is a measure of spare capacity, not
    /// of health: a completely healthy pool serving at full concurrency
    /// reports zero. Measured at 20% of samples on a four-worker pool that
    /// served 23,072 requests without a single failure. Do not build a
    /// degradation check on it.
    pub ready_workers: usize,
    pub total_respawns: u64,
    pub total_execution_timeouts: u64,
    pub workers: Vec<WorkerSnapshot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServingPhase {
    Serving,
    ShuttingDown,
}

struct SpawnGate {
    phase: StdMutex<ServingPhase>,
}

impl SpawnGate {
    fn new() -> Self {
        Self {
            phase: StdMutex::new(ServingPhase::Serving),
        }
    }

    fn begin_shutdown(&self) {
        *self.phase.lock().unwrap_or_else(|error| error.into_inner()) = ServingPhase::ShuttingDown;
    }

    fn is_serving(&self) -> bool {
        *self.phase.lock().unwrap_or_else(|error| error.into_inner()) == ServingPhase::Serving
    }
}

async fn wait_for_shutdown_phase(phase: &mut watch::Receiver<ServingPhase>) {
    loop {
        if *phase.borrow() == ServingPhase::ShuttingDown || phase.changed().await.is_err() {
            return;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerState {
    Starting,
    Ready,
    Busy,
    Unavailable,
    Stopped,
}

#[derive(Clone, Debug)]
pub struct WorkerStart {
    pub pid: u32,
    pub elapsed: Duration,
    /// The pool this worker belongs to, so a startup line names its pool.
    pub label: Arc<str>,
}

#[derive(Debug)]
pub enum PhpWorkerError {
    Spawn {
        executable: PathBuf,
        source: io::Error,
    },
    Startup(String),
    StartupCleanup {
        source: Box<PhpWorkerError>,
        cleanup: Vec<String>,
    },
    Unavailable(String),
    Request(String),
    /// The worker failed while it was provably still ignorant of the request:
    /// the process was already gone before a byte was written, or the frame
    /// write failed without transferring anything. The job may be dispatched
    /// again; every other failure may not.
    NotStarted(String),
    /// The application did not answer within its configured `request_timeout`.
    ///
    /// This is a *possibly-started* failure and is treated as such everywhere
    /// that matters: the worker is still killed and reaped, and the job is
    /// never dispatched again. It is separated from `Request` only so the
    /// lifecycle supervisor can tell an application that ran too long from a
    /// slot that cannot run, because those need opposite recovery policies.
    ExecutionTimeout(String),
    Shutdown(String),
}

/// A failed transaction plus the two facts the caller classifies it by.
///
/// `started` decides whether its job may be dispatched again and is the older,
/// stricter of the two. `timed_out` decides only which recovery policy the
/// slot receives; it never widens what may be retried, because a deadline that
/// expires says nothing about how far PHP got.
struct TransactionFailure {
    started: bool,
    timed_out: bool,
    message: String,
}

impl fmt::Display for PhpWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { executable, source } => {
                write!(
                    formatter,
                    "cannot spawn PHP {}: {source}",
                    executable.display()
                )
            }
            Self::Startup(message) => write!(formatter, "PHP worker startup failed: {message}"),
            Self::StartupCleanup { source, cleanup } => {
                write!(formatter, "{source}")?;
                for failure in cleanup {
                    write!(formatter, "; additional startup cleanup failure: {failure}")?;
                }
                Ok(())
            }
            Self::Unavailable(message) => write!(formatter, "PHP worker unavailable: {message}"),
            Self::Request(message) => write!(formatter, "PHP worker request failed: {message}"),
            Self::NotStarted(message) => write!(
                formatter,
                "PHP worker failed before the request started: {message}"
            ),
            Self::ExecutionTimeout(message) => write!(
                formatter,
                "PHP application exceeded its execution timeout: {message}"
            ),
            Self::Shutdown(message) => write!(formatter, "PHP worker shutdown failed: {message}"),
        }
    }
}

impl std::error::Error for PhpWorkerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } => Some(source),
            Self::StartupCleanup { source, .. } => Some(source.as_ref()),
            Self::Startup(_)
            | Self::Unavailable(_)
            | Self::Request(_)
            | Self::NotStarted(_)
            | Self::ExecutionTimeout(_)
            | Self::Shutdown(_) => None,
        }
    }
}

/// The result of [`PhpWorker::begin`].
///
/// With `pending_body` set, the response's body is still in the pipe:
/// [`PhpWorker::finish_body`] must read it before the worker does anything
/// else, cleanup included.
pub(crate) struct Begun {
    pub response: WorkerResponse,
    pub pending_body: Option<PendingBody>,
    pub pending_cleanup: Option<PendingCleanup>,
}

/// The rest of a response that the worker task passes on to the client's
/// body as it reads it: one sent in parts, or a stream.
pub(crate) enum PendingBody {
    Parts {
        sender: WorkerBodySender,
        first: bytes::Bytes,
        rest: PartReader,
        body_length: usize,
        deadline: Instant,
        /// Whether the worker is free once the body is read, or still owes
        /// CLEANUP_DONE.
        complete: bool,
    },
    Stream {
        sender: WorkerStreamSender,
        first: bytes::Bytes,
        request_id: u64,
        #[cfg(target_os = "linux")]
        link: std::sync::Arc<crate::stream_lane::StreamLink>,
    },
}

/// The most read from the pipe into one piece of a streamed body.
const BODY_PIECE: usize = 1024 * 1024;

/// A response that was sent before the worker's cleanup finished.
#[derive(Debug)]
pub(crate) struct PendingCleanup {
    request_id: u64,
    deadline: Instant,
}

/// A request frame that is already in the worker's stdin.
#[derive(Debug)]
pub(crate) struct SentRequest {
    request_id: u64,
    /// The request's execution deadline, counted from when it was written.
    deadline: Instant,
}

/// The largest request frame written while the previous request still cleans
/// up. PHP reads nothing until CLEANUP_DONE, so the whole frame has to fit in
/// the pipe; Linux and Windows both give at least 64 KiB.
const OVERLAP_FRAME_LIMIT: usize = 32 * 1024;

/// A cleanup at most this long is worth waiting for: the worker that has just
/// answered still has the application's code and data in its CPU caches, and
/// an idle one takes longer than this to load them again.
const BRIEF_CLEANUP: Duration = Duration::from_millis(1);

/// Cleanups in a row that have to be brief before a worker whose last long
/// one kept a job waiting is preferred again.
const BRIEF_CLEANUPS_TO_TRUST: u8 = 16;

/// What became of the next job while the previous request cleaned up.
pub(crate) enum Overlap<T> {
    /// No job arrived.
    Nothing,
    /// A job arrived and was not written: its frame was too large to wait in
    /// the pipe, or it could not be encoded.
    Held(T),
    /// The job's request is in the worker's stdin. PHP reads it only after
    /// CLEANUP_DONE, so if cleanup fails it may have been read by nobody, but
    /// that cannot be proved and it is failed, never sent again.
    Sent(T, SentRequest),
    /// The job was held for a brief cleanup that turned out long, and went to
    /// another worker.
    Moved,
    /// Writing the job's request failed. `started` is whether any byte moved.
    WriteFailed { job: T, started: bool },
}

#[derive(Clone, Copy)]
struct WorkerTimeouts {
    startup: Duration,
    request: Duration,
    shutdown: Duration,
}

impl Default for WorkerTimeouts {
    fn default() -> Self {
        Self {
            startup: DEFAULT_STARTUP_TIMEOUT,
            request: DEFAULT_REQUEST_TIMEOUT,
            shutdown: SHUTDOWN_TIMEOUT,
        }
    }
}

pub struct PhpWorker {
    config: PhpWorkerConfig,
    timeouts: WorkerTimeouts,
    /// The owning pool's label, carried so the child's own standard error can
    /// be attributed. Application output is the line that most needs a pool
    /// name once more than one application can be served.
    label: Arc<str>,
    inner: WorkerSlot,
    /// The pool's prefork parent under `php.prefork`: the worker is forked
    /// from it instead of spawned.
    #[cfg(target_os = "linux")]
    zygote: Option<Arc<crate::php_prefork::Zygote>>,
}

enum WorkerSlot {
    Starting,
    Running(Box<RunningWorker>),
    Unavailable(String),
    Stopped,
}

/// Read buffer on a worker's output. A response up to this size, header and
/// body, is read in one system call; a larger one is read straight into its
/// own buffer once this one is empty.
const WORKER_READ_BUFFER: usize = 16 * 1024;

struct RunningWorker {
    child: WorkerProcess,
    stdin: WorkerInput,
    /// Buffered so that a frame's length prefix and the bytes after it, when
    /// the worker wrote them together, arrive in one read instead of two.
    stdout: BufReader<WorkerOutput>,
    /// Drains the process's standard error. A forked worker writes to its
    /// prefork parent's, which the parent's own task drains.
    stderr_task: Option<JoinHandle<()>>,
    pid: u32,
    next_request_id: u64,
    state: WorkerState,
    /// The worker's shared body file, for RESPONSE_SHARED (Linux).
    #[cfg(target_os = "linux")]
    shared_body: Option<std::fs::File>,
    /// The worker's stream ring, for STREAM_CHUNK_SHARED (Linux).
    #[cfg(target_os = "linux")]
    ring: Option<std::sync::Arc<stream_ring::StreamRing>>,
}

impl RunningWorker {
    async fn stderr_drained(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            let _ = task.await;
        }
    }
}

/// The worker's process: one Hamster spawned, or one forked by a prefork
/// parent and watched through a pidfd.
enum WorkerProcess {
    Spawned(Child),
    #[cfg(target_os = "linux")]
    Forked(crate::php_prefork::ForkedProcess),
}

/// How a worker's process ended, as far as Hamster can tell. A forked
/// worker's status goes to its prefork parent.
struct ExitReport(Option<ExitStatus>);

impl ExitReport {
    fn success(&self) -> bool {
        self.0.is_none_or(|status| status.success())
    }
}

impl fmt::Display for ExitReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(status) => write!(formatter, "{status}")?,
            None => {
                formatter.write_str("unknown (a forked worker reports to its prefork parent)")?;
            }
        }
        out_of_memory::explain(self.0, formatter)
    }
}

/// Says when a worker's death was the kernel's out-of-memory killer.
///
/// All the server sees is a closed pipe and SIGKILL, which reads like a bug
/// in either program, while the cause is a container too small for its
/// workers. The control group counts those kills, so when it has a new one
/// the answer is certain; otherwise SIGKILL alone is only worth a hint.
mod out_of_memory {
    use std::{fmt, process::ExitStatus, sync::OnceLock};

    use crate::host_limits;

    static KILLS_AT_START: OnceLock<Option<u64>> = OnceLock::new();

    /// Remembers the count before the first worker starts: a restarted
    /// service may inherit a group with kills of its own.
    pub(super) fn watch() {
        KILLS_AT_START.get_or_init(host_limits::out_of_memory_kills);
    }

    pub(super) fn explain(
        status: Option<ExitStatus>,
        formatter: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        #[cfg(unix)]
        let killed =
            status.map(|status| std::os::unix::process::ExitStatusExt::signal(&status) == Some(9));
        #[cfg(not(unix))]
        let killed = status.map(|_| false);
        if killed == Some(false) {
            return Ok(());
        }
        let kills = KILLS_AT_START
            .get()
            .copied()
            .flatten()
            .zip(host_limits::out_of_memory_kills())
            .map_or(0, |(before, now)| now.saturating_sub(before));
        if kills > 0 {
            let limit = host_limits::detect()
                .memory
                .map_or_else(String::new, |memory| format!(" with {}", memory.describe()));
            write!(
                formatter,
                " (out of memory{limit}: the kernel has killed {kills} process(es) here since the server started; \
                 lower the worker count or memory_limit, or allow more memory, doc/PHP_SIZING.md)"
            )
        } else if killed == Some(true) {
            formatter.write_str(
                " (often the kernel's out-of-memory killer; check the machine's kernel log)",
            )
        } else {
            Ok(())
        }
    }
}

impl WorkerProcess {
    async fn wait(&mut self) -> io::Result<ExitReport> {
        match self {
            Self::Spawned(child) => child.wait().await.map(|status| ExitReport(Some(status))),
            #[cfg(target_os = "linux")]
            Self::Forked(process) => process.wait().await.map(ExitReport),
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitReport>> {
        match self {
            Self::Spawned(child) => child
                .try_wait()
                .map(|status| status.map(|status| ExitReport(Some(status)))),
            #[cfg(target_os = "linux")]
            Self::Forked(process) => process
                .try_wait()
                .map(|exited| exited.then_some(ExitReport(None))),
        }
    }

    /// Whether the process has already exited, as far as the reactor knows,
    /// without a system call: the wait future is polled once and dropped.
    /// Linux watches a worker through a pidfd, whose readiness the reactor
    /// records as soon as the process ends; `try_wait` would ask the kernel
    /// with `waitpid` on every request. Without a pidfd Tokio's own poll
    /// calls `waitpid`, which is what `try_wait` did.
    fn exited_now(&mut self) -> io::Result<Option<ExitReport>> {
        let wait = std::pin::pin!(self.wait());
        match std::future::Future::poll(wait, &mut Context::from_waker(std::task::Waker::noop())) {
            Poll::Ready(report) => report.map(Some),
            Poll::Pending => Ok(None),
        }
    }

    async fn terminate(&mut self) {
        match self {
            Self::Spawned(child) => terminate_child(child).await,
            #[cfg(target_os = "linux")]
            Self::Forked(process) => {
                let _ = process.kill();
                let _ = process.wait().await;
            }
        }
    }
}

/// The worker's protocol input: its standard input, or a forked worker's
/// connection.
enum WorkerInput {
    #[cfg_attr(windows, allow(dead_code))]
    Pipe(ChildStdin),
    #[cfg(target_os = "linux")]
    Socket(tokio::net::unix::OwnedWriteHalf),
    /// A spawned worker's stdin on Windows ([`windows_pipes`]).
    #[cfg(windows)]
    NamedPipe(tokio::net::windows::named_pipe::NamedPipeServer),
}

/// The worker's protocol output: its standard output, or a forked worker's
/// connection.
enum WorkerOutput {
    /// Not on Linux, where a spawned worker's stdout comes with a bulk
    /// socket.
    #[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
    Pipe(ChildStdout),
    /// A spawned worker's stdout on Windows ([`windows_pipes`]).
    #[cfg(windows)]
    NamedPipe(tokio::net::windows::named_pipe::NamedPipeServer),
    /// A forked worker's socket.
    #[cfg(target_os = "linux")]
    Socket(tokio::net::unix::OwnedReadHalf),
    /// A spawned worker's stdout pipe with its bulk socket.
    #[cfg(target_os = "linux")]
    Split(Box<worker_bulk::SplitOutput>),
}

impl AsyncWrite for WorkerInput {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_write(context, buffer),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => Pin::new(socket).poll_write(context, buffer),
            #[cfg(windows)]
            Self::NamedPipe(pipe) => Pin::new(pipe).poll_write(context, buffer),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_write_vectored(context, buffers),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => Pin::new(socket).poll_write_vectored(context, buffers),
            #[cfg(windows)]
            Self::NamedPipe(pipe) => Pin::new(pipe).poll_write_vectored(context, buffers),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Pipe(pipe) => pipe.is_write_vectored(),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => socket.is_write_vectored(),
            #[cfg(windows)]
            Self::NamedPipe(pipe) => pipe.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_flush(context),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => Pin::new(socket).poll_flush(context),
            #[cfg(windows)]
            Self::NamedPipe(pipe) => Pin::new(pipe).poll_flush(context),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_shutdown(context),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => Pin::new(socket).poll_shutdown(context),
            #[cfg(windows)]
            Self::NamedPipe(pipe) => Pin::new(pipe).poll_shutdown(context),
        }
    }
}

impl AsyncRead for WorkerOutput {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_read(context, buffer),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => Pin::new(socket).poll_read(context, buffer),
            #[cfg(target_os = "linux")]
            Self::Split(split) => Pin::new(split.as_mut()).poll_read(context, buffer),
            #[cfg(windows)]
            Self::NamedPipe(pipe) => Pin::new(pipe).poll_read(context, buffer),
        }
    }
}

impl PhpWorker {
    pub fn new(config: PhpWorkerConfig) -> Self {
        Self::with_timeouts(config, WorkerTimeouts::default())
    }

    fn with_label(config: PhpWorkerConfig, timeouts: WorkerTimeouts, label: Arc<str>) -> Self {
        Self {
            config,
            timeouts,
            label,
            inner: WorkerSlot::Starting,
            #[cfg(target_os = "linux")]
            zygote: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn use_zygote(&mut self, zygote: Option<Arc<crate::php_prefork::Zygote>>) {
        self.zygote = zygote;
    }

    /// Starts this worker as a fork of the pool's prefork parent.
    #[cfg(target_os = "linux")]
    async fn start_forked(
        &mut self,
        zygote: &crate::php_prefork::Zygote,
        spawn_gate: Option<&SpawnGate>,
        shutdown_phase: Option<&mut watch::Receiver<ServingPhase>>,
        started: Instant,
    ) -> Result<WorkerStart, PhpWorkerError> {
        if spawn_gate.is_some_and(|gate| !gate.is_serving()) {
            return Err(PhpWorkerError::Startup(
                "pool shutdown started before process spawn".to_owned(),
            ));
        }
        let fork = zygote.fork(self.timeouts.startup);
        let forked = match shutdown_phase {
            Some(shutdown_phase) => tokio::select! {
                forked = fork => forked,
                () = wait_for_shutdown_phase(shutdown_phase) => {
                    Err("pool shutdown interrupted replacement bootstrap".to_owned())
                }
            },
            None => fork.await,
        };
        let forked = match forked {
            Ok(forked) => forked,
            Err(message) => {
                self.inner = WorkerSlot::Unavailable(message.clone());
                return Err(PhpWorkerError::Startup(message));
            }
        };
        let (stdout, stdin) = forked.stream.into_split();
        let report = WorkerStart {
            pid: forked.pid,
            elapsed: started.elapsed(),
            label: Arc::clone(&self.label),
        };
        self.inner = WorkerSlot::Running(Box::new(RunningWorker {
            child: WorkerProcess::Forked(forked.process),
            stdin: WorkerInput::Socket(stdin),
            stdout: BufReader::with_capacity(WORKER_READ_BUFFER, WorkerOutput::Socket(stdout)),
            #[cfg(target_os = "linux")]
            shared_body: None,
            #[cfg(target_os = "linux")]
            ring: None,
            stderr_task: None,
            pid: forked.pid,
            next_request_id: 1,
            state: WorkerState::Ready,
        }));
        Ok(report)
    }

    /// Builds a worker whose READY and transaction deadlines come from its
    /// pool's configuration. The shutdown deadline stays fixed: it bounds
    /// Hamster's own SHUTDOWN handshake, not the application.
    fn with_pool_timeouts(
        config: PhpWorkerConfig,
        startup: Duration,
        request: Duration,
        label: Arc<str>,
    ) -> Self {
        Self::with_label(
            config,
            WorkerTimeouts {
                startup,
                request,
                ..WorkerTimeouts::default()
            },
            label,
        )
    }

    fn with_timeouts(config: PhpWorkerConfig, timeouts: WorkerTimeouts) -> Self {
        Self::with_label(config, timeouts, Arc::from("php"))
    }

    pub async fn start(&mut self) -> Result<WorkerStart, PhpWorkerError> {
        self.start_inner(None, None).await
    }

    async fn start_guarded(
        &mut self,
        spawn_gate: &SpawnGate,
        shutdown_phase: Option<&mut watch::Receiver<ServingPhase>>,
    ) -> Result<WorkerStart, PhpWorkerError> {
        self.start_inner(Some(spawn_gate), shutdown_phase).await
    }

    async fn start_inner(
        &mut self,
        spawn_gate: Option<&SpawnGate>,
        shutdown_phase: Option<&mut watch::Receiver<ServingPhase>>,
    ) -> Result<WorkerStart, PhpWorkerError> {
        if !matches!(self.inner, WorkerSlot::Starting) {
            return Err(PhpWorkerError::Startup(
                "worker start was requested more than once".to_owned(),
            ));
        }

        // `server::run` and `RuntimeConfig::start_workers` establish this at
        // their ownership boundaries. Keep the final spawn primitive fail
        // closed as well so a direct pool/worker caller cannot create an
        // uncontained PHP process. After the first call this is a OnceLock
        // read; replacement lifecycle logic remains unaware of Job Objects.
        #[cfg(windows)]
        crate::windows_child_containment::establish().map_err(|error| {
            PhpWorkerError::Startup(format!(
                "Windows PHP child containment could not be established: {error}"
            ))
        })?;

        let started = Instant::now();
        #[cfg(target_os = "linux")]
        if let Some(zygote) = self.zygote.clone() {
            return self
                .start_forked(&zygote, spawn_gate, shutdown_phase, started)
                .await;
        }
        let mut command = worker_command(&self.config);
        #[cfg(windows)]
        let pipes = windows_pipes::attach(&mut command)
            .await
            .map_err(|source| PhpWorkerError::Spawn {
                executable: self.config.executable.clone(),
                source,
            })?;
        #[cfg(target_os = "linux")]
        let shared_body = shared_body::attach(&mut command);
        #[cfg(target_os = "linux")]
        let ring = stream_ring::StreamRing::attach(&mut command);
        #[cfg(target_os = "linux")]
        let channel =
            worker_bulk::attach(&mut command).map_err(|source| PhpWorkerError::Spawn {
                executable: self.config.executable.clone(),
                source,
            })?;
        let mut child = if let Some(spawn_gate) = spawn_gate {
            let phase = spawn_gate
                .phase
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *phase == ServingPhase::ShuttingDown {
                return Err(PhpWorkerError::Startup(
                    "pool shutdown started before process spawn".to_owned(),
                ));
            }
            command.spawn()
        } else {
            command.spawn()
        }
        .map_err(|source| PhpWorkerError::Spawn {
            executable: self.config.executable.clone(),
            source,
        })?;
        // The command holds the child's ends of its stdio until dropped; the
        // worker's exit must be the last close, so that it reads as EOF.
        drop(command);
        #[cfg(target_os = "linux")]
        if let Some(ring) = &ring {
            ring.spawned();
        }
        let spawned_pid = child.id().ok_or_else(|| {
            PhpWorkerError::Startup("spawned PHP process has no process ID".to_owned())
        })?;
        #[cfg(target_os = "linux")]
        let (stdin, mut stdout) = channel.into_parent(&mut child).map_err(|error| {
            PhpWorkerError::Startup(format!(
                "PHP worker bulk socket could not be registered: {error}"
            ))
        })?;
        #[cfg(not(any(target_os = "linux", windows)))]
        let (stdin, mut stdout) = {
            let stdin = child.stdin.take().ok_or_else(|| {
                PhpWorkerError::Startup("PHP worker stdin was not piped".to_owned())
            })?;
            let stdout = child.stdout.take().ok_or_else(|| {
                PhpWorkerError::Startup("PHP worker stdout was not piped".to_owned())
            })?;
            (WorkerInput::Pipe(stdin), WorkerOutput::Pipe(stdout))
        };
        #[cfg(windows)]
        let (stdin, mut stdout, stderr_task) = (
            WorkerInput::NamedPipe(pipes.stdin),
            WorkerOutput::NamedPipe(pipes.stdout),
            spawn_stderr_drain(pipes.stderr, Arc::clone(&self.label)),
        );
        #[cfg(not(windows))]
        let stderr_task = {
            let stderr = child.stderr.take().ok_or_else(|| {
                PhpWorkerError::Startup("PHP worker stderr was not piped".to_owned())
            })?;
            spawn_stderr_drain(stderr, Arc::clone(&self.label))
        };

        let handshake = match shutdown_phase {
            Some(shutdown_phase) => {
                tokio::select! {
                    handshake = timeout(self.timeouts.startup, read_frame(&mut stdout)) => handshake,
                    _ = wait_for_shutdown_phase(shutdown_phase) => {
                        terminate_child(&mut child).await;
                        let _ = stderr_task.await;
                        let message = "pool shutdown interrupted replacement bootstrap".to_owned();
                        self.inner = WorkerSlot::Unavailable(message.clone());
                        return Err(PhpWorkerError::Startup(message));
                    }
                }
            }
            None => timeout(self.timeouts.startup, read_frame(&mut stdout)).await,
        };
        let ready = match handshake {
            Ok(Ok(payload)) => decode_ready(&payload).map_err(|error| error.to_string()),
            Ok(Err(error)) => Err(startup_io_context(&mut child, error).await),
            Err(_) => Err(format!(
                "READY timeout after {} ms",
                self.timeouts.startup.as_millis()
            )),
        };
        let ready = match ready {
            Ok(ready) if ready.pid == spawned_pid => ready,
            Ok(ready) => {
                terminate_child(&mut child).await;
                let _ = stderr_task.await;
                let message = format!(
                    "READY PID {} does not match spawned PID {spawned_pid}",
                    ready.pid
                );
                self.inner = WorkerSlot::Unavailable(message.clone());
                return Err(PhpWorkerError::Startup(message));
            }
            Err(message) => {
                terminate_child(&mut child).await;
                let _ = stderr_task.await;
                self.inner = WorkerSlot::Unavailable(message.clone());
                return Err(PhpWorkerError::Startup(message));
            }
        };

        let report = WorkerStart {
            pid: ready.pid,
            elapsed: started.elapsed(),
            label: Arc::clone(&self.label),
        };
        self.inner = WorkerSlot::Running(Box::new(RunningWorker {
            child: WorkerProcess::Spawned(child),
            stdin,
            stdout: BufReader::with_capacity(WORKER_READ_BUFFER, stdout),
            #[cfg(target_os = "linux")]
            shared_body,
            #[cfg(target_os = "linux")]
            ring,
            stderr_task: Some(stderr_task),
            pid: ready.pid,
            next_request_id: 1,
            state: WorkerState::Ready,
        }));
        Ok(report)
    }

    pub fn state(&self) -> WorkerState {
        match &self.inner {
            WorkerSlot::Starting => WorkerState::Starting,
            WorkerSlot::Running(worker) => worker.state,
            WorkerSlot::Unavailable(_) => WorkerState::Unavailable,
            WorkerSlot::Stopped => WorkerState::Stopped,
        }
    }

    /// Resolves when an idle worker's process exits on its own, and never
    /// otherwise. Waiting does not touch the protocol pipes, so it is safe to
    /// race against a job arriving.
    async fn exited_while_idle(&mut self) -> PhpWorkerError {
        let WorkerSlot::Running(worker) = &mut self.inner else {
            return pending().await;
        };
        let message = match worker.child.wait().await {
            Ok(status) => format!("process exited while idle with status {status}"),
            Err(error) => format!("cannot inspect worker process: {error}"),
        };
        self.inner = WorkerSlot::Unavailable(message.clone());
        PhpWorkerError::NotStarted(message)
    }

    pub fn pid(&self) -> Option<u32> {
        match &self.inner {
            WorkerSlot::Running(worker) => Some(worker.pid),
            WorkerSlot::Starting | WorkerSlot::Unavailable(_) | WorkerSlot::Stopped => None,
        }
    }

    /// Runs one request to completion, cleanup included. The pool uses
    /// [`Self::begin`] and [`Self::finish_cleanup`] instead, so that a response
    /// sent before cleanup reaches the client without waiting for it.
    #[cfg(test)]
    pub(crate) async fn execute(
        &mut self,
        request: &WorkerRequest,
    ) -> Result<WorkerResponse, PhpWorkerError> {
        let mut begun = self.begin(request).await?;
        if let Some(body) = begun.pending_body {
            // The body is read while it is pumped: a stream's channel is
            // bounded, so it would otherwise wait for a reader forever. Join
            // it so tests see one buffer.
            let mut stream = begun.response.stream.take().expect("a streamed body");
            let drain = async {
                let mut joined = Vec::new();
                while let Some(frame) = stream.frame().await {
                    let data = frame
                        .map_err(|error| PhpWorkerError::Request(error.to_string()))?
                        .into_data()
                        .expect("worker bodies only contain data");
                    joined.extend_from_slice(&data);
                }
                Ok::<_, PhpWorkerError>(joined)
            };
            let (pumped, joined) = tokio::join!(self.finish_body(body), drain);
            pumped?;
            begun.response.body = joined?.into();
        }
        if let Some(pending) = begun.pending_cleanup {
            self.finish_cleanup(pending).await?;
        }
        Ok(begun.response)
    }

    /// Sends the request and reads its response.
    ///
    /// With `pending_cleanup` set the response is final and may be delivered,
    /// but the worker is still busy: [`Self::finish_cleanup`] must succeed
    /// before it takes another request.
    pub(crate) async fn begin(&mut self, request: &WorkerRequest) -> Result<Begun, PhpWorkerError> {
        let sent = self.send_request(request).await?;
        self.receive_response(sent).await
    }

    /// Writes one request frame; the first half of [`Self::begin`].
    async fn send_request(
        &mut self,
        request: &WorkerRequest,
    ) -> Result<SentRequest, PhpWorkerError> {
        let started = Instant::now();
        let prior_exit = match &mut self.inner {
            WorkerSlot::Running(worker) => worker.child.exited_now(),
            WorkerSlot::Unavailable(reason) => {
                return Err(PhpWorkerError::Unavailable(reason.clone()));
            }
            WorkerSlot::Starting => {
                return Err(PhpWorkerError::Unavailable(
                    "worker has not completed startup".to_owned(),
                ));
            }
            WorkerSlot::Stopped => {
                return Err(PhpWorkerError::Unavailable("worker is stopped".to_owned()));
            }
        };
        let prior_exit = match prior_exit {
            Ok(status) => status,
            Err(error) => {
                let message = format!("cannot inspect worker process: {error}");
                fail_worker(&mut self.inner, &message).await;
                return Err(PhpWorkerError::Request(message));
            }
        };
        if let Some(status) = prior_exit {
            // The process was reaped before a single byte of this request was
            // written, so PHP demonstrably never saw it. This is the one class
            // of failure the never-retry invariant permits to be dispatched
            // again.
            let message = format!("process exited before request with status {status}");
            self.inner = WorkerSlot::Unavailable(message.clone());
            return Err(PhpWorkerError::NotStarted(message));
        }

        let deadline = started + self.timeouts.request;
        let written = {
            let WorkerSlot::Running(worker) = &mut self.inner else {
                unreachable!("running worker was checked above")
            };
            worker.state = WorkerState::Busy;
            let request_id = worker.next_request_id;
            worker.next_request_id = worker.next_request_id.wrapping_add(1).max(1);
            let frame = match encode_request_frame(request_id, request) {
                Ok(frame) => frame,
                Err(error) => {
                    worker.state = WorkerState::Ready;
                    return Err(PhpWorkerError::Request(error.to_string()));
                }
            };
            // Everything past a frame write that moved bytes is
            // possibly-started: PHP may already be executing, so those
            // failures must never be dispatched again.
            match tokio::time::timeout_at(
                deadline.into(),
                write_request_frame_tracked(&mut worker.stdin, &frame),
            )
            .await
            {
                Ok(Ok(())) => Ok(SentRequest {
                    request_id,
                    deadline,
                }),
                Ok(Err(error)) => Err(TransactionFailure {
                    started: error.transferred > 0,
                    timed_out: false,
                    message: error.to_string(),
                }),
                Err(_) => Err(self.timeout_failure()),
            }
        };
        match written {
            Ok(sent) => Ok(sent),
            Err(failure) => Err(self.fail_transaction(failure).await),
        }
    }

    /// Reads the response to a request already written; the second half of
    /// [`Self::begin`], also used for a request written during the previous
    /// request's cleanup.
    async fn receive_response(&mut self, sent: SentRequest) -> Result<Begun, PhpWorkerError> {
        let allow_before_cleanup = self.config.respond_before_cleanup;
        let limit = self.config.max_response_size;
        let read = {
            let WorkerSlot::Running(worker) = &mut self.inner else {
                return Err(PhpWorkerError::Request(
                    "worker stopped before answering".to_owned(),
                ));
            };
            let request_id = sent.request_id;
            let read = async {
                let start = read_response(&mut worker.stdout, limit, allow_before_cleanup).await?;
                #[cfg(target_os = "linux")]
                let start = match start {
                    ResponseStart::Shared {
                        mut head,
                        commit,
                        length,
                    } => {
                        head.body = shared_body::read(worker.shared_body.as_ref(), length)?;
                        ResponseStart::Whole(head, commit)
                    }
                    other => other,
                };
                let response_id = match &start {
                    ResponseStart::Shared { head, .. } => head.request_id,
                    ResponseStart::Whole(response, _) => response.request_id,
                    ResponseStart::Parts { head, .. } | ResponseStart::Stream { head, .. } => {
                        head.request_id
                    }
                };
                if response_id != request_id {
                    return Err(ProtocolError::Invalid(format!(
                        "response ID {response_id} does not match request ID {request_id}"
                    )));
                }
                Ok(start)
            };
            match tokio::time::timeout_at(sent.deadline.into(), read).await {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(error)) => Err(TransactionFailure {
                    started: true,
                    timed_out: false,
                    message: error.to_string(),
                }),
                // A timeout says nothing about how far PHP got, so it is
                // always treated as started and is never dispatched again.
                // `timed_out` changes only which recovery policy the slot
                // receives, never what may be retried.
                Err(_) => Err(self.timeout_failure()),
            }
        };

        let cleanup = |commit: ResponseCommit| match commit {
            ResponseCommit::Complete => None,
            ResponseCommit::CleanupPending => Some(PendingCleanup {
                request_id: sent.request_id,
                deadline: sent.deadline,
            }),
        };
        match read {
            Ok(ResponseStart::Whole(response, commit)) => {
                if commit == ResponseCommit::Complete
                    && let WorkerSlot::Running(worker) = &mut self.inner
                {
                    worker.state = WorkerState::Ready;
                }
                Ok(Begun {
                    response,
                    pending_body: None,
                    pending_cleanup: cleanup(commit),
                })
            }
            Ok(ResponseStart::Shared { .. }) => Err(self
                .fail_transaction(TransactionFailure {
                    started: true,
                    timed_out: false,
                    message: "RESPONSE_SHARED from a worker without a shared body file".to_owned(),
                })
                .await),
            Ok(ResponseStart::Parts {
                mut head,
                commit,
                first,
                body_length,
                rest,
            }) => {
                // The head goes to the client now; the body follows as the
                // worker task reads it, so the server never holds all of it.
                let (sender, body) = WorkerBody::channel(body_length as u64);
                head.stream = Some(body);
                Ok(Begun {
                    response: head,
                    pending_body: Some(PendingBody::Parts {
                        sender,
                        first,
                        rest,
                        body_length,
                        deadline: sent.deadline,
                        complete: commit == ResponseCommit::Complete,
                    }),
                    pending_cleanup: cleanup(commit),
                })
            }
            Ok(ResponseStart::Stream { mut head, first }) => {
                // The head goes to the client now, without a length; the
                // chunks follow as the worker writes them.
                let (sender, body) = WorkerBody::stream();
                #[cfg(target_os = "linux")]
                let link = std::sync::Arc::<crate::stream_lane::StreamLink>::default();
                #[cfg(target_os = "linux")]
                let body = body.with_link(std::sync::Arc::clone(&link));
                head.stream = Some(body);
                Ok(Begun {
                    response: head,
                    pending_body: Some(PendingBody::Stream {
                        sender,
                        first,
                        request_id: sent.request_id,
                        #[cfg(target_os = "linux")]
                        link,
                    }),
                    pending_cleanup: None,
                })
            }
            Err(failure) => Err(self.fail_transaction(failure).await),
        }
    }

    /// Reads the rest of a response that is still in the pipe and passes it
    /// to the client's body.
    pub(crate) async fn finish_body(&mut self, pending: PendingBody) -> Result<(), PhpWorkerError> {
        match pending {
            PendingBody::Parts {
                sender,
                first,
                rest,
                body_length,
                deadline,
                complete,
            } => {
                self.finish_parts(sender, first, rest, body_length, deadline, complete)
                    .await
            }
            PendingBody::Stream {
                sender,
                first,
                request_id,
                #[cfg(target_os = "linux")]
                link,
            } => {
                self.finish_stream(
                    sender,
                    first,
                    request_id,
                    #[cfg(target_os = "linux")]
                    &link,
                )
                .await
            }
        }
    }

    /// Passes a streamed response's chunks to the client until STREAM_END.
    ///
    /// Each chunk must arrive within the request timeout of the one before
    /// it, so a stream may last as long as its worker keeps writing (SSE
    /// with a heartbeat) while a worker that stops writing is caught. The
    /// channel to the client is bounded: a worker that writes faster than its
    /// client reads waits for it, up to the same timeout, after which the
    /// client counts as gone and its response is cut. A client that leaves is told to the worker with CANCEL,
    /// once; the worker still ends the stream, and the chunks it writes until
    /// then are read and dropped, so the pipe stays in step.
    async fn finish_stream(
        &mut self,
        sender: WorkerStreamSender,
        first: bytes::Bytes,
        request_id: u64,
        #[cfg(target_os = "linux")] link: &std::sync::Arc<crate::stream_lane::StreamLink>,
    ) -> Result<(), PhpWorkerError> {
        let idle = self.timeouts.request;
        let WorkerSlot::Running(worker) = &mut self.inner else {
            let _ = sender.try_send(Err(io::Error::other("PHP worker stopped mid-response")));
            return Err(PhpWorkerError::Request(
                "worker stopped before finishing its response".to_owned(),
            ));
        };
        enum Next {
            Frame(Result<Result<StreamFrame, ProtocolError>, tokio::time::error::Elapsed>),
            ClientGone,
        }
        // `None` once the client has gone, or stalled for the idle timeout:
        // the rest of the stream is then read and dropped.
        let mut sender = Some(sender);
        if !first.is_empty() {
            deliver(&mut sender, first, idle).await;
        }
        let mut cancelled = false;
        let failure = loop {
            if sender.as_ref().is_none_or(mpsc::Sender::is_closed) {
                sender = None;
                if !cancelled {
                    cancelled = true;
                    if let Err(error) =
                        write_frame(&mut worker.stdin, &encode_cancel(request_id)).await
                    {
                        break PhpWorkerError::Request(format!(
                            "telling the worker its client left failed: {error}"
                        ));
                    }
                }
            }
            let next = tokio::select! {
                frame = tokio::time::timeout(idle, read_stream_frame(&mut worker.stdout, request_id)) => {
                    Next::Frame(frame)
                }
                () = async {
                    match &sender {
                        Some(sender) => sender.closed().await,
                        None => std::future::pending().await,
                    }
                } => Next::ClientGone,
            };
            match next {
                Next::ClientGone => sender = None,
                Next::Frame(Err(_)) => {
                    break PhpWorkerError::ExecutionTimeout(format!(
                        "streamed response sent nothing for {} ms",
                        idle.as_millis()
                    ));
                }
                Next::Frame(Ok(Err(error))) => {
                    break PhpWorkerError::Request(format!(
                        "reading the streamed response failed: {error}"
                    ));
                }
                Next::Frame(Ok(Ok(StreamFrame::End))) => {
                    worker.state = WorkerState::Ready;
                    // The end goes after the chunks still queued for the
                    // client; the worker need not wait for them.
                    if let Some(sender) = sender
                        && let Err(mpsc::error::TrySendError::Full(end)) =
                            sender.try_send(Ok(bytes::Bytes::new()))
                    {
                        tokio::spawn(async move {
                            let _ = sender.send(end).await;
                        });
                    }
                    return Ok(());
                }
                Next::Frame(Ok(Ok(StreamFrame::Chunk(chunk)))) => {
                    if !chunk.is_empty() {
                        deliver(&mut sender, chunk, idle).await;
                    }
                }
                #[cfg(target_os = "linux")]
                Next::Frame(Ok(Ok(StreamFrame::DirectWanted))) => {
                    let socket = match &sender {
                        Some(client) => tokio::select! {
                            socket = link.request() => socket,
                            () = client.closed() => None,
                        },
                        None => None,
                    };
                    let sent = match worker.stdout.get_ref() {
                        WorkerOutput::Split(output) => {
                            crate::stream_lane::send_descriptor(output.bulk_fd(), socket.as_ref())
                        }
                        _ => Err(io::ErrorKind::Unsupported.into()),
                    };
                    if let Err(error) = sent {
                        break PhpWorkerError::Request(format!(
                            "lending the connection failed: {error}"
                        ));
                    }
                }
                #[cfg(target_os = "linux")]
                Next::Frame(Ok(Ok(StreamFrame::DirectDone(bytes)))) => link.wrote(bytes),
                #[cfg(not(target_os = "linux"))]
                Next::Frame(Ok(Ok(StreamFrame::DirectWanted | StreamFrame::DirectDone(_)))) => {}
                Next::Frame(Ok(Ok(StreamFrame::Shared { position, length }))) => {
                    #[cfg(target_os = "linux")]
                    if length >= stream_ring::LANE_BYTES && lane_enabled() {
                        match write_from_lane(
                            worker,
                            &mut sender,
                            link,
                            request_id,
                            position,
                            length,
                            idle,
                        )
                        .await
                        {
                            Some(Ok(true)) => {
                                worker.state = WorkerState::Ready;
                                if let Some(sender) = sender {
                                    let _ = sender.send(Ok(bytes::Bytes::new())).await;
                                }
                                return Ok(());
                            }
                            Some(Ok(false)) => continue,
                            Some(Err(error)) => {
                                break PhpWorkerError::Request(format!(
                                    "reading the streamed response failed: {error}"
                                ));
                            }
                            None => {}
                        }
                    }
                    #[cfg(target_os = "linux")]
                    let chunk = match &worker.ring {
                        Some(ring) => {
                            // Chunks right after it whose frames are already
                            // read in go out with it, as one view.
                            let length = length
                                + stream_ring::buffered_continuation(
                                    &mut worker.stdout,
                                    request_id,
                                    position.saturating_add(length),
                                );
                            ring.take(position, length)
                        }
                        None => Err(ProtocolError::Invalid(
                            "STREAM_CHUNK_SHARED from a worker without a stream ring".to_owned(),
                        )),
                    };
                    #[cfg(not(target_os = "linux"))]
                    let chunk: Result<bytes::Bytes, ProtocolError> = {
                        let _ = (position, length);
                        Err(ProtocolError::Invalid(
                            "STREAM_CHUNK_SHARED is Linux only".to_owned(),
                        ))
                    };
                    match chunk {
                        Ok(chunk) => deliver(&mut sender, chunk, idle).await,
                        Err(error) => {
                            break PhpWorkerError::Request(format!(
                                "reading the streamed response failed: {error}"
                            ));
                        }
                    }
                }
            }
        };
        if let Some(sender) = sender {
            // A full channel drops the error with the sender, which ends the
            // body as an error all the same.
            let _ = sender.try_send(Err(io::Error::other(failure.to_string())));
        }
        fail_worker(&mut self.inner, &failure.to_string()).await;
        Err(failure)
    }

    /// Reads the rest of a response sent in parts and passes each piece to
    /// the client's body.
    ///
    /// The response has already been handed to the client, so a failure here
    /// only cuts its body short and retires the generation, as a failed
    /// cleanup does. A client that has gone does not stop the read: the rest
    /// of the response is still in the pipe and is read and dropped, so the
    /// worker stays in step. The request's execution timeout covers the body
    /// as it covers the rest of the response.
    async fn finish_parts(
        &mut self,
        sender: WorkerBodySender,
        first: bytes::Bytes,
        mut rest: PartReader,
        body_length: usize,
        deadline: Instant,
        complete: bool,
    ) -> Result<(), PhpWorkerError> {
        let WorkerSlot::Running(worker) = &mut self.inner else {
            let _ = sender.send(Err(io::Error::other("PHP worker stopped mid-response")));
            return Err(PhpWorkerError::Request(
                "worker stopped before finishing its response".to_owned(),
            ));
        };
        let pump = async {
            let mut passed = first.len();
            if !first.is_empty() {
                let _ = sender.send(Ok(first));
            }
            while let Some(piece) = rest.next_piece(&mut worker.stdout, BODY_PIECE).await? {
                passed += piece.len();
                if passed > body_length {
                    return Err(ProtocolError::Invalid(format!(
                        "parts carry more than the {body_length}-byte body the response declares"
                    )));
                }
                // A closed receiver means the client left; keep reading.
                let _ = sender.send(Ok(piece));
            }
            if passed != body_length {
                return Err(ProtocolError::Invalid(format!(
                    "parts end {passed} bytes into a {body_length}-byte body"
                )));
            }
            Ok(())
        };
        let error = match tokio::time::timeout_at(deadline.into(), pump).await {
            Ok(Ok(())) => {
                if complete {
                    worker.state = WorkerState::Ready;
                }
                return Ok(());
            }
            Ok(Err(error)) => {
                PhpWorkerError::Request(format!("reading the response body failed: {error}"))
            }
            Err(_) => PhpWorkerError::ExecutionTimeout(format!(
                "response body did not arrive within {} ms",
                self.timeouts.request.as_millis()
            )),
        };
        let _ = sender.send(Err(io::Error::other(error.to_string())));
        fail_worker(&mut self.inner, &error.to_string()).await;
        Err(error)
    }

    fn timeout_failure(&self) -> TransactionFailure {
        TransactionFailure {
            started: true,
            timed_out: true,
            message: format!("timeout after {} ms", self.timeouts.request.as_millis()),
        }
    }

    async fn fail_transaction(&mut self, mut failure: TransactionFailure) -> PhpWorkerError {
        // A worker that broke off by itself is on its way out; how it ended
        // is the only clue to why, and the kill below would hide it.
        if !failure.timed_out
            && let WorkerSlot::Running(worker) = &mut self.inner
            && let Ok(Ok(status)) = timeout(EXIT_STATUS_WAIT, worker.child.wait()).await
        {
            failure.message = format!("{}; process ended with status {status}", failure.message);
        }
        // The kill is unconditional and stays that way. Protocol v1 has no
        // cancel frame, so an abandoned transaction's worker would write its
        // RESPONSE into the next request's read. The classification below
        // decides recovery policy, not whether the child is reaped.
        fail_worker(&mut self.inner, &failure.message).await;
        match (failure.timed_out, failure.started) {
            (true, _) => PhpWorkerError::ExecutionTimeout(failure.message),
            (false, true) => PhpWorkerError::Request(failure.message),
            (false, false) => PhpWorkerError::NotStarted(failure.message),
        }
    }

    /// Waits for CLEANUP_DONE after a response sent before cleanup.
    ///
    /// The response has already been handed to the client, so every failure
    /// here only retires the generation: the request is never dispatched again
    /// and its client is never told. The request's execution timeout covers
    /// response and cleanup together, exactly as it does when the worker
    /// cleans up first.
    pub(crate) async fn finish_cleanup(
        &mut self,
        pending: PendingCleanup,
    ) -> Result<(), PhpWorkerError> {
        let WorkerSlot::Running(worker) = &mut self.inner else {
            return Err(PhpWorkerError::Request(
                "worker stopped before reporting its cleanup".to_owned(),
            ));
        };
        let read = async {
            let payload = read_frame(&mut worker.stdout).await?;
            let request_id = decode_cleanup_done(&payload)?;
            if request_id != pending.request_id {
                return Err(ProtocolError::Invalid(format!(
                    "cleanup ID {request_id} does not match request ID {}",
                    pending.request_id
                )));
            }
            Ok(())
        };
        let result = match tokio::time::timeout_at(pending.deadline.into(), read).await {
            Ok(Ok(())) => {
                worker.state = WorkerState::Ready;
                return Ok(());
            }
            Ok(Err(error)) => {
                PhpWorkerError::Request(format!("cleanup after response failed: {error}"))
            }
            Err(_) => PhpWorkerError::ExecutionTimeout(format!(
                "cleanup after response did not finish within {} ms",
                self.timeouts.request.as_millis()
            )),
        };
        fail_worker(&mut self.inner, &result.to_string()).await;
        Err(result)
    }

    /// [`Self::finish_cleanup`], writing the next job's request while PHP
    /// cleans up.
    ///
    /// `next` yields the next job, if one arrives before CLEANUP_DONE. Its
    /// request is written at once when it fits in the pipe, so PHP can read it
    /// the moment it has reported its cleanup instead of waiting for Hamster
    /// to notice the report and dispatch. Waiting for CLEANUP_DONE has
    /// priority; the job is only taken while none has arrived.
    ///
    /// A job that `may_move` was sent here although another worker was free.
    /// It is not written, so that it can still leave: when the cleanup is not
    /// done within [`BRIEF_CLEANUP`], `move_on` passes it to a free worker,
    /// or returns it when there is none any more.
    pub(crate) async fn finish_cleanup_overlapping<T, F>(
        &mut self,
        pending: PendingCleanup,
        next: F,
        request_of: impl Fn(&T) -> &WorkerRequest,
        may_move: impl Fn(&T) -> bool,
        move_on: impl Fn(T) -> Option<T>,
    ) -> (Result<(), PhpWorkerError>, Overlap<T>)
    where
        F: Future<Output = Option<T>>,
    {
        let WorkerSlot::Running(worker) = &mut self.inner else {
            return (
                Err(PhpWorkerError::Request(
                    "worker stopped before reporting its cleanup".to_owned(),
                )),
                Overlap::Nothing,
            );
        };
        let RunningWorker {
            stdin,
            stdout,
            next_request_id,
            ..
        } = &mut **worker;
        let request_timeout = self.timeouts.request;
        let mut overlap = Overlap::Nothing;
        let outcome = {
            let overlap = &mut overlap;
            let read = async {
                let payload = read_frame(stdout).await?;
                let request_id = decode_cleanup_done(&payload)?;
                if request_id != pending.request_id {
                    return Err(ProtocolError::Invalid(format!(
                        "cleanup ID {request_id} does not match request ID {}",
                        pending.request_id
                    )));
                }
                Ok(())
            };
            let waited = async {
                tokio::pin!(read);
                tokio::pin!(next);
                let mut taken = false;
                let mut leaves_at: Option<Instant> = None;
                loop {
                    tokio::select! {
                        biased;
                        done = &mut read => return done,
                        job = &mut next, if !taken => {
                            taken = true;
                            let Some(job) = job else { continue };
                            if may_move(&job) {
                                *overlap = Overlap::Held(job);
                                leaves_at = Some(Instant::now() + BRIEF_CLEANUP);
                                continue;
                            }
                            let request_id = *next_request_id;
                            let frame = match encode_request_frame(request_id, request_of(&job)) {
                                Ok(frame) if frame.wire_len() <= OVERLAP_FRAME_LIMIT => frame,
                                _ => {
                                    *overlap = Overlap::Held(job);
                                    continue;
                                }
                            };
                            *next_request_id = next_request_id.wrapping_add(1).max(1);
                            let written_at = Instant::now();
                            let written = write_request_frame_tracked(stdin, &frame).await;
                            drop(frame);
                            match written {
                                Ok(()) => {
                                    *overlap = Overlap::Sent(
                                        job,
                                        SentRequest {
                                            request_id,
                                            deadline: written_at + request_timeout,
                                        },
                                    );
                                }
                                Err(error) => {
                                    *overlap = Overlap::WriteFailed {
                                        job,
                                        started: error.transferred > 0,
                                    };
                                    return Err(error.source);
                                }
                            }
                        }
                        () = async {
                            match leaves_at {
                                Some(at) => tokio::time::sleep_until(at.into()).await,
                                None => std::future::pending().await,
                            }
                        }, if leaves_at.is_some() => {
                            leaves_at = None;
                            if let Overlap::Held(job) = std::mem::replace(overlap, Overlap::Moved)
                                && let Some(job) = move_on(job)
                            {
                                *overlap = Overlap::Held(job);
                            }
                        }
                    }
                }
            };
            tokio::time::timeout_at(pending.deadline.into(), waited).await
        };
        let error = match outcome {
            Ok(Ok(())) => {
                if let WorkerSlot::Running(worker) = &mut self.inner {
                    worker.state = if matches!(overlap, Overlap::Sent(..)) {
                        WorkerState::Busy
                    } else {
                        WorkerState::Ready
                    };
                }
                return (Ok(()), overlap);
            }
            Ok(Err(error)) => {
                PhpWorkerError::Request(format!("cleanup after response failed: {error}"))
            }
            Err(_) => PhpWorkerError::ExecutionTimeout(format!(
                "cleanup after response did not finish within {} ms",
                self.timeouts.request.as_millis()
            )),
        };
        fail_worker(&mut self.inner, &error.to_string()).await;
        (Err(error), overlap)
    }

    /// Reads the response to a request written by
    /// [`Self::finish_cleanup_overlapping`].
    pub(crate) async fn receive_overlapped(
        &mut self,
        sent: SentRequest,
    ) -> Result<Begun, PhpWorkerError> {
        self.receive_response(sent).await
    }

    pub async fn shutdown(&mut self) -> Result<(), PhpWorkerError> {
        let slot = std::mem::replace(&mut self.inner, WorkerSlot::Stopped);
        let WorkerSlot::Running(mut worker) = slot else {
            return Ok(());
        };

        match worker.child.try_wait() {
            Ok(Some(_)) => {
                worker.stderr_drained().await;
                return Ok(());
            }
            Ok(None) => {}
            Err(error) => {
                worker.child.terminate().await;
                worker.stderr_drained().await;
                return Err(PhpWorkerError::Shutdown(format!(
                    "cannot inspect worker process: {error}"
                )));
            }
        }

        let shutdown_started = Instant::now();
        let graceful = timeout(self.timeouts.shutdown, async {
            write_frame(&mut worker.stdin, &encode_shutdown()).await?;
            let acknowledgment = read_frame(&mut worker.stdout).await?;
            decode_shutdown_ack(&acknowledgment)?;
            worker.stdin.shutdown().await?;
            worker.child.wait().await.map_err(ProtocolError::Io)
        })
        .await;

        match graceful {
            Ok(Ok(status)) if status.success() => {
                worker.stderr_drained().await;
                Ok(())
            }
            Ok(Ok(status)) => {
                worker.stderr_drained().await;
                Err(PhpWorkerError::Shutdown(format!(
                    "worker exited with status {status}"
                )))
            }
            Ok(Err(error)) => {
                let remaining = self
                    .timeouts
                    .shutdown
                    .saturating_sub(shutdown_started.elapsed());
                if matches!(timeout(remaining, worker.child.wait()).await, Ok(Ok(_))) {
                    worker.stderr_drained().await;
                    return Ok(());
                }
                worker.child.terminate().await;
                worker.stderr_drained().await;
                Err(PhpWorkerError::Shutdown(error.to_string()))
            }
            Err(_) => {
                worker.child.terminate().await;
                worker.stderr_drained().await;
                Err(PhpWorkerError::Shutdown(format!(
                    "timeout after {} ms; worker was killed",
                    self.timeouts.shutdown.as_millis()
                )))
            }
        }
    }
}

/// PHP with a pool's settings and environment, and no script yet.
fn php_command(config: &PhpWorkerConfig) -> Command {
    let mut command = Command::new(&config.executable);
    // Before the script, so PHP takes them and the script never sees them.
    if let Some(limit) = &config.memory_limit {
        command.arg("-d").arg(format!("memory_limit={limit}"));
    }
    command.args(config.opcache.arguments());
    command.envs(&config.env);
    command
}

/// The command that starts a worker: its script, environment, pipes and
/// process settings. A prefork parent is the same command with
/// [`PREFORK_ENV`] added.
pub(crate) fn worker_command(config: &PhpWorkerConfig) -> Command {
    let mut command = php_command(config);
    command
        .arg(&config.script)
        .env_remove(RESPOND_BEFORE_CLEANUP_ENV)
        .env_remove(PREFORK_ENV)
        .env_remove(SHARED_BODY_ENV)
        .env_remove(BULK_ENV)
        .env_remove(RING_ENV)
        .env_remove(RING_BYTES_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A console delivers Ctrl+C and Ctrl+Break to every process attached
    // to it, and php.exe ends on either. Sharing Hamster's console would
    // let the key press that asks Hamster to stop (Ctrl+C) or to reload
    // certificates (Ctrl+Break) kill every worker mid-request, before the
    // drain and SHUTDOWN that are the pool's actual stop path. The worker
    // gets its own windowless console instead: its stdio are pipes and it
    // needs no console of Hamster's, and unlike DETACHED_PROCESS this
    // still gives console programs the application starts a console to
    // inherit rather than a new visible window each.
    if config.respond_before_cleanup {
        command.env(RESPOND_BEFORE_CLEANUP_ENV, "1");
    }
    command.env(MAX_RESPONSE_SIZE_ENV, config.max_response_size.to_string());
    // systemd's notification variables describe Hamster, not its workers
    // (`crate::sd_notify`). Removed after the configured `env`, so a pool
    // cannot hand them back to PHP either.
    for name in crate::sd_notify::ENVIRONMENT
        .iter()
        .chain(&crate::listen_fds::ENVIRONMENT)
    {
        command.env_remove(name);
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    // Linux has no Job Object. Without this a worker in the middle of a
    // request outlives a Hamster that was killed (SIGKILL, OOM killer,
    // crash) until that request ends; an idle worker already exits on
    // EOF from its stdin. See `parent_death`.
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id();
        // SAFETY: the closure runs in the forked child before exec and
        // calls only `prctl` and `getppid`, which are async-signal-safe,
        // and builds its error without allocating.
        unsafe {
            command.pre_exec(move || parent_death::arm(parent));
        }
    }
    command
}

/// A spawned worker's stdin, stdout and stderr on Windows: overlapped named
/// pipes instead of `Stdio::piped()`.
///
/// Tokio has no completion-port path for a child's anonymous pipes on
/// Windows: it wraps each in a blocking file, so every read and write of a
/// worker's stdio is a job on the blocking pool, and a read waiting for the
/// next response holds a pool thread the whole time. At about ten thousand
/// PHP requests a second that kept all 512 blocking threads busy, and a
/// static file not yet kept queued behind them (doc/SOAK.md, 2026-12-22;
/// doc/BENCHMARKS.md, 2026-12-23). The parent's end of each pipe here is a
/// [`NamedPipeServer`], driven by the I/O completion port like a socket. The
/// child's end is an ordinary synchronous handle, opened from the same name
/// and passed as its stdio, so PHP sees a pipe exactly as before (`GetFileType`
/// is `FILE_TYPE_PIPE`, reads block, `PeekNamedPipe` works).
///
/// Each pipe is one instance (`first_pipe_instance`, one instance at most),
/// refuses remote clients, and is opened by this process right after it is
/// created; the server then checks that its one client is this process, so
/// no other local process can take a worker's stdio in between.
#[cfg(windows)]
mod windows_pipes {
    use std::{
        io,
        os::windows::io::AsRawHandle,
        process::Stdio,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use tokio::{
        net::windows::named_pipe::{NamedPipeServer, ServerOptions},
        process::Command,
    };

    /// The parent's ends, connected.
    pub(super) struct Pipes {
        pub(super) stdin: NamedPipeServer,
        pub(super) stdout: NamedPipeServer,
        pub(super) stderr: NamedPipeServer,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetNamedPipeClientProcessId(pipe: std::os::windows::io::RawHandle, pid: *mut u32)
        -> i32;
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// One pipe: `outbound` when the parent writes (the child's stdin).
    async fn pair(outbound: bool) -> io::Result<(NamedPipeServer, std::fs::File)> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let name = format!(
            r"\\.\pipe\hamster-wheel-{}-{}-{nonce:08x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .access_inbound(!outbound)
            .access_outbound(outbound)
            .create(&name)?;
        // Synchronous, as the child expects: no FILE_FLAG_OVERLAPPED.
        let client = std::fs::OpenOptions::new()
            .read(outbound)
            .write(!outbound)
            .open(&name)?;
        server.connect().await?;
        let mut client_pid = 0_u32;
        // SAFETY: the handle is owned by `server` and outlives the call, and
        // `client_pid` is a writable u32.
        let found =
            unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &raw mut client_pid) };
        if found == 0 {
            return Err(io::Error::last_os_error());
        }
        if client_pid != std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("worker pipe {name} was opened by process {client_pid}"),
            ));
        }
        Ok((server, client))
    }

    /// Gives `command` the child's ends of three new pipes and returns the
    /// parent's. The child's ends live in `command` until it is dropped, as
    /// `Stdio::piped()` ends did.
    pub(super) async fn attach(command: &mut Command) -> io::Result<Pipes> {
        let (stdin, child_stdin) = pair(true).await?;
        let (stdout, child_stdout) = pair(false).await?;
        let (stderr, child_stderr) = pair(false).await?;
        command
            .stdin(Stdio::from(child_stdin))
            .stdout(Stdio::from(child_stdout))
            .stderr(Stdio::from(child_stderr));
        Ok(Pipes {
            stdin,
            stdout,
            stderr,
        })
    }
}

pub struct PhpWorkerPool {
    shared: Arc<PoolShared>,
}

struct PoolShared {
    config: PhpWorkerPoolConfig,
    worker_configs: Vec<PhpWorkerConfig>,
    jobs_tx: OnceLock<mpsc::Sender<PhpJob>>,
    /// Jobs sent to `jobs_tx` that the dispatcher has not received yet.
    /// While any wait there, a new request queues behind them instead of
    /// taking an idle worker itself.
    queued: AtomicUsize,
    /// Idle capabilities, shared by the dispatcher and request tasks; see
    /// [`IdleStash`].
    idle: StdMutex<IdleStash>,
    accepting: AtomicBool,
    lifecycle: Mutex<PoolLifecycle>,
    spawn_gate: SpawnGate,
    slots: Vec<RwLock<WorkerSnapshot>>,
    live_workers: AtomicUsize,
    ready_workers: AtomicUsize,
    total_respawns: AtomicU64,
    total_execution_timeouts: AtomicU64,
    recycle_owner: AtomicUsize,
    /// Milliseconds since `started` at which this pool last dropped to zero
    /// live workers, or 0 when it has at least one.
    ///
    /// A plain timestamp rather than a lock: the two writers are the
    /// `live_workers` transitions, and each is already serialized by the
    /// fetch that observed the crossing.
    outage_since_ms: AtomicU64,
    /// Requests refused by a full queue since the last report of it, and when
    /// that was, in milliseconds since `started` (0: never).
    queue_refusals: AtomicU64,
    queue_notice_ms: AtomicU64,
    /// Counts worker reloads. A generation that started under an earlier
    /// count replaces itself; see [`PhpWorkerPool::reload`].
    epoch: watch::Sender<u64>,
    /// The count under which each slot's READY generation started.
    slot_epochs: Vec<AtomicU64>,
    /// Held for the length of a reload, so two cannot interleave.
    reloading: Mutex<()>,
    started: Instant,
    /// The prefork parent the workers are forked from (`php.prefork`).
    #[cfg(target_os = "linux")]
    zygote: Option<Arc<crate::php_prefork::Zygote>>,
}

enum PoolLifecycle {
    New,
    Starting,
    Running(PoolRuntime),
    Stopped,
}

struct PoolRuntime {
    shutdown_tx: Option<oneshot::Sender<()>>,
    supervisor: JoinHandle<Result<(), PhpWorkerError>>,
}

struct PhpJob {
    request: WorkerRequest,
    /// The body budget this job's bytes are charged against.
    ///
    /// It lives here, not in the HTTP handler, because the bytes do. A client
    /// that disconnects while its job is still queued drops the handler future
    /// but not the job, and releasing the reservation at that moment would let
    /// the counter fall behind the memory that is still held.
    _body: BodyReservation,
    response_tx: oneshot::Sender<Result<WorkerResponse, PoolJobError>>,
    /// How many times this job has already been queued again after a worker
    /// proved it never received the request. Bounds the retry so a pool that
    /// is crash-looping cannot bounce one job forever.
    redispatches: u8,
    /// Where to note that a worker took this job; only with `slow_request`.
    taken: Option<Arc<Taken>>,
    /// The worker it was sent to is still cleaning up although another one
    /// was free; see [`take_idle`].
    may_move: bool,
}

impl PhpJob {
    /// Notes the worker that runs this job from now on. The last one counts,
    /// for a job that was queued again.
    fn note_taken(&self, pid: Option<u32>) {
        if let Some(taken) = &self.taken {
            *taken.0.lock().unwrap_or_else(|error| error.into_inner()) =
                Some((Instant::now(), pid));
        }
    }
}

/// When a worker took a job, and its process.
#[derive(Default)]
struct Taken(std::sync::Mutex<Option<(Instant, Option<u32>)>>);

/// A request of a pool with `slow_request`, timed from the moment its body
/// was read, which is when it can go to a worker.
struct SlowRequest {
    threshold: Duration,
    started: Instant,
    method: hyper::Method,
    /// Without the query, which may carry credentials.
    path: String,
    taken: Arc<Taken>,
}

impl SlowRequest {
    fn new(threshold: Duration, request: &WorkerRequest) -> Self {
        Self {
            threshold,
            started: Instant::now(),
            method: request.method.clone(),
            path: request.target.path().to_owned(),
            taken: Arc::default(),
        }
    }

    /// The line for the server log, or `None` for a request that was in time.
    fn line(&self, now: Instant, status: StatusCode, label: &str) -> Option<String> {
        let total = now.saturating_duration_since(self.started);
        if total < self.threshold {
            return None;
        }
        let taken = *self
            .taken
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let share = match taken {
            Some((at, pid)) => format!(
                "waited_ms={} php_ms={} pid={}",
                at.saturating_duration_since(self.started).as_millis(),
                now.saturating_duration_since(at).as_millis(),
                pid.map_or_else(|| "none".to_owned(), |pid| pid.to_string()),
            ),
            // Refused, or given up on, before a worker was free.
            None => format!("waited_ms={} pid=none", total.as_millis()),
        };
        Some(format!(
            "slow PHP request: {} {} status={} total_ms={} {share} pool={label}",
            self.method,
            self.path,
            status.as_u16(),
            total.as_millis(),
        ))
    }
}

enum PoolJobError {
    Worker(String),
    ExecutionTimeout(String),
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
enum PoolExecuteError {
    QueueFull,
    Unavailable,
    Worker(String),
    ExecutionTimeout(String),
}

enum WorkerCommand {
    Job(PhpJob),
}

/// A dispatch capability for exactly one generation.
///
/// Deliberately not `Clone`. A generation may have at most one capability
/// outstanding, which is what bounds its capacity-1 mailbox to a single
/// buffered job and makes `TrySendError::Full` unreachable. That bound is held
/// only by the shape of `run_worker_generation`, which publishes one
/// capability per command it consumes; cloning one would break it silently.
struct IdleWorker {
    slot: usize,
    generation: u64,
    mailbox: mpsc::Sender<WorkerCommand>,
    /// Whether the generation is still cleaning up after a response sent
    /// before cleanup (`php.respond_before_cleanup`).
    cleaning: Arc<CleanupState>,
}

/// What a generation says of the cleanup it is in, for [`take_idle`].
#[derive(Default)]
struct CleanupState(AtomicU8);

impl CleanupState {
    const NONE: u8 = 0;
    const RUNNING: u8 = 1;
    /// Running, in a worker whose cleanups have been brief of late.
    const BRIEF: u8 = 2;

    fn begin(&self, brief: bool) {
        let state = if brief { Self::BRIEF } else { Self::RUNNING };
        self.0.store(state, Ordering::Relaxed);
    }

    fn end(&self) {
        self.0.store(Self::NONE, Ordering::Relaxed);
    }

    fn is_running(&self) -> bool {
        self.0.load(Ordering::Relaxed) != Self::NONE
    }

    fn is_brief(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::BRIEF
    }
}

/// Idle capabilities, kept where a request task can take one itself.
///
/// A request that finds no job queued ahead of it sends its job straight to
/// an idle generation's mailbox ([`PoolShared::dispatch_direct`]). Going
/// through the dispatcher task instead costs a wake-up of that task on top of
/// the generation's, often on another thread, on every request.
///
/// Generations publish here ([`PoolShared::publish_idle`]) unless the
/// dispatcher holds a job and found the stash empty: then `dispatcher_waiting`
/// is set and the next capability goes to it over the idle channel, so a
/// queued job is never passed over for a later one.
#[derive(Default)]
struct IdleStash {
    workers: VecDeque<IdleWorker>,
    dispatcher_waiting: bool,
}

enum GenerationOutcome {
    Failed(String),
    /// The generation was killed because the application exceeded its
    /// execution timeout. Replacement is immediate and the slot's
    /// infrastructure failure history is untouched: a slot whose replacement
    /// reaches READY has not demonstrated that it cannot run.
    ExecutionTimeout(String),
    Recycle(WorkerSpawnReason),
    Stopped(Result<(), PhpWorkerError>),
    BootstrapFailed(String),
    CancelledBeforeSpawn,
}

struct GenerationExit {
    slot: usize,
    generation: u64,
    idle_tx: mpsc::Sender<IdleWorker>,
    outcome: GenerationOutcome,
}

struct GenerationSpec {
    slot: usize,
    generation: u64,
    spawn_reason: WorkerSpawnReason,
    delay: Duration,
    idle_tx: mpsc::Sender<IdleWorker>,
    phase_rx: watch::Receiver<ServingPhase>,
    worker_shutdown_rx: watch::Receiver<bool>,
    shared: Arc<PoolShared>,
}

struct InitialGenerationSpec {
    slot: usize,
    generation: u64,
    spawn_reason: WorkerSpawnReason,
    worker: PhpWorker,
    worker_tx: mpsc::Sender<WorkerCommand>,
    worker_rx: mpsc::Receiver<WorkerCommand>,
    idle_tx: mpsc::Sender<IdleWorker>,
    worker_shutdown_rx: watch::Receiver<bool>,
    shared: Arc<PoolShared>,
    spawned_at: Instant,
}

async fn cleanup_startup_workers(workers: Vec<Option<(PhpWorker, WorkerStart)>>) -> Vec<String> {
    let mut cleanup = JoinSet::new();
    for (slot, entry) in workers.into_iter().enumerate() {
        if let Some((mut worker, _)) = entry {
            cleanup.spawn(async move { (slot, worker.shutdown().await) });
        }
    }
    let mut cleanup_errors = Vec::new();
    while let Some(result) = cleanup.join_next().await {
        match result {
            Ok((_, Ok(()))) => {}
            Ok((slot, Err(cleanup_error))) => {
                cleanup_errors.push(format!("worker {slot}: {cleanup_error}"));
            }
            Err(join_error) => {
                cleanup_errors.push(format!("worker cleanup task failed: {join_error}"));
            }
        }
    }
    cleanup_errors
}

impl PhpWorkerPool {
    pub fn new(config: PhpWorkerPoolConfig) -> Self {
        #[cfg(target_os = "linux")]
        let zygote = config.worker.prefork.then(|| {
            Arc::new(crate::php_prefork::Zygote::new(
                config.worker.clone(),
                Arc::clone(&config.label),
            ))
        });
        let workers = config.workers;
        let worker_configs = vec![config.worker.clone(); workers];
        let slots = (0..workers)
            .map(|slot| RwLock::new(initial_worker_snapshot(slot)))
            .collect();
        Self {
            shared: Arc::new(PoolShared {
                config,
                worker_configs,
                jobs_tx: OnceLock::new(),
                queued: AtomicUsize::new(0),
                idle: StdMutex::new(IdleStash::default()),
                accepting: AtomicBool::new(false),
                lifecycle: Mutex::new(PoolLifecycle::New),
                spawn_gate: SpawnGate::new(),
                slots,
                live_workers: AtomicUsize::new(0),
                ready_workers: AtomicUsize::new(0),
                total_respawns: AtomicU64::new(0),
                total_execution_timeouts: AtomicU64::new(0),
                recycle_owner: AtomicUsize::new(0),
                outage_since_ms: AtomicU64::new(0),
                queue_refusals: AtomicU64::new(0),
                queue_notice_ms: AtomicU64::new(0),
                epoch: watch::Sender::new(0),
                slot_epochs: (0..workers).map(|_| AtomicU64::new(0)).collect(),
                reloading: Mutex::new(()),
                started: Instant::now(),
                #[cfg(target_os = "linux")]
                zygote,
            }),
        }
    }

    #[cfg(test)]
    fn with_worker_configs(worker_configs: Vec<PhpWorkerConfig>, queue_capacity: usize) -> Self {
        #[cfg(target_os = "linux")]
        let zygote = None;
        let workers = worker_configs.len();
        let config = PhpWorkerPoolConfig {
            worker: worker_configs[0].clone(),
            workers,
            queue_capacity,
            label: Arc::from("test"),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            max_requests: None,
            max_worker_age: None,
            max_worker_memory: None,
            max_idle_time: None,
            slow_request: None,
            body_budget: BodyBudget::disabled(),
        };
        let slots = (0..workers)
            .map(|slot| RwLock::new(initial_worker_snapshot(slot)))
            .collect();
        Self {
            shared: Arc::new(PoolShared {
                config,
                worker_configs,
                jobs_tx: OnceLock::new(),
                queued: AtomicUsize::new(0),
                idle: StdMutex::new(IdleStash::default()),
                accepting: AtomicBool::new(false),
                lifecycle: Mutex::new(PoolLifecycle::New),
                spawn_gate: SpawnGate::new(),
                slots,
                live_workers: AtomicUsize::new(0),
                ready_workers: AtomicUsize::new(0),
                total_respawns: AtomicU64::new(0),
                total_execution_timeouts: AtomicU64::new(0),
                recycle_owner: AtomicUsize::new(0),
                outage_since_ms: AtomicU64::new(0),
                queue_refusals: AtomicU64::new(0),
                queue_notice_ms: AtomicU64::new(0),
                epoch: watch::Sender::new(0),
                slot_epochs: (0..workers).map(|_| AtomicU64::new(0)).collect(),
                reloading: Mutex::new(()),
                started: Instant::now(),
                #[cfg(target_os = "linux")]
                zygote,
            }),
        }
    }

    pub fn worker_count(&self) -> usize {
        self.shared.config.workers
    }

    pub fn label(&self) -> &str {
        &self.shared.config.label
    }

    #[cfg(unix)]
    pub(crate) fn has_env(&self) -> bool {
        !self.shared.config.worker.env.is_empty()
    }

    pub fn executable(&self) -> &std::path::Path {
        &self.shared.config.worker.executable
    }

    /// Whether the workers keep PHP's OPcache in one place: forked from one
    /// parent, or on Windows, where all of a user's PHP processes share it.
    pub fn shares_opcache(&self) -> bool {
        self.prefork() || cfg!(windows)
    }

    /// Before PHP is started for this pool; see [`PoolOpcache::check_jit`].
    pub(crate) async fn check_jit(&self) {
        let worker = &self.shared.config.worker;
        worker
            .opcache
            .check_jit(&worker.executable, self.shares_opcache())
            .await;
    }

    /// PHP as this pool starts it, for asking it about its own settings.
    pub(crate) fn php_command(&self) -> Command {
        php_command(&self.shared.config.worker)
    }

    pub fn queue_capacity(&self) -> usize {
        self.shared.config.queue_capacity
    }

    pub fn request_timeout(&self) -> Duration {
        self.shared.config.request_timeout
    }

    pub fn startup_timeout(&self) -> Duration {
        self.shared.config.startup_timeout
    }

    pub fn max_requests(&self) -> Option<u64> {
        self.shared.config.max_requests
    }

    pub fn max_worker_age(&self) -> Option<Duration> {
        self.shared.config.max_worker_age
    }

    pub fn max_worker_memory(&self) -> Option<u64> {
        self.shared.config.max_worker_memory
    }

    pub fn max_idle_time(&self) -> Option<Duration> {
        self.shared.config.max_idle_time
    }

    pub fn slow_request(&self) -> Option<Duration> {
        self.shared.config.slow_request
    }

    pub fn max_response_size(&self) -> usize {
        self.shared.config.worker.max_response_size
    }

    /// Largest HTTP request body handed to a worker (`php.max_request_body`).
    pub fn max_request_body(&self) -> usize {
        self.shared.config.worker.max_request_body
    }

    pub fn respond_before_cleanup(&self) -> bool {
        self.shared.config.worker.respond_before_cleanup
    }

    /// Whether workers are forked from one booted prefork parent (Linux only).
    pub fn prefork(&self) -> bool {
        self.shared.config.worker.prefork
    }

    pub fn pids(&self) -> Vec<u32> {
        self.snapshot()
            .workers
            .into_iter()
            .filter_map(|worker| worker.pid)
            .collect()
    }

    pub fn snapshot(&self) -> PoolSnapshot {
        PoolSnapshot {
            target_workers: self.shared.config.workers,
            live_workers: self.shared.live_workers.load(Ordering::Acquire),
            ready_workers: self.shared.ready_workers.load(Ordering::Acquire),
            total_respawns: self.shared.total_respawns.load(Ordering::Acquire),
            total_execution_timeouts: self.shared.total_execution_timeouts.load(Ordering::Acquire),
            workers: self
                .shared
                .slots
                .iter()
                .map(|slot| {
                    slot.read()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone()
                })
                .collect(),
        }
    }

    pub async fn start(&self) -> Result<Vec<WorkerStart>, PhpWorkerError> {
        {
            let mut lifecycle = self.shared.lifecycle.lock().await;
            if !matches!(*lifecycle, PoolLifecycle::New) {
                return Err(PhpWorkerError::Startup(
                    "worker pool start was requested more than once".to_owned(),
                ));
            }
            *lifecycle = PoolLifecycle::Starting;
        }
        out_of_memory::watch();
        self.check_jit().await;

        #[cfg(target_os = "linux")]
        if let Some(zygote) = &self.shared.zygote
            && let Err(message) = zygote.start(self.shared.config.startup_timeout).await
        {
            *self.shared.lifecycle.lock().await = PoolLifecycle::Stopped;
            return Err(PhpWorkerError::Startup(format!(
                "prefork parent: {message}"
            )));
        }

        let mut startup = JoinSet::new();
        for (index, config) in self.shared.worker_configs.iter().cloned().enumerate() {
            let shared = Arc::clone(&self.shared);
            startup.spawn(async move {
                let mut worker = PhpWorker::with_pool_timeouts(
                    config,
                    shared.config.startup_timeout,
                    shared.config.request_timeout,
                    Arc::clone(&shared.config.label),
                );
                #[cfg(target_os = "linux")]
                worker.use_zygote(shared.zygote.clone());
                let result = worker.start_guarded(&shared.spawn_gate, None).await;
                (index, worker, result)
            });
        }

        let mut workers = Vec::with_capacity(self.shared.config.workers);
        workers.resize_with(self.shared.config.workers, || None);
        let mut first_error = None;
        while let Some(joined) = startup.join_next().await {
            match joined {
                Ok((index, worker, Ok(report))) => workers[index] = Some((worker, report)),
                Ok((index, _worker, Err(error))) => {
                    first_error.get_or_insert_with(|| {
                        PhpWorkerError::Startup(format!("worker {index}: {error}"))
                    });
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        PhpWorkerError::Startup(format!("worker startup task failed: {error}"))
                    });
                }
            }
        }

        if let Some(error) = first_error {
            let mut cleanup_errors = cleanup_startup_workers(workers).await;
            cleanup_errors.extend(self.stop_zygote().await);
            *self.shared.lifecycle.lock().await = PoolLifecycle::Stopped;
            return if cleanup_errors.is_empty() {
                Err(error)
            } else {
                Err(PhpWorkerError::StartupCleanup {
                    source: Box::new(error),
                    cleanup: cleanup_errors,
                })
            };
        }

        if !self.shared.spawn_gate.is_serving() {
            let mut cleanup_errors = cleanup_startup_workers(workers).await;
            cleanup_errors.extend(self.stop_zygote().await);
            *self.shared.lifecycle.lock().await = PoolLifecycle::Stopped;
            let error =
                PhpWorkerError::Startup("worker pool shutdown started during startup".to_owned());
            return if cleanup_errors.is_empty() {
                Err(error)
            } else {
                Err(PhpWorkerError::StartupCleanup {
                    source: Box::new(error),
                    cleanup: cleanup_errors,
                })
            };
        }

        let (jobs_tx, jobs_rx) = mpsc::channel(self.shared.config.queue_capacity);
        let idle_capacity = self.shared.config.workers.saturating_mul(2).max(1);
        let (idle_tx, idle_rx) = mpsc::channel(idle_capacity);
        let (worker_shutdown_tx, worker_shutdown_rx) = watch::channel(false);
        let (phase_tx, phase_rx) = watch::channel(ServingPhase::Serving);
        let mut generation_tasks = JoinSet::new();
        let mut reports = Vec::with_capacity(self.shared.config.workers);

        for (slot, entry) in workers.into_iter().enumerate() {
            let (worker, report) = entry.expect("all PHP workers reached READY");
            let spawned_at = Instant::now();
            self.shared
                .mark_ready(slot, 1, report.pid, WorkerSpawnReason::Initial, spawned_at);
            reports.push(report);
            let (worker_tx, worker_rx) = mpsc::channel(1);
            spawn_initial_generation(
                &mut generation_tasks,
                InitialGenerationSpec {
                    slot,
                    generation: 1,
                    spawn_reason: WorkerSpawnReason::Initial,
                    worker,
                    worker_tx,
                    worker_rx,
                    idle_tx: idle_tx.clone(),
                    worker_shutdown_rx: worker_shutdown_rx.clone(),
                    shared: Arc::clone(&self.shared),
                    spawned_at,
                },
            );
        }
        // No supervisor keeper exists. Each sender is owned by a live
        // generation and later transferred to its replacement task.
        drop(idle_tx);

        let (dispatcher_shutdown_tx, dispatcher_shutdown_rx) = oneshot::channel();
        let shared = Arc::clone(&self.shared);
        let dispatcher = tokio::spawn(dispatcher_task(
            jobs_rx,
            idle_rx,
            dispatcher_shutdown_rx,
            shared,
        ));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let supervisor = tokio::spawn(supervisor_task(
            generation_tasks,
            dispatcher,
            dispatcher_shutdown_tx,
            worker_shutdown_tx,
            phase_tx,
            phase_rx,
            shutdown_rx,
            Arc::clone(&self.shared),
        ));
        self.shared.jobs_tx.set(jobs_tx).map_err(|_| {
            PhpWorkerError::Startup("worker pool job channel was initialized twice".to_owned())
        })?;
        let mut lifecycle = self.shared.lifecycle.lock().await;
        if !matches!(*lifecycle, PoolLifecycle::Starting) {
            drop(lifecycle);
            self.shared.accepting.store(false, Ordering::Release);
            self.shared.spawn_gate.begin_shutdown();
            let _ = shutdown_tx.send(());
            let _ = supervisor.await;
            let _ = self.stop_zygote().await;
            return Err(PhpWorkerError::Startup(
                "worker pool shutdown started during startup".to_owned(),
            ));
        }
        self.shared.accepting.store(true, Ordering::Release);
        *lifecycle = PoolLifecycle::Running(PoolRuntime {
            shutdown_tx: Some(shutdown_tx),
            supervisor,
        });
        Ok(reports)
    }

    pub async fn shutdown(&self) -> Result<(), PhpWorkerError> {
        self.shared.accepting.store(false, Ordering::Release);
        self.shared.spawn_gate.begin_shutdown();
        let runtime = {
            let mut lifecycle = self.shared.lifecycle.lock().await;
            match std::mem::replace(&mut *lifecycle, PoolLifecycle::Stopped) {
                PoolLifecycle::Running(runtime) => Some(runtime),
                PoolLifecycle::New | PoolLifecycle::Starting | PoolLifecycle::Stopped => None,
            }
        };
        let Some(mut runtime) = runtime else {
            return Ok(());
        };

        if let Some(shutdown_tx) = runtime.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }

        let result = match runtime.supervisor.await {
            Ok(result) => result,
            Err(error) => Err(PhpWorkerError::Shutdown(format!(
                "lifecycle supervisor failed: {error}"
            ))),
        };
        // The workers have stopped; their prefork parent goes last.
        match (result, self.stop_zygote().await) {
            (Ok(()), Some(message)) => Err(PhpWorkerError::Shutdown(message)),
            (result, _) => result,
        }
    }

    /// Replaces every worker with one that loads the application as it is on
    /// disk now, one at a time and each only between two requests, so nothing
    /// in flight is cut and the others keep serving. Returns how many were
    /// replaced.
    ///
    /// The new code is booted once before any worker is touched: with
    /// `prefork` as the next parent, otherwise in a worker that is stopped
    /// again. If it does not reach READY the reload is refused and the workers
    /// that are running stay as they are.
    ///
    /// A worker in a long request is replaced when it finishes. Waiting for it
    /// is given up after a while, which is an error here but not there: it
    /// still replaces itself.
    pub async fn reload(&self) -> Result<usize, String> {
        let _reloading = self.shared.reloading.lock().await;
        if !self.shared.accepting.load(Ordering::Acquire) || !self.shared.spawn_gate.is_serving() {
            return Err("the pool is not serving".to_owned());
        }
        self.boot_new_code().await.map_err(|error| {
            format!("the new code did not start, so nothing was replaced: {error}")
        })?;

        let mut epoch = 0;
        self.shared.epoch.send_modify(|current| {
            *current += 1;
            epoch = *current;
        });
        let config = &self.shared.config;
        let budget = config.request_timeout
            + (config.startup_timeout + SHUTDOWN_TIMEOUT) * config.workers as u32;
        let deadline = Instant::now() + budget;
        loop {
            let replaced = self
                .shared
                .slot_epochs
                .iter()
                .filter(|slot| slot.load(Ordering::Acquire) >= epoch)
                .count();
            if replaced == config.workers {
                return Ok(replaced);
            }
            if !self.shared.spawn_gate.is_serving() {
                return Err("the server is stopping".to_owned());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{replaced} of {} workers were replaced within {} s; the others follow when their requests end",
                    config.workers,
                    budget.as_secs()
                ));
            }
            tokio::time::sleep(RELOAD_POLL_INTERVAL).await;
        }
    }

    async fn boot_new_code(&self) -> Result<(), String> {
        self.check_jit().await;
        let config = &self.shared.config;
        #[cfg(target_os = "linux")]
        if let Some(zygote) = &self.shared.zygote {
            return zygote.renew(config.startup_timeout).await;
        }
        let mut trial = PhpWorker::with_pool_timeouts(
            config.worker.clone(),
            config.startup_timeout,
            config.request_timeout,
            Arc::clone(&config.label),
        );
        trial
            .start_guarded(&self.shared.spawn_gate, None)
            .await
            .map_err(|error| error.to_string())?;
        if let Err(error) = trial.shutdown().await {
            log_warn!("PHP worker pool {}: trial worker: {error}", config.label);
        }
        Ok(())
    }

    /// Stops the prefork parent, if this pool has one, and says what went
    /// wrong if it did not stop cleanly.
    async fn stop_zygote(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if let Some(zygote) = &self.shared.zygote {
            return zygote
                .shutdown(SHUTDOWN_TIMEOUT)
                .await
                .err()
                .map(|message| format!("prefork parent: {message}"));
        }
        None
    }

    pub(crate) async fn serve_http(
        &self,
        request: Request<RequestBody>,
        connection: ConnectionInfo,
        body_read_timeout: Duration,
    ) -> HandlerResponse {
        let admitted = match http_request(
            request,
            connection,
            body_read_timeout,
            &self.shared.config.body_budget,
            self.shared.config.worker.max_request_body,
        )
        .await
        {
            Ok(admitted) => admitted,
            Err(error) => return body_admission_response(error),
        };
        let slow = self
            .shared
            .config
            .slow_request
            .map(|threshold| SlowRequest::new(threshold, &admitted.request));
        let taken = slow.as_ref().map(|slow| Arc::clone(&slow.taken));
        let response = self.answer(admitted, taken).await;
        if let Some(line) = slow.and_then(|slow| {
            slow.line(Instant::now(), response.status(), &self.shared.config.label)
        }) {
            log_warn!("{line}");
        }
        response
    }

    async fn answer(
        &self,
        admitted: AdmittedRequest,
        taken: Option<Arc<Taken>>,
    ) -> HandlerResponse {
        match self.execute_noting(admitted, taken).await {
            Ok(response) => match http_response(response) {
                Ok(response) => response,
                Err(error) => {
                    log_error!("invalid PHP worker response: {error}");
                    simple_response(StatusCode::BAD_GATEWAY, "PHP Worker Error")
                }
            },
            Err(PoolExecuteError::QueueFull) => {
                self.shared.note_queue_full();
                simple_response(StatusCode::SERVICE_UNAVAILABLE, "PHP Worker Queue Full")
            }
            Err(PoolExecuteError::Unavailable) => simple_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "PHP Worker Pool Unavailable",
            ),
            Err(PoolExecuteError::Worker(error)) => {
                log_warn!("PHP worker request failed: {error}");
                simple_response(StatusCode::BAD_GATEWAY, "PHP Worker Unavailable")
            }
            // The worker did not return within the configured deadline. A 504
            // describes that cause; it says nothing about whether PHP already
            // made side effects. The actor never replays this transaction.
            Err(PoolExecuteError::ExecutionTimeout(error)) => {
                log_warn!("PHP worker execution timeout: {error}");
                simple_response(StatusCode::GATEWAY_TIMEOUT, "PHP Worker Execution Timeout")
            }
        }
    }

    /// Reconstructs a body exactly as the PHP path does, then echoes it.
    ///
    /// `hold` lets a test keep the reservation alive after the response is
    /// written, which is how the aggregate ceiling is observed over real TCP
    /// without a PHP distribution.
    #[cfg(test)]
    pub(crate) async fn test_body_echo(
        request: Request<RequestBody>,
        connection: ConnectionInfo,
        body_read_timeout: Duration,
        budget: &Arc<BodyBudget>,
        hold: Option<Duration>,
    ) -> HandlerResponse {
        match http_request(
            request,
            connection,
            body_read_timeout,
            budget,
            MAX_REQUEST_BODY,
        )
        .await
        {
            Ok(admitted) => {
                let response = Response::new(ResponseBody::buffered(bytes::Bytes::from(
                    admitted.request.body,
                )));
                if let Some(hold) = hold {
                    tokio::time::sleep(hold).await;
                }
                drop(admitted.body);
                response
            }
            Err(error) => body_admission_response(error),
        }
    }

    #[cfg(test)]
    async fn execute(&self, admitted: AdmittedRequest) -> Result<WorkerResponse, PoolExecuteError> {
        self.execute_noting(admitted, None).await
    }

    /// Runs one request on a worker and notes in `taken` which and when.
    async fn execute_noting(
        &self,
        admitted: AdmittedRequest,
        taken: Option<Arc<Taken>>,
    ) -> Result<WorkerResponse, PoolExecuteError> {
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(PoolExecuteError::Unavailable);
        }
        // A planned replacement of the only live worker is not an outage: it
        // boots at once, so the request waits for it in the queue. If that
        // boot fails the permit is released and requests are refused again.
        if self.shared.live_workers.load(Ordering::Acquire) == 0
            && self.shared.recycle_owner.load(Ordering::Acquire) == 0
        {
            return Err(PoolExecuteError::Unavailable);
        }
        let jobs_tx = self
            .shared
            .jobs_tx
            .get()
            .ok_or(PoolExecuteError::Unavailable)?;
        let (response_tx, response_rx) = oneshot::channel();
        let job = PhpJob {
            request: admitted.request,
            _body: admitted.body,
            response_tx,
            redispatches: 0,
            taken,
            may_move: false,
        };
        let queued = match self.shared.dispatch_direct(job) {
            None => Ok(()),
            Some(job) => self.shared.enqueue(jobs_tx, job),
        };
        match queued {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(PoolExecuteError::QueueFull);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(PoolExecuteError::Unavailable);
            }
        }
        match response_rx.await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(PoolJobError::Unavailable)) => Err(PoolExecuteError::Unavailable),
            Ok(Err(PoolJobError::Worker(error))) => Err(PoolExecuteError::Worker(error)),
            Ok(Err(PoolJobError::ExecutionTimeout(error))) => {
                Err(PoolExecuteError::ExecutionTimeout(error))
            }
            Err(_) => Err(PoolExecuteError::Unavailable),
        }
    }
}

fn initial_worker_snapshot(slot: usize) -> WorkerSnapshot {
    WorkerSnapshot {
        slot,
        generation: 0,
        pid: None,
        state: WorkerLifecycleState::Starting,
        spawn_reason: WorkerSpawnReason::Initial,
        request_count: 0,
        spawned_at: None,
        consecutive_failures: 0,
        failure_free_since: None,
        execution_timeouts: 0,
        last_exit_reason: None,
    }
}

impl PoolShared {
    fn idle_stash(&self) -> std::sync::MutexGuard<'_, IdleStash> {
        self.idle.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Hands `job` to an idle generation without the dispatcher, or returns
    /// it when a job is queued ahead of it or no generation is idle.
    fn dispatch_direct(&self, mut job: PhpJob) -> Option<PhpJob> {
        if self.queued.load(Ordering::SeqCst) != 0 {
            return Some(job);
        }
        loop {
            let Some((idle_worker, may_move)) = take_idle(&mut self.idle_stash().workers) else {
                return Some(job);
            };
            job.may_move = may_move;
            match idle_worker.mailbox.try_send(WorkerCommand::Job(job)) {
                Ok(()) => return None,
                Err(mpsc::error::TrySendError::Closed(WorkerCommand::Job(returned))) => {
                    job = returned;
                }
                Err(mpsc::error::TrySendError::Full(WorkerCommand::Job(returned))) => {
                    log_error!(
                        "PHP worker pool {} slot {} generation {} published an invalid full idle mailbox",
                        self.config.label,
                        idle_worker.slot,
                        idle_worker.generation
                    );
                    return Some(returned);
                }
            }
        }
    }

    /// Passes a job that waits for a worker's cleanup to a worker that is
    /// free, or returns it when none is.
    fn move_job(&self, mut job: PhpJob) -> Option<PhpJob> {
        job.may_move = false;
        loop {
            let Some(idle_worker) = take_finished(&mut self.idle_stash().workers) else {
                return Some(job);
            };
            match idle_worker.mailbox.try_send(WorkerCommand::Job(job)) {
                Ok(()) => return None,
                Err(
                    mpsc::error::TrySendError::Closed(WorkerCommand::Job(returned))
                    | mpsc::error::TrySendError::Full(WorkerCommand::Job(returned)),
                ) => job = returned,
            }
        }
    }

    /// Queues `job` for the dispatcher, counting it in `queued` until the
    /// dispatcher receives it.
    ///
    /// Returns the channel's own error, which hands the job back by value
    /// exactly as the `try_send` it replaces did.
    #[allow(clippy::result_large_err)]
    fn enqueue(
        &self,
        jobs_tx: &mpsc::Sender<PhpJob>,
        job: PhpJob,
    ) -> Result<(), mpsc::error::TrySendError<PhpJob>> {
        self.queued.fetch_add(1, Ordering::SeqCst);
        jobs_tx.try_send(job).inspect_err(|_| self.dequeued())
    }

    /// Counts one job off `queued`; never below zero, so a job that reached
    /// the channel some other way cannot wrap the count.
    fn dequeued(&self) {
        let _ = self
            .queued
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |queued| {
                Some(queued.saturating_sub(1))
            });
    }

    /// Offers a generation for the next job. Fails once the dispatcher is
    /// gone, which is when the generation should stop.
    fn publish_idle(
        &self,
        idle_tx: &mpsc::Sender<IdleWorker>,
        idle_worker: IdleWorker,
    ) -> Result<(), ()> {
        if idle_tx.is_closed() {
            return Err(());
        }
        let mut stash = self.idle_stash();
        let idle_worker = if stash.dispatcher_waiting {
            stash.dispatcher_waiting = false;
            match idle_tx.try_send(idle_worker) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(()),
                // Capabilities are already on their way to the dispatcher,
                // so it wakes up anyway and finds this one in the stash.
                Err(mpsc::error::TrySendError::Full(idle_worker)) => idle_worker,
            }
        } else {
            idle_worker
        };
        stash_idle(&mut stash.workers, idle_worker, self.config.workers);
        Ok(())
    }

    fn update_slot(&self, slot: usize, update: impl FnOnce(&mut WorkerSnapshot)) {
        let mut snapshot = self.slots[slot]
            .write()
            .unwrap_or_else(|error| error.into_inner());
        update(&mut snapshot);
    }

    fn begin_generation(
        &self,
        slot: usize,
        generation: u64,
        spawn_reason: WorkerSpawnReason,
        delay: Duration,
    ) {
        self.update_slot(slot, |snapshot| {
            snapshot.generation = generation;
            snapshot.pid = None;
            snapshot.state = if delay.is_zero() {
                WorkerLifecycleState::Bootstrapping
            } else {
                WorkerLifecycleState::Backoff
            };
            snapshot.spawn_reason = spawn_reason;
            snapshot.request_count = 0;
            snapshot.spawned_at = None;
        });
    }

    fn mark_ready(
        &self,
        slot: usize,
        generation: u64,
        pid: u32,
        spawn_reason: WorkerSpawnReason,
        spawned_at: Instant,
    ) {
        self.update_slot(slot, |snapshot| {
            snapshot.generation = generation;
            snapshot.pid = Some(pid);
            snapshot.state = WorkerLifecycleState::Ready;
            snapshot.spawn_reason = spawn_reason;
            snapshot.request_count = 0;
            snapshot.spawned_at = Some(spawned_at);
            snapshot.failure_free_since.get_or_insert(spawned_at);
        });
        let previous_live = self.live_workers.fetch_add(1, Ordering::AcqRel);
        self.ready_workers.fetch_add(1, Ordering::AcqRel);
        self.note_worker_live(previous_live);
    }

    fn mark_busy(&self, slot: usize, generation: u64) {
        self.update_slot(slot, |snapshot| {
            if snapshot.generation == generation && snapshot.state == WorkerLifecycleState::Ready {
                snapshot.state = WorkerLifecycleState::Busy;
                self.ready_workers.fetch_sub(1, Ordering::AcqRel);
            }
        });
    }

    fn mark_ready_after_job(&self, slot: usize, generation: u64) {
        self.update_slot(slot, |snapshot| {
            if snapshot.generation == generation && snapshot.state == WorkerLifecycleState::Busy {
                snapshot.state = WorkerLifecycleState::Ready;
                self.ready_workers.fetch_add(1, Ordering::AcqRel);
            }
        });
    }

    fn record_success(&self, slot: usize, generation: u64) -> u64 {
        let mut request_count = 0;
        self.update_slot(slot, |snapshot| {
            if snapshot.generation == generation {
                snapshot.request_count = snapshot.request_count.saturating_add(1);
                request_count = snapshot.request_count;
                if snapshot
                    .failure_free_since
                    .is_some_and(|since| since.elapsed() >= STABILITY_RESET_PERIOD)
                {
                    snapshot.consecutive_failures = 0;
                }
            }
        });
        request_count
    }

    fn mark_recycling(&self, slot: usize, generation: u64) {
        self.update_slot(slot, |snapshot| {
            if snapshot.generation != generation {
                return;
            }
            if snapshot.state == WorkerLifecycleState::Ready {
                self.ready_workers.fetch_sub(1, Ordering::AcqRel);
            }
            snapshot.state = WorkerLifecycleState::Recycling;
        });
    }

    fn mark_unavailable(&self, slot: usize, generation: u64) {
        self.update_slot(slot, |snapshot| {
            if snapshot.generation == generation {
                if snapshot.state == WorkerLifecycleState::Ready {
                    self.ready_workers.fetch_sub(1, Ordering::AcqRel);
                }
                snapshot.state = WorkerLifecycleState::Unavailable;
            }
        });
    }

    fn record_exit(self: &Arc<Self>, exit: &GenerationExit, reason: String) {
        let mut previous_live = 0;
        self.update_slot(exit.slot, |snapshot| {
            if snapshot.generation != exit.generation {
                return;
            }
            if snapshot.pid.take().is_some() {
                previous_live = self.live_workers.fetch_sub(1, Ordering::AcqRel);
            }
            if snapshot.state == WorkerLifecycleState::Ready {
                self.ready_workers.fetch_sub(1, Ordering::AcqRel);
            }
            snapshot.last_exit_reason = Some(reason);
            snapshot.state = WorkerLifecycleState::Unavailable;
        });
        self.note_worker_lost(previous_live);
    }

    /// Notes that a worker became live, reporting the end of a real outage.
    ///
    /// Called after `live_workers` has been incremented. Only the transition
    /// out of zero is interesting, and only when the pool was down longer than
    /// an ordinary replacement takes.
    fn note_worker_live(&self, previous_live: usize) {
        if previous_live != 0 || !self.spawn_gate.is_serving() {
            return;
        }
        let since_ms = self.outage_since_ms.swap(0, Ordering::AcqRel);
        if since_ms == 0 {
            return;
        }
        let outage = self.elapsed_ms().saturating_sub(since_ms);
        if outage < POOL_OUTAGE_NOTICE_AFTER.as_millis() as u64 {
            return;
        }
        log_info!(
            "PHP worker pool {} recovered: {} of {} workers live after {outage} ms with none",
            self.config.label,
            self.live_workers.load(Ordering::Acquire),
            self.config.workers
        );
    }

    /// Notes that the pool may have lost its last worker.
    ///
    /// Called after `live_workers` has been decremented. It does not report
    /// immediately: every ordinary replacement passes through zero live
    /// workers for as long as a bootstrap takes, and announcing those produced
    /// far more "no live worker" lines than recoveries, which reads as a pile
    /// of unresolved outages. Instead it records the start and schedules one
    /// check, so a pool that is still down after `POOL_OUTAGE_NOTICE_AFTER`
    /// says so and a pool that simply replaced a worker stays silent. Both
    /// lines therefore use the same threshold and always appear in pairs.
    fn note_worker_lost(self: &Arc<Self>, previous_live: usize) {
        // Losing every worker is the point of a shutdown, not an outage.
        if previous_live != 1 || !self.spawn_gate.is_serving() {
            return;
        }
        let began = self.elapsed_ms().max(1);
        self.outage_since_ms.store(began, Ordering::Release);
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(POOL_OUTAGE_NOTICE_AFTER).await;
            // Still the same outage, and still ongoing. A recovery clears
            // `outage_since_ms`, and a later outage overwrites it, so an
            // unchanged value is what proves this check still applies.
            if shared.outage_since_ms.load(Ordering::Acquire) != began
                || shared.live_workers.load(Ordering::Acquire) != 0
                || !shared.spawn_gate.is_serving()
            {
                return;
            }
            log_error!(
                "PHP worker pool {} has no live worker after {} ms; requests are refused until one is READY",
                shared.config.label,
                POOL_OUTAGE_NOTICE_AFTER.as_millis()
            );
        });
    }

    /// The reload count now, and a receiver that has seen it.
    fn current_epoch(&self) -> (u64, watch::Receiver<u64>) {
        let mut receiver = self.epoch.subscribe();
        let epoch = *receiver.borrow_and_update();
        (epoch, receiver)
    }

    /// Counts a request refused by a full queue and reports it, at most once
    /// per [`QUEUE_FULL_NOTICE_INTERVAL`]. Without the line a client's 503 has
    /// no trace here, and it is the first sign of too few workers.
    fn note_queue_full(&self) {
        self.queue_refusals.fetch_add(1, Ordering::Relaxed);
        let now = self.elapsed_ms().max(1);
        let last = self.queue_notice_ms.load(Ordering::Relaxed);
        if (last != 0 && now.saturating_sub(last) < QUEUE_FULL_NOTICE_INTERVAL.as_millis() as u64)
            || self
                .queue_notice_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let refused = self.queue_refusals.swap(0, Ordering::Relaxed);
        log_warn!(
            "PHP worker pool {} is full: {refused} request(s) answered 503 since the last such line; \
             all {} worker(s) are busy and {} requests wait. Raise workers (HAMSTER_PHP_WORKERS) \
             or queue_capacity (doc/PHP_SIZING.md)",
            self.config.label,
            self.config.workers,
            self.config.queue_capacity
        );
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Counts one execution timeout for a slot and for the pool.
    ///
    /// Deliberately does not touch `consecutive_failures`: the application ran
    /// too long, which is no evidence about whether this slot can start.
    fn record_execution_timeout(&self, slot: usize) -> u64 {
        self.total_execution_timeouts.fetch_add(1, Ordering::AcqRel);
        let mut timeouts = 0;
        self.update_slot(slot, |snapshot| {
            snapshot.execution_timeouts = snapshot.execution_timeouts.saturating_add(1);
            timeouts = snapshot.execution_timeouts;
        });
        timeouts
    }

    fn increment_failure(&self, slot: usize) -> usize {
        let mut failures = 0;
        self.update_slot(slot, |snapshot| {
            snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
            snapshot.failure_free_since = None;
            failures = snapshot.consecutive_failures;
        });
        failures
    }

    fn stop_slot(self: &Arc<Self>, slot: usize, generation: u64) {
        let mut previous_live = 0;
        self.update_slot(slot, |snapshot| {
            if snapshot.generation == generation {
                if snapshot.pid.take().is_some() {
                    previous_live = self.live_workers.fetch_sub(1, Ordering::AcqRel);
                }
                if snapshot.state == WorkerLifecycleState::Ready {
                    self.ready_workers.fetch_sub(1, Ordering::AcqRel);
                }
                snapshot.state = WorkerLifecycleState::Stopped;
            }
        });
        self.note_worker_lost(previous_live);
    }

    fn try_acquire_recycle(&self, slot: usize) -> bool {
        self.recycle_owner
            .compare_exchange(0, slot + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn release_recycle(&self, slot: usize) {
        let _ =
            self.recycle_owner
                .compare_exchange(slot + 1, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

fn spawn_initial_generation(tasks: &mut JoinSet<GenerationExit>, spec: InitialGenerationSpec) {
    let slot = spec.slot;
    let generation = spec.generation;
    let fallback_idle_tx = spec.idle_tx.clone();
    let epoch = spec.shared.current_epoch();
    tasks.spawn(async move {
        let task = tokio::spawn(run_worker_generation(
            spec.slot,
            spec.generation,
            spec.spawn_reason,
            spec.worker,
            spec.worker_tx,
            spec.worker_rx,
            spec.idle_tx,
            spec.worker_shutdown_rx,
            spec.shared,
            Some(spec.spawned_at),
            epoch,
        ));
        match task.await {
            Ok(exit) => exit,
            Err(error) => GenerationExit {
                slot,
                generation,
                idle_tx: fallback_idle_tx,
                outcome: GenerationOutcome::Failed(format!(
                    "generation task terminated unexpectedly: {error}"
                )),
            },
        }
    });
}

#[allow(clippy::too_many_arguments)]
/// Owns one generation exclusively: its process, pipes, protocol state and
/// capacity-1 mailbox.
///
/// # Publishing a capability
///
/// A capability goes to the shared idle stash, or straight to the dispatcher
/// when it holds a job and found the stash empty (see [`IdleStash`]). Neither
/// waits, so a generation never blocks on publishing. Publishing fails once
/// the dispatcher has gone, which is what ends an idle generation at
/// shutdown; `supervisor_task` still signals `worker_shutdown_tx` only after
/// the dispatcher has converged, so a job the dispatcher holds always has a
/// generation left to take it.
async fn run_worker_generation(
    slot: usize,
    generation: u64,
    spawn_reason: WorkerSpawnReason,
    mut worker: PhpWorker,
    worker_tx: mpsc::Sender<WorkerCommand>,
    mut worker_rx: mpsc::Receiver<WorkerCommand>,
    idle_tx: mpsc::Sender<IdleWorker>,
    mut shutdown_rx: watch::Receiver<bool>,
    shared: Arc<PoolShared>,
    already_ready_at: Option<Instant>,
    (epoch, epoch_rx): (u64, watch::Receiver<u64>),
) -> GenerationExit {
    let spawned_at = already_ready_at.unwrap_or_else(Instant::now);
    if already_ready_at.is_none() {
        let pid = worker
            .pid()
            .expect("started PHP generation must have a PID");
        shared.mark_ready(slot, generation, pid, spawn_reason, spawned_at);
    }
    shared.slot_epochs[slot].store(epoch, Ordering::Release);
    if spawn_reason.is_planned() {
        shared.release_recycle(slot);
    }
    let cleaning = Arc::new(CleanupState::default());
    // Brief cleanups still to be seen before this worker is preferred while
    // it cleans up.
    let mut distrust = 0_u8;
    let idle = || IdleWorker {
        slot,
        generation,
        mailbox: worker_tx.clone(),
        cleaning: Arc::clone(&cleaning),
    };
    if shared.publish_idle(&idle_tx, idle()).is_err() {
        let result = worker.shutdown().await;
        return GenerationExit {
            slot,
            generation,
            idle_tx,
            outcome: GenerationOutcome::Stopped(result),
        };
    }

    let mut plan = RecyclePlan::new(&shared.config, spawned_at, worker.pid());
    // One wait for the whole generation: a new one per request would register
    // and drop a waiter on every idle turn.
    let mut reload_rx = epoch_rx.clone();
    let reload_requested = async move { reload_rx.changed().await };
    tokio::pin!(reload_requested);
    // A job taken while the previous request cleaned up, and its request if
    // that was already written to PHP.
    let mut carried: Option<(PhpJob, Option<SentRequest>)> = None;
    loop {
        let (job, sent) = if let Some(carried) = carried.take() {
            carried
        } else {
            let wake = plan.next_wake();
            let command = tokio::select! {
                command = worker_rx.recv() => command,
                // An idle worker that dies is found now, not on the job sent
                // to it next. Dispatch takes the most recently idle worker
                // first, so under light traffic a dead one at the back of the
                // stash could otherwise wait unnoticed indefinitely.
                error = worker.exited_while_idle() => {
                    requeue_unsent(&mut worker_rx, &shared);
                    return cleanup_failed(slot, generation, idle_tx, &shared, &error);
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        None
                    } else {
                        continue;
                    }
                }
                // The pool owns the sender, so this only resolves on a reload.
                _ = &mut reload_requested, if !plan.reload => {
                    plan.reload();
                    continue;
                }
                _ = async {
                    match wake {
                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                        None => pending::<()>().await,
                    }
                } => {
                    let Some(reason) = plan.due(Instant::now()) else {
                        continue;
                    };
                    if shared.try_acquire_recycle(slot) {
                        shared.mark_recycling(slot, generation);
                        worker_rx.close();
                        let outcome = drain_and_stop_generation(
                            slot,
                            generation,
                            &mut worker,
                            &mut worker_rx,
                            &shared,
                            Some(reason),
                        ).await;
                        return GenerationExit { slot, generation, idle_tx, outcome };
                    }
                    plan.postpone(reason, Instant::now());
                    continue;
                }
            };
            let Some(command) = command else {
                worker_rx.close();
                let outcome = drain_and_stop_generation(
                    slot,
                    generation,
                    &mut worker,
                    &mut worker_rx,
                    &shared,
                    None,
                )
                .await;
                return GenerationExit {
                    slot,
                    generation,
                    idle_tx,
                    outcome,
                };
            };
            let WorkerCommand::Job(job) = command;
            (job, None)
        };
        if sent.is_none() && job.response_tx.is_closed() {
            if shared.publish_idle(&idle_tx, idle()).is_err() {
                break;
            }
            continue;
        }
        shared.mark_busy(slot, generation);
        job.note_taken(worker.pid());
        let result = match sent {
            None => worker.begin(&job.request).await,
            Some(sent) => worker.receive_overlapped(sent).await,
        };
        match result {
            Ok(begun) => {
                let request_count = shared.record_success(slot, generation);
                let _ = job.response_tx.send(Ok(begun.response));
                if let Some(body) = begun.pending_body
                    && let Err(error) = worker.finish_body(body).await
                {
                    return cleanup_failed(slot, generation, idle_tx, &shared, &error);
                }
                if !plan.reload && epoch_rx.has_changed().unwrap_or(false) {
                    plan.reload();
                }
                let recycle_reason = plan.after_request(request_count, Instant::now());
                if let Some(pending) = begun.pending_cleanup {
                    // The client has its response and PHP is cleaning
                    // up. Offer this generation for the next job now,
                    // so the dispatcher's round trip overlaps the
                    // cleanup instead of following it. A job it sends
                    // waits in the mailbox and is written to PHP only
                    // after CLEANUP_DONE; if cleanup fails it was never
                    // sent and goes back to the queue.
                    cleaning.begin(distrust == 0);
                    let cleanup_began = Instant::now();
                    let offered = recycle_reason.is_none()
                        && !*shutdown_rx.borrow()
                        && shared.publish_idle(&idle_tx, idle()).is_ok();
                    if !offered {
                        cleaning.end();
                        if let Err(error) = worker.finish_cleanup(pending).await {
                            return cleanup_failed(slot, generation, idle_tx, &shared, &error);
                        }
                    } else {
                        // The request of a job that arrives now is
                        // written while PHP cleans up, so PHP reads it
                        // as soon as it reports CLEANUP_DONE.
                        let next = async {
                            loop {
                                match worker_rx.recv().await {
                                    Some(WorkerCommand::Job(job))
                                        if job.response_tx.is_closed() =>
                                    {
                                        // That used the capability;
                                        // offer the generation again.
                                        if shared.publish_idle(&idle_tx, idle()).is_err() {
                                            return None;
                                        }
                                    }
                                    Some(WorkerCommand::Job(job)) => return Some(job),
                                    None => return None,
                                }
                            }
                        };
                        let (cleanup, overlap) = worker
                            .finish_cleanup_overlapping(
                                pending,
                                next,
                                |job: &PhpJob| &job.request,
                                |job| job.may_move,
                                |job| shared.move_job(job),
                            )
                            .await;
                        cleaning.end();
                        distrust = if cleanup_began.elapsed() > BRIEF_CLEANUP {
                            BRIEF_CLEANUPS_TO_TRUST
                        } else {
                            distrust.saturating_sub(1)
                        };
                        match (cleanup, overlap) {
                            (Ok(()), Overlap::Nothing) => {
                                shared.mark_ready_after_job(slot, generation);
                            }
                            (Ok(()), Overlap::Held(job)) => carried = Some((job, None)),
                            (Ok(()), Overlap::Moved) => {
                                shared.mark_ready_after_job(slot, generation);
                                if shared.publish_idle(&idle_tx, idle()).is_err() {
                                    break;
                                }
                            }
                            (Ok(()), Overlap::Sent(job, sent)) => {
                                carried = Some((job, Some(sent)));
                            }
                            (Ok(()), Overlap::WriteFailed { .. }) => {
                                unreachable!("a failed write ends the cleanup wait with an error")
                            }
                            (Err(error), overlap) => {
                                match overlap {
                                    Overlap::Nothing | Overlap::Moved => {}
                                    Overlap::Held(job)
                                    | Overlap::WriteFailed {
                                        job,
                                        started: false,
                                    } => requeue_job(&shared, job),
                                    Overlap::Sent(job, _)
                                    | Overlap::WriteFailed { job, started: true } => {
                                        // Possibly read by PHP: never sent again.
                                        let _ = job.response_tx.send(Err(PoolJobError::Worker(
                                            format!("worker failed before answering: {error}"),
                                        )));
                                    }
                                }
                                requeue_unsent(&mut worker_rx, &shared);
                                return cleanup_failed(slot, generation, idle_tx, &shared, &error);
                            }
                        }
                        continue;
                    }
                }
                if *shutdown_rx.borrow() {
                    worker_rx.close();
                    let outcome = drain_and_stop_generation(
                        slot,
                        generation,
                        &mut worker,
                        &mut worker_rx,
                        &shared,
                        None,
                    )
                    .await;
                    return GenerationExit {
                        slot,
                        generation,
                        idle_tx,
                        outcome,
                    };
                }
                if let Some(reason) = recycle_reason {
                    if shared.try_acquire_recycle(slot) {
                        shared.mark_recycling(slot, generation);
                        worker_rx.close();
                        let outcome = drain_and_stop_generation(
                            slot,
                            generation,
                            &mut worker,
                            &mut worker_rx,
                            &shared,
                            Some(reason),
                        )
                        .await;
                        return GenerationExit {
                            slot,
                            generation,
                            idle_tx,
                            outcome,
                        };
                    }
                    plan.postpone(reason, Instant::now());
                }
                shared.mark_ready_after_job(slot, generation);
                if shared.publish_idle(&idle_tx, idle()).is_err() {
                    break;
                }
            }
            Err(error) => {
                let message = error.to_string();
                if let Some(job) = redispatch_not_started(&shared, &error, job) {
                    let _ = job.response_tx.send(Err(job_error(&error, message)));
                }
                shared.mark_unavailable(slot, generation);
                log_warn!(
                    "PHP worker pool {} slot {slot} generation {generation} became unavailable: {error}",
                    shared.config.label
                );
                return GenerationExit {
                    slot,
                    generation,
                    idle_tx,
                    outcome: classify_generation_exit(&error),
                };
            }
        }
    }

    let result = worker.shutdown().await;
    GenerationExit {
        slot,
        generation,
        idle_tx,
        outcome: GenerationOutcome::Stopped(result),
    }
}

/// Maps a failed transaction onto what its client is told.
///
/// Mirrors `classify_generation_exit`: the same distinction that decides the
/// slot's recovery policy also decides which response the client receives, so
/// the two can never disagree about what happened.
fn job_error(error: &PhpWorkerError, message: String) -> PoolJobError {
    match error {
        PhpWorkerError::ExecutionTimeout(_) => PoolJobError::ExecutionTimeout(message),
        _ => PoolJobError::Worker(message),
    }
}

/// When a generation is next due for a planned recycle, and why.
///
/// Four limits feed it: `max_requests` and `max_worker_memory` are decided
/// after a request, `max_worker_age` and `max_idle_time` by a timer while the
/// generation is idle. Resident memory is read at most once per
/// [`MEMORY_CHECK_INTERVAL`]: a request that finishes sooner than that after
/// the last reading arms a timer for the next one instead, so the read stays
/// off the hot path and a worker that grew and then went quiet is still found.
///
/// Only one slot of a pool recycles at a time. A generation that is due but
/// finds the permit taken is [`postpone`](Self::postpone)d and asks again
/// after [`RECYCLE_RETRY_DELAY`].
struct RecyclePlan {
    max_requests: Option<u64>,
    /// `spawned_at + max_worker_age`.
    age_deadline: Option<Instant>,
    /// Cleared once an age recycle is postponed: the retry carries it.
    age_timer: bool,
    max_idle: Option<Duration>,
    /// End of the last request; `None` before the first, so a worker that
    /// never served is not replaced for idling, and while an idle recycle
    /// waits for the permit.
    last_served: Option<Instant>,
    max_memory: Option<u64>,
    pid: Option<u32>,
    memory_read_at: Option<Instant>,
    /// A reading skipped because the last was too recent, to be taken then.
    memory_due_at: Option<Instant>,
    retry: Option<(Instant, WorkerSpawnReason)>,
    /// A worker reload asked for this generation's replacement. Stays set: it
    /// is due after every request and on every wake until it gets the permit.
    reload: bool,
}

impl RecyclePlan {
    /// Makes the generation due for replacement now.
    fn reload(&mut self) {
        self.reload = true;
        self.retry = Some((Instant::now(), WorkerSpawnReason::Reload));
    }

    fn new(config: &PhpWorkerPoolConfig, spawned_at: Instant, pid: Option<u32>) -> Self {
        Self {
            max_requests: config.max_requests,
            age_deadline: config.max_worker_age.map(|maximum| spawned_at + maximum),
            age_timer: true,
            max_idle: config.max_idle_time,
            last_served: None,
            max_memory: config.max_worker_memory,
            pid,
            memory_read_at: None,
            memory_due_at: None,
            retry: None,
            reload: false,
        }
    }

    fn idle_deadline(&self) -> Option<Instant> {
        Some(self.last_served? + self.max_idle?)
    }

    /// The earliest instant the idle generation must wake to look again.
    fn next_wake(&self) -> Option<Instant> {
        [
            self.retry.map(|(at, _)| at),
            self.memory_due_at,
            self.age_deadline.filter(|_| self.age_timer),
            self.idle_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether a generation that has just served `request_count` requests is
    /// due for a planned recycle.
    fn after_request(&mut self, request_count: u64, now: Instant) -> Option<WorkerSpawnReason> {
        self.last_served = Some(now);
        if self.reload {
            return Some(WorkerSpawnReason::Reload);
        }
        if self
            .max_requests
            .is_some_and(|maximum| request_count >= maximum)
        {
            return Some(WorkerSpawnReason::MaxRequests);
        }
        if self.age_deadline.is_some_and(|deadline| now >= deadline) {
            return Some(WorkerSpawnReason::MaxAge);
        }
        if self.memory_exceeded(now) {
            return Some(WorkerSpawnReason::MaxMemory);
        }
        // An idle recycle waiting for the permit no longer applies: the
        // generation was busy again, and its idle time starts over.
        if matches!(self.retry, Some((_, WorkerSpawnReason::MaxIdle))) {
            self.retry = None;
        }
        None
    }

    /// The reason an idle generation woken by [`next_wake`](Self::next_wake)
    /// is due, if any.
    fn due(&mut self, now: Instant) -> Option<WorkerSpawnReason> {
        if let Some((at, reason)) = self.retry
            && now >= at
        {
            self.retry = None;
            return Some(reason);
        }
        if self.memory_due_at.is_some_and(|at| now >= at) && self.memory_exceeded(now) {
            return Some(WorkerSpawnReason::MaxMemory);
        }
        if self.age_timer && self.age_deadline.is_some_and(|deadline| now >= deadline) {
            return Some(WorkerSpawnReason::MaxAge);
        }
        if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            return Some(WorkerSpawnReason::MaxIdle);
        }
        None
    }

    /// Another slot holds the recycle permit: ask again shortly, and stop the
    /// timer that fired from firing again meanwhile.
    fn postpone(&mut self, reason: WorkerSpawnReason, now: Instant) {
        self.retry = Some((now + RECYCLE_RETRY_DELAY, reason));
        match reason {
            WorkerSpawnReason::MaxAge => self.age_timer = false,
            WorkerSpawnReason::MaxIdle => self.last_served = None,
            _ => {}
        }
    }

    /// Reads resident memory unless it was read less than
    /// [`MEMORY_CHECK_INTERVAL`] ago, in which case the next reading is armed.
    fn memory_exceeded(&mut self, now: Instant) -> bool {
        let Some(maximum) = self.max_memory else {
            return false;
        };
        if let Some(read_at) = self.memory_read_at
            && now < read_at + MEMORY_CHECK_INTERVAL
        {
            self.memory_due_at = Some(read_at + MEMORY_CHECK_INTERVAL);
            return false;
        }
        self.memory_read_at = Some(now);
        self.memory_due_at = None;
        self.pid
            .and_then(resident_memory::bytes)
            .is_some_and(|bytes| bytes > maximum)
    }
}

#[cfg(test)]
mod recycle_plan_tests {
    use super::*;

    fn new_plan(
        max_requests: Option<u64>,
        max_worker_age: Option<Duration>,
        max_worker_memory: Option<u64>,
        max_idle_time: Option<Duration>,
        spawned_at: Instant,
    ) -> RecyclePlan {
        RecyclePlan {
            max_requests,
            age_deadline: max_worker_age.map(|maximum| spawned_at + maximum),
            age_timer: true,
            max_idle: max_idle_time,
            last_served: None,
            max_memory: max_worker_memory,
            // This test process stands in for a worker: its own resident
            // memory is always far above one byte.
            pid: Some(std::process::id()),
            memory_read_at: None,
            memory_due_at: None,
            retry: None,
            reload: false,
        }
    }

    #[test]
    fn idle_time_counts_only_after_a_served_request() {
        let start = Instant::now();
        let idle = Duration::from_secs(5);
        let mut plan = new_plan(None, None, None, Some(idle), start);
        assert_eq!(
            plan.next_wake(),
            None,
            "a never-used worker is not idle-recycled"
        );
        assert_eq!(plan.after_request(1, start), None);
        assert_eq!(plan.next_wake(), Some(start + idle));
        assert_eq!(plan.due(start + idle - Duration::from_millis(1)), None);
        assert_eq!(plan.due(start + idle), Some(WorkerSpawnReason::MaxIdle));
    }

    #[test]
    fn a_postponed_idle_recycle_is_dropped_once_the_worker_serves_again() {
        let start = Instant::now();
        let idle = Duration::from_secs(5);
        let mut plan = new_plan(None, None, None, Some(idle), start);
        plan.after_request(1, start);
        let due = start + idle;
        assert_eq!(plan.due(due), Some(WorkerSpawnReason::MaxIdle));
        plan.postpone(WorkerSpawnReason::MaxIdle, due);
        assert_eq!(plan.next_wake(), Some(due + RECYCLE_RETRY_DELAY));
        let served = due + Duration::from_millis(10);
        assert_eq!(plan.after_request(2, served), None);
        assert_eq!(plan.next_wake(), Some(served + idle));
    }

    #[test]
    fn memory_is_read_at_most_once_per_interval_and_a_skipped_reading_is_armed() {
        let start = Instant::now();
        let mut plan = new_plan(None, None, Some(1), None, start);
        assert_eq!(
            plan.after_request(1, start),
            Some(WorkerSpawnReason::MaxMemory)
        );
        // Too soon for another reading: none is taken, the next is armed.
        let soon = start + Duration::from_millis(10);
        assert_eq!(plan.after_request(2, soon), None);
        assert_eq!(plan.next_wake(), Some(start + MEMORY_CHECK_INTERVAL));
        assert_eq!(plan.due(soon), None);
        assert_eq!(
            plan.due(start + MEMORY_CHECK_INTERVAL),
            Some(WorkerSpawnReason::MaxMemory)
        );
    }

    #[test]
    fn memory_under_the_limit_does_not_recycle() {
        let start = Instant::now();
        let mut plan = new_plan(None, None, Some(u64::MAX), None, start);
        assert_eq!(plan.after_request(1, start), None);
        assert_eq!(plan.next_wake(), None);
    }

    #[test]
    fn requests_then_age_then_memory_decide_after_a_request() {
        let start = Instant::now();
        let age = Duration::from_secs(60);
        let mut plan = new_plan(Some(2), Some(age), Some(1), None, start);
        assert_eq!(
            plan.after_request(2, start),
            Some(WorkerSpawnReason::MaxRequests)
        );
        let mut plan = new_plan(None, Some(age), Some(1), None, start);
        assert_eq!(
            plan.after_request(1, start + age),
            Some(WorkerSpawnReason::MaxAge)
        );
    }

    #[test]
    fn a_postponed_age_recycle_retries_instead_of_refiring() {
        let start = Instant::now();
        let age = Duration::from_secs(1);
        let mut plan = new_plan(None, Some(age), None, None, start);
        let due = start + age;
        assert_eq!(plan.due(due), Some(WorkerSpawnReason::MaxAge));
        plan.postpone(WorkerSpawnReason::MaxAge, due);
        assert_eq!(plan.next_wake(), Some(due + RECYCLE_RETRY_DELAY));
        assert_eq!(plan.due(due + Duration::from_millis(1)), None);
        assert_eq!(
            plan.due(due + RECYCLE_RETRY_DELAY),
            Some(WorkerSpawnReason::MaxAge)
        );
    }

    #[test]
    fn planned_reasons_hold_the_recycle_permit() {
        assert!(WorkerSpawnReason::MaxMemory.is_planned());
        assert!(WorkerSpawnReason::MaxIdle.is_planned());
        assert!(!WorkerSpawnReason::Respawn.is_planned());
        assert!(!WorkerSpawnReason::Initial.is_planned());
    }
}

/// Puts back the job a generation was given while it cleaned up, after that
/// cleanup failed. The job only ever sat in the mailbox: nothing was written
/// to PHP, so this is a closed mailbox in effect, the first of the provably
/// safe redispatch cases, and it does not count against the job's
/// redispatch allowance. Only a full or closed queue fails it.
fn requeue_unsent(worker_rx: &mut mpsc::Receiver<WorkerCommand>, shared: &PoolShared) {
    worker_rx.close();
    while let Ok(WorkerCommand::Job(job)) = worker_rx.try_recv() {
        requeue_job(shared, job);
    }
}

/// Queues a job PHP never received again, or fails it as unavailable when
/// the queue cannot take it.
fn requeue_job(shared: &PoolShared, job: PhpJob) {
    if job.response_tx.is_closed() {
        return;
    }
    let returned = match shared.jobs_tx.get() {
        Some(jobs_tx) => match shared.enqueue(jobs_tx, job) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(job) | mpsc::error::TrySendError::Closed(job)) => {
                job
            }
        },
        None => job,
    };
    let _ = returned.response_tx.send(Err(PoolJobError::Unavailable));
}

/// Retires a generation whose cleanup failed after its response was sent.
/// The job is already answered, so unlike a failed request nothing is failed
/// or dispatched again.
fn cleanup_failed(
    slot: usize,
    generation: u64,
    idle_tx: mpsc::Sender<IdleWorker>,
    shared: &PoolShared,
    error: &PhpWorkerError,
) -> GenerationExit {
    shared.mark_unavailable(slot, generation);
    log_warn!(
        "PHP worker pool {} slot {slot} generation {generation} became unavailable: {error}",
        shared.config.label
    );
    GenerationExit {
        slot,
        generation,
        idle_tx,
        outcome: classify_generation_exit(error),
    }
}

/// Maps a failed transaction onto the recovery policy its slot receives.
///
/// An execution timeout is the application's fault; every other failure is
/// evidence about the slot itself. Only the latter may move a slot along the
/// backoff ladder, because that ladder exists to stop a slot that cannot start
/// from spawning in a tight loop.
fn classify_generation_exit(error: &PhpWorkerError) -> GenerationOutcome {
    match error {
        PhpWorkerError::ExecutionTimeout(message) => {
            GenerationOutcome::ExecutionTimeout(message.clone())
        }
        other => GenerationOutcome::Failed(other.to_string()),
    }
}

/// Queues a job again when, and only when, the worker proved it never received
/// the request.
///
/// This is the second of the two provably-safe redispatch cases. The first is a
/// closed generation mailbox, which the dispatcher already handles: a closed
/// mailbox means the generation task is gone and never took the job. This one
/// means the process was already dead before any byte of the frame was written,
/// so PHP cannot have started executing. Every other failure, including a
/// timeout and any failure after a partial write, stays a 502.
///
/// Returns the job when it must be failed instead, and `None` when it has been
/// queued again or its client has already disconnected.
fn redispatch_not_started(
    shared: &PoolShared,
    error: &PhpWorkerError,
    mut job: PhpJob,
) -> Option<PhpJob> {
    if !matches!(error, PhpWorkerError::NotStarted(_)) {
        return Some(job);
    }
    if job.redispatches >= MAX_NOT_STARTED_REDISPATCHES {
        return Some(job);
    }
    if job.response_tx.is_closed() {
        return None;
    }
    let Some(jobs_tx) = shared.jobs_tx.get() else {
        return Some(job);
    };
    job.redispatches += 1;
    match shared.enqueue(jobs_tx, job) {
        Ok(()) => None,
        Err(mpsc::error::TrySendError::Full(returned)) => Some(returned),
        Err(mpsc::error::TrySendError::Closed(returned)) => Some(returned),
    }
}

async fn drain_and_stop_generation(
    slot: usize,
    generation: u64,
    worker: &mut PhpWorker,
    worker_rx: &mut mpsc::Receiver<WorkerCommand>,
    shared: &PoolShared,
    recycle_reason: Option<WorkerSpawnReason>,
) -> GenerationOutcome {
    while let Some(WorkerCommand::Job(job)) = worker_rx.recv().await {
        if job.response_tx.is_closed() {
            continue;
        }
        shared.mark_busy(slot, generation);
        job.note_taken(worker.pid());
        match worker.begin(&job.request).await {
            Ok(begun) => {
                shared.record_success(slot, generation);
                let _ = job.response_tx.send(Ok(begun.response));
                if let Some(body) = begun.pending_body
                    && let Err(error) = worker.finish_body(body).await
                {
                    shared.mark_unavailable(slot, generation);
                    return classify_generation_exit(&error);
                }
                if let Some(pending) = begun.pending_cleanup
                    && let Err(error) = worker.finish_cleanup(pending).await
                {
                    shared.mark_unavailable(slot, generation);
                    return classify_generation_exit(&error);
                }
            }
            Err(error) => {
                let message = error.to_string();
                // Admission is already closed by the time a drain runs, so the
                // queue will refuse the job and it is failed exactly as before.
                // The call is kept so there is one rule, not two.
                if let Some(job) = redispatch_not_started(shared, &error, job) {
                    let _ = job.response_tx.send(Err(job_error(&error, message)));
                }
                shared.mark_unavailable(slot, generation);
                return classify_generation_exit(&error);
            }
        }
    }
    match worker.shutdown().await {
        Ok(()) => match recycle_reason {
            Some(reason) => GenerationOutcome::Recycle(reason),
            None => GenerationOutcome::Stopped(Ok(())),
        },
        Err(error) if recycle_reason.is_some() => GenerationOutcome::Failed(format!(
            "planned recycle failed to stop generation: {error}"
        )),
        Err(error) => GenerationOutcome::Stopped(Err(error)),
    }
}

async fn replacement_generation_task(mut spec: GenerationSpec) -> GenerationExit {
    if !spec.delay.is_zero() {
        tokio::select! {
            _ = tokio::time::sleep(spec.delay) => {}
            changed = spec.phase_rx.changed() => {
                if changed.is_err() || *spec.phase_rx.borrow() == ServingPhase::ShuttingDown {
                    return GenerationExit {
                        slot: spec.slot,
                        generation: spec.generation,
                        idle_tx: spec.idle_tx,
                        outcome: GenerationOutcome::CancelledBeforeSpawn,
                    };
                }
            }
        }
    }
    if !spec.shared.spawn_gate.is_serving() {
        return GenerationExit {
            slot: spec.slot,
            generation: spec.generation,
            idle_tx: spec.idle_tx,
            outcome: GenerationOutcome::CancelledBeforeSpawn,
        };
    }
    spec.shared.update_slot(spec.slot, |snapshot| {
        snapshot.state = WorkerLifecycleState::Bootstrapping;
    });
    // Taken before the process starts: a reload that begins while it boots
    // may be about code it has already read past, so it counts as a change.
    let epoch = spec.shared.current_epoch();
    let mut worker = PhpWorker::with_pool_timeouts(
        spec.shared.worker_configs[spec.slot].clone(),
        spec.shared.config.startup_timeout,
        spec.shared.config.request_timeout,
        Arc::clone(&spec.shared.config.label),
    );
    #[cfg(target_os = "linux")]
    worker.use_zygote(spec.shared.zygote.clone());
    match worker
        .start_guarded(&spec.shared.spawn_gate, Some(&mut spec.phase_rx))
        .await
    {
        Ok(_) if spec.shared.spawn_gate.is_serving() => {
            let (worker_tx, worker_rx) = mpsc::channel(1);
            run_worker_generation(
                spec.slot,
                spec.generation,
                spec.spawn_reason,
                worker,
                worker_tx,
                worker_rx,
                spec.idle_tx,
                spec.worker_shutdown_rx,
                spec.shared,
                None,
                epoch,
            )
            .await
        }
        Ok(_) => {
            let result = worker.shutdown().await;
            GenerationExit {
                slot: spec.slot,
                generation: spec.generation,
                idle_tx: spec.idle_tx,
                outcome: GenerationOutcome::Stopped(result),
            }
        }
        Err(error) => GenerationExit {
            slot: spec.slot,
            generation: spec.generation,
            idle_tx: spec.idle_tx,
            outcome: GenerationOutcome::BootstrapFailed(error.to_string()),
        },
    }
}

fn backoff_delay(consecutive_failures: usize) -> Duration {
    if consecutive_failures <= 1 {
        return Duration::ZERO;
    }
    let exponent = (consecutive_failures - 2).min(6) as u32;
    Duration::from_millis((100_u64 << exponent).min(5_000))
}

/// Delay for a slot whose failures have exhausted the fast backoff ladder.
///
/// Doubles from `COOLDOWN_BASE` up to `COOLDOWN_MAX` and stays there. The
/// shift is clamped before it is applied, so an unbounded failure count cannot
/// overflow the shift.
fn cooldown_delay(consecutive_failures: usize) -> Duration {
    let steps = consecutive_failures
        .saturating_sub(MAX_CONSECUTIVE_FAILURES + 1)
        .min(6) as u32;
    let millis = (COOLDOWN_BASE.as_millis() as u64) << steps;
    Duration::from_millis(millis.min(COOLDOWN_MAX.as_millis() as u64))
}

/// How long to wait before the next replacement generation for a slot.
///
/// Never returns "give up". A slot that keeps failing slows down to
/// `COOLDOWN_MAX` and keeps trying at that interval, so a temporary host
/// problem cannot turn into a permanent outage that needs an operator. The
/// delay depends only on the slot's own consecutive failure count, never on
/// HTTP throughput, concurrency, queue depth, or client behaviour, which is
/// what bounds the respawn rate independently of load.
fn replacement_delay(consecutive_failures: usize) -> Duration {
    if consecutive_failures <= MAX_CONSECUTIVE_FAILURES {
        backoff_delay(consecutive_failures)
    } else {
        cooldown_delay(consecutive_failures)
    }
}

fn spawn_replacement(
    tasks: &mut JoinSet<GenerationExit>,
    exit: GenerationExit,
    spawn_reason: WorkerSpawnReason,
    delay: Duration,
    phase_rx: &watch::Receiver<ServingPhase>,
    worker_shutdown_rx: &watch::Receiver<bool>,
    shared: &Arc<PoolShared>,
) {
    let generation = exit.generation.saturating_add(1);
    let slot = exit.slot;
    shared.begin_generation(exit.slot, generation, spawn_reason, delay);
    shared.total_respawns.fetch_add(1, Ordering::AcqRel);
    let spec = GenerationSpec {
        slot: exit.slot,
        generation,
        spawn_reason,
        delay,
        idle_tx: exit.idle_tx,
        phase_rx: phase_rx.clone(),
        worker_shutdown_rx: worker_shutdown_rx.clone(),
        shared: Arc::clone(shared),
    };
    let fallback_idle_tx = spec.idle_tx.clone();
    tasks.spawn(async move {
        let task = tokio::spawn(replacement_generation_task(spec));
        match task.await {
            Ok(exit) => exit,
            Err(error) => GenerationExit {
                slot,
                generation,
                idle_tx: fallback_idle_tx,
                outcome: GenerationOutcome::Failed(format!(
                    "replacement task terminated unexpectedly: {error}"
                )),
            },
        }
    });
}

/// Handles one generation that has ended while the pool is still serving.
///
/// # One live generation per slot
///
/// This is only ever reached from `generations.join_next()`, so the old
/// generation's task has already completed: its `PhpWorker`, child process,
/// pipes and mailbox receiver are dropped before `spawn_replacement` creates
/// the next generation for that slot. Two live generations for one slot
/// therefore never overlap.
///
/// That ordering is load-bearing, not incidental. It is what makes a closed
/// mailbox a reliable "this generation is gone" signal for `take_idle`, and it
/// is the first half of the stash bound proved in `stash_idle`. Spawning a
/// replacement before joining the old generation would break both, and would
/// also let a slot hold two PHP children at once.
fn handle_serving_exit(
    tasks: &mut JoinSet<GenerationExit>,
    exit: GenerationExit,
    phase_rx: &watch::Receiver<ServingPhase>,
    worker_shutdown_rx: &watch::Receiver<bool>,
    shared: &Arc<PoolShared>,
) {
    let (prior_reason, was_recycling) = {
        let snapshot = shared.slots[exit.slot]
            .read()
            .unwrap_or_else(|error| error.into_inner());
        (
            snapshot.spawn_reason,
            snapshot.state == WorkerLifecycleState::Recycling,
        )
    };
    match &exit.outcome {
        GenerationOutcome::ExecutionTimeout(reason) => {
            shared.record_exit(&exit, reason.clone());
            if was_recycling || prior_reason.is_planned() {
                shared.release_recycle(exit.slot);
            }
            let timeouts = shared.record_execution_timeout(exit.slot);
            log_info!(
                "PHP worker pool {} slot {} scheduling generation {} immediately (execution timeout {timeouts}; slot failure history unchanged)",
                shared.config.label,
                exit.slot,
                exit.generation.saturating_add(1)
            );
            // Zero delay, and no `increment_failure`. The respawn rate is
            // already bounded by the deadline itself: a slot cannot time out
            // more often than once per `request_timeout` plus its bootstrap,
            // which is why `request_timeout` has a validated floor.
            spawn_replacement(
                tasks,
                exit,
                WorkerSpawnReason::Respawn,
                Duration::ZERO,
                phase_rx,
                worker_shutdown_rx,
                shared,
            );
        }
        GenerationOutcome::Failed(reason) | GenerationOutcome::BootstrapFailed(reason) => {
            shared.record_exit(&exit, reason.clone());
            if was_recycling || prior_reason.is_planned() {
                shared.release_recycle(exit.slot);
            }
            let failures = shared.increment_failure(exit.slot);
            let delay = replacement_delay(failures);
            log_info!(
                "PHP worker pool {} slot {} scheduling generation {} after {} ms (failure {failures}{})",
                shared.config.label,
                exit.slot,
                exit.generation.saturating_add(1),
                delay.as_millis(),
                if failures > MAX_CONSECUTIVE_FAILURES {
                    ", cooldown"
                } else {
                    ""
                }
            );
            spawn_replacement(
                tasks,
                exit,
                WorkerSpawnReason::Respawn,
                delay,
                phase_rx,
                worker_shutdown_rx,
                shared,
            );
        }
        GenerationOutcome::Recycle(reason) => {
            let spawn_reason = *reason;
            shared.record_exit(&exit, format!("planned recycle: {reason:?}"));
            spawn_replacement(
                tasks,
                exit,
                spawn_reason,
                Duration::ZERO,
                phase_rx,
                worker_shutdown_rx,
                shared,
            );
        }
        GenerationOutcome::Stopped(result) => {
            let reason = match result {
                Ok(()) => "generation stopped".to_owned(),
                Err(error) => error.to_string(),
            };
            log_warn!(
                "PHP worker pool {} slot {} generation {} stopped unexpectedly: {reason}",
                shared.config.label,
                exit.slot,
                exit.generation
            );
            shared.record_exit(&exit, reason);
            shared.stop_slot(exit.slot, exit.generation);
        }
        GenerationOutcome::CancelledBeforeSpawn => {
            shared.stop_slot(exit.slot, exit.generation);
        }
    }
}

fn handle_shutdown_exit(
    exit: GenerationExit,
    shared: &Arc<PoolShared>,
    first_error: &mut Option<PhpWorkerError>,
) {
    let (prior_reason, was_recycling) = {
        let snapshot = shared.slots[exit.slot]
            .read()
            .unwrap_or_else(|error| error.into_inner());
        (
            snapshot.spawn_reason,
            snapshot.state == WorkerLifecycleState::Recycling,
        )
    };
    if was_recycling || prior_reason.is_planned() {
        shared.release_recycle(exit.slot);
    }
    let reason = match &exit.outcome {
        GenerationOutcome::Failed(reason)
        | GenerationOutcome::BootstrapFailed(reason)
        | GenerationOutcome::ExecutionTimeout(reason) => reason.clone(),
        GenerationOutcome::Recycle(reason) => format!("planned recycle: {reason:?}"),
        GenerationOutcome::Stopped(Ok(())) => "generation stopped during shutdown".to_owned(),
        GenerationOutcome::Stopped(Err(error)) => {
            first_error.get_or_insert_with(|| {
                PhpWorkerError::Shutdown(format!(
                    "slot {} generation {}: {error}",
                    exit.slot, exit.generation
                ))
            });
            error.to_string()
        }
        GenerationOutcome::CancelledBeforeSpawn => "replacement cancelled by shutdown".to_owned(),
    };
    shared.record_exit(&exit, reason);
    shared.stop_slot(exit.slot, exit.generation);
}

#[allow(clippy::too_many_arguments)]
async fn supervisor_task(
    mut generations: JoinSet<GenerationExit>,
    mut dispatcher: JoinHandle<()>,
    dispatcher_shutdown_tx: oneshot::Sender<()>,
    worker_shutdown_tx: watch::Sender<bool>,
    phase_tx: watch::Sender<ServingPhase>,
    phase_rx: watch::Receiver<ServingPhase>,
    mut shutdown_rx: oneshot::Receiver<()>,
    shared: Arc<PoolShared>,
) -> Result<(), PhpWorkerError> {
    let mut dispatcher_shutdown_tx = Some(dispatcher_shutdown_tx);
    let mut dispatcher_finished = None;
    let mut first_error = None;

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            result = &mut dispatcher => {
                dispatcher_finished = Some(result);
                break;
            }
            joined = generations.join_next(), if !generations.is_empty() => {
                match joined {
                    Some(Ok(exit)) => handle_serving_exit(
                        &mut generations,
                        exit,
                        &phase_rx,
                        &worker_shutdown_tx.subscribe(),
                        &shared,
                    ),
                    Some(Err(error)) => {
                        first_error = Some(PhpWorkerError::Shutdown(format!(
                            "worker generation task failed: {error}"
                        )));
                        break;
                    }
                    None => {}
                }
            }
        }
    }

    shared.accepting.store(false, Ordering::Release);
    shared.spawn_gate.begin_shutdown();
    let _ = phase_tx.send(ServingPhase::ShuttingDown);

    if dispatcher_finished.is_none() {
        if let Some(shutdown_tx) = dispatcher_shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
        loop {
            tokio::select! {
                result = &mut dispatcher => {
                    dispatcher_finished = Some(result);
                    break;
                }
                joined = generations.join_next(), if !generations.is_empty() => {
                    match joined {
                        Some(Ok(exit)) => handle_shutdown_exit(exit, &shared, &mut first_error),
                        Some(Err(error)) => {
                            first_error.get_or_insert_with(|| PhpWorkerError::Shutdown(format!(
                                "worker generation task failed during dispatcher drain: {error}"
                            )));
                        }
                        None => {}
                    }
                }
            }
        }
    }

    if let Some(Err(error)) = dispatcher_finished {
        first_error.get_or_insert_with(|| {
            PhpWorkerError::Shutdown(format!("dispatcher task failed: {error}"))
        });
    }

    // The dispatcher has converged, so closing idle mailboxes cannot strand an
    // accepted job waiting for capacity that will never be published.
    let _ = worker_shutdown_tx.send(true);
    while let Some(joined) = generations.join_next().await {
        match joined {
            Ok(exit) => handle_shutdown_exit(exit, &shared, &mut first_error),
            Err(error) => {
                first_error.get_or_insert_with(|| {
                    PhpWorkerError::Shutdown(format!(
                        "worker generation task failed during shutdown: {error}"
                    ))
                });
            }
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

struct DispatcherAvailabilityGuard {
    shared: Arc<PoolShared>,
}

impl Drop for DispatcherAvailabilityGuard {
    fn drop(&mut self) {
        self.shared.accepting.store(false, Ordering::Release);
    }
}

/// Accepts a freshly published capability. Stale capabilities are dropped only
/// once the stash exceeds one live token per slot, which keeps the steady-state
/// cost at a length comparison while still bounding the stash.
///
/// # Bound
///
/// The stash holds at most `workers + 1` entries. The proof has two halves:
///
/// 1. At most one live capability exists per slot. `IdleWorker` is not `Clone`
///    and `run_worker_generation` publishes exactly one capability per command
///    it consumes. The supervisor joins a slot's old generation before
///    spawning its replacement (see `handle_serving_exit`), so two live
///    generations for one slot never overlap.
/// 2. Therefore a `retain` pass that drops closed mailboxes leaves at most
///    `workers` entries, and this function pushes at most one before checking.
///
/// A violation would mean the capability-per-generation invariant broke
/// somewhere upstream, so the assertion is placed here where it can catch it.
fn stash_idle(stash: &mut VecDeque<IdleWorker>, published: IdleWorker, workers: usize) {
    stash.push_back(published);
    if stash.len() > workers {
        stash.retain(|idle_worker| !idle_worker.mailbox.is_closed());
    }
    debug_assert!(
        stash.len() <= workers + 1,
        "idle stash holds {} capabilities for {workers} workers; at most one live \
         capability may exist per slot",
        stash.len()
    );
}

/// Returns the capability the next job goes to, discarding those whose
/// generation can no longer receive one, and whether the job may still leave
/// that generation for another.
///
/// The most recently published one wins. Under light load that keeps sending
/// work to the same worker, whose code and data are still in the CPU caches,
/// and leaves the others idle; at one connection on four workers this
/// measured 10 to 20% more Laravel requests per second than taking the
/// oldest.
///
/// That holds for a generation that is still cleaning up, too, as long as its
/// cleanups are brief: at one to three connections on four workers, passing
/// it over for a finished one cost Laravel 5 to 30% of its throughput. The
/// job then `may_move`, so a cleanup that turns out long holds it for
/// [`BRIEF_CLEANUP`] and no longer. Any other generation in cleanup is passed
/// over while a finished one is available.
fn take_idle(stash: &mut VecDeque<IdleWorker>) -> Option<(IdleWorker, bool)> {
    stash.retain(|idle_worker| !idle_worker.mailbox.is_closed());
    let finished = stash
        .iter()
        .rposition(|idle_worker| !idle_worker.cleaning.is_running());
    let newest = stash.len().checked_sub(1)?;
    let index = match finished {
        Some(finished) if !stash[newest].cleaning.is_brief() => finished,
        _ => newest,
    };
    let may_move = finished.is_some_and(|finished| finished != index);
    Some((stash.remove(index)?, may_move))
}

/// Returns a capability whose generation has finished its cleanup, if any.
fn take_finished(stash: &mut VecDeque<IdleWorker>) -> Option<IdleWorker> {
    stash.retain(|idle_worker| !idle_worker.mailbox.is_closed());
    let index = stash
        .iter()
        .rposition(|idle_worker| !idle_worker.cleaning.is_running())?;
    stash.remove(index)
}

async fn dispatcher_task(
    mut jobs_rx: mpsc::Receiver<PhpJob>,
    mut idle_rx: mpsc::Receiver<IdleWorker>,
    mut shutdown_rx: oneshot::Receiver<()>,
    shared: Arc<PoolShared>,
) {
    // Covers normal return, panic, and task abort. Dropping jobs_rx and any
    // locally held job also closes their response oneshots, so callers cannot
    // remain parked if this single dispatcher task exits unexpectedly.
    let _availability_guard = DispatcherAvailabilityGuard {
        shared: Arc::clone(&shared),
    };
    // Capabilities that reach the idle channel are moved to the shared stash
    // continuously, not only while a job is held, so a generation's publish
    // never waits on a full channel.
    let mut idle_closed = false;
    let mut draining = false;
    let stash = |idle_worker: IdleWorker| {
        stash_idle(
            &mut shared.idle_stash().workers,
            idle_worker,
            shared.config.workers,
        );
    };
    loop {
        let job = loop {
            if draining {
                tokio::select! {
                    biased;
                    job = jobs_rx.recv() => break job,
                    published = idle_rx.recv(), if !idle_closed => match published {
                        Some(idle_worker) => stash(idle_worker),
                        None => idle_closed = true,
                    },
                }
            } else {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => {
                        shared.accepting.store(false, Ordering::Release);
                        jobs_rx.close();
                        draining = true;
                    }
                    job = jobs_rx.recv() => break job,
                    published = idle_rx.recv(), if !idle_closed => match published {
                        Some(idle_worker) => stash(idle_worker),
                        None => idle_closed = true,
                    },
                }
            }
        };
        let Some(mut job) = job else {
            break;
        };
        shared.dequeued();
        if job.response_tx.is_closed() {
            continue;
        }

        loop {
            let taken = {
                let mut stash = shared.idle_stash();
                let taken = take_idle(&mut stash.workers);
                stash.dispatcher_waiting = taken.is_none() && !idle_closed;
                taken
            };
            let idle_worker = match taken {
                Some((idle_worker, may_move)) => {
                    job.may_move = may_move;
                    idle_worker
                }
                None => {
                    let published = if idle_closed {
                        None
                    } else {
                        idle_rx.recv().await
                    };
                    shared.idle_stash().dispatcher_waiting = false;
                    match published {
                        Some(idle_worker) => {
                            job.may_move = false;
                            idle_worker
                        }
                        None => {
                            shared.accepting.store(false, Ordering::Release);
                            jobs_rx.close();
                            let _ = job.response_tx.send(Err(PoolJobError::Unavailable));
                            while let Some(queued) = jobs_rx.recv().await {
                                shared.dequeued();
                                let _ = queued.response_tx.send(Err(PoolJobError::Unavailable));
                            }
                            return;
                        }
                    }
                }
            };
            match idle_worker.mailbox.try_send(WorkerCommand::Job(job)) {
                Ok(()) => break,
                Err(mpsc::error::TrySendError::Closed(WorkerCommand::Job(returned))) => {
                    job = returned;
                }
                Err(mpsc::error::TrySendError::Full(WorkerCommand::Job(returned))) => {
                    log_error!(
                        "PHP worker pool {} slot {} generation {} published an invalid full idle mailbox",
                        shared.config.label,
                        idle_worker.slot,
                        idle_worker.generation
                    );
                    let _ = returned.response_tx.send(Err(PoolJobError::Unavailable));
                    break;
                }
            }
        }
    }

    shared.accepting.store(false, Ordering::Release);
}

async fn fail_worker(inner: &mut WorkerSlot, reason: &str) {
    let slot = std::mem::replace(inner, WorkerSlot::Unavailable(reason.to_owned()));
    if let WorkerSlot::Running(mut worker) = slot {
        worker.child.terminate().await;
        worker.stderr_drained().await;
    }
}

async fn terminate_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn startup_io_context(child: &mut Child, error: ProtocolError) -> String {
    // Its pipe closes a moment before it can be reaped.
    let status = match timeout(EXIT_STATUS_WAIT, child.wait()).await {
        Ok(status) => status.map(Some),
        Err(_) => Ok(None),
    };
    match status {
        Ok(Some(status)) => format!(
            "process exited before READY with status {}: {error}",
            ExitReport(Some(status))
        ),
        Ok(None) => error.to_string(),
        Err(wait_error) => format!("{error}; process status unavailable: {wait_error}"),
    }
}

pub(crate) fn spawn_stderr_drain(
    mut stderr: impl AsyncRead + Unpin + Send + 'static,
    label: Arc<str>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0_u8; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) => break,
                Ok(length) => log_warn!(
                    "PHP worker pool {label} stderr: {}",
                    String::from_utf8_lossy(&buffer[..length]).trim_end()
                ),
                Err(error) => {
                    log_warn!("failed to drain PHP worker pool {label} stderr: {error}");
                    break;
                }
            }
        }
    })
}

enum HttpRequestError {
    UnsupportedVersion,
    UnsupportedTransferEncoding,
    TooLarge,
    TooManyHeaders,
    Timeout,
    Body,
    BudgetExhausted,
}

fn body_admission_response(error: HttpRequestError) -> HandlerResponse {
    // Refused before its body was read to the end: HTTP/1.1 cannot carry
    // another request on this connection, and Hyper closes it after the
    // response. Saying so lets a client that pools connections open a new
    // one instead of sending its next request into the close (RFC 9112,
    // section 9.6). HTTP/2 and HTTP/3 drop the header; their streams end
    // on their own.
    let body_unread = matches!(
        error,
        HttpRequestError::UnsupportedTransferEncoding
            | HttpRequestError::TooLarge
            | HttpRequestError::Timeout
            | HttpRequestError::Body
            | HttpRequestError::BudgetExhausted
    );
    let mut response = body_refusal(error);
    if body_unread {
        response
            .headers_mut()
            .insert(hyper::header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

fn body_refusal(error: HttpRequestError) -> HandlerResponse {
    match error {
        HttpRequestError::UnsupportedVersion => simple_response(
            StatusCode::HTTP_VERSION_NOT_SUPPORTED,
            "Unsupported HTTP Version",
        ),
        HttpRequestError::UnsupportedTransferEncoding => {
            simple_response(StatusCode::BAD_REQUEST, "Unsupported Transfer-Encoding")
        }
        HttpRequestError::TooLarge => {
            simple_response(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large")
        }
        HttpRequestError::TooManyHeaders => simple_response(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "Too Many Headers",
        ),
        HttpRequestError::Timeout => {
            simple_response(StatusCode::REQUEST_TIMEOUT, "Request Body Timeout")
        }
        HttpRequestError::Body => simple_response(StatusCode::BAD_REQUEST, "Invalid Request Body"),
        // The same class as a full worker queue: the request is well formed,
        // the server is out of a bounded resource right now. It is deliberately
        // not 413, because the body is within its own per-request limit.
        HttpRequestError::BudgetExhausted => simple_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Request Body Memory Budget",
        ),
    }
}

/// A reconstructed request and the budget reservation covering its bytes.
///
/// The two travel together from here until the job is dropped, which is what
/// makes "reserved bytes are never less than buffered bytes" hold on every
/// path rather than only on the success path.
pub(crate) struct AdmittedRequest {
    request: WorkerRequest,
    body: BodyReservation,
}

/// How much a growing body over-reserves before it has to ask again.
///
/// The reader mirrors `Vec`'s own doubling instead of stepping by a fixed
/// block: linear steps would make a 1 MiB body realloc and copy dozens of
/// times, which costs far more than the atomic it would save.
const BODY_GROWTH_FLOOR: usize = 8 * 1_024;

async fn http_request(
    request: Request<RequestBody>,
    connection: ConnectionInfo,
    body_read_timeout: Duration,
    budget: &Arc<BodyBudget>,
    limit: usize,
) -> Result<AdmittedRequest, HttpRequestError> {
    let (parts, mut body) = request.into_parts();
    let http_version = match parts.version {
        Version::HTTP_10 => WorkerHttpVersion::Http10,
        Version::HTTP_11 => WorkerHttpVersion::Http11,
        Version::HTTP_2 => WorkerHttpVersion::Http2,
        Version::HTTP_3 => WorkerHttpVersion::Http3,
        _ => return Err(HttpRequestError::UnsupportedVersion),
    };
    if parts.headers.len() > MAX_HEADERS {
        return Err(HttpRequestError::TooManyHeaders);
    }
    if unsupported_transfer_coding(&parts.headers) {
        return Err(HttpRequestError::UnsupportedTransferEncoding);
    }
    let declared = body.size_hint().lower();
    if declared > limit as u64 {
        return Err(HttpRequestError::TooLarge);
    }
    // A request with no body touches neither the allocator nor the budget.
    // This is the whole static/GET path, and it must stay free.
    if body.is_end_stream() {
        return Ok(AdmittedRequest {
            request: build_worker_request(parts, http_version, connection, Vec::new()),
            body: BodyReservation::none(),
        });
    }

    // Charge the declared length before reading a byte. A client that declares
    // a megabyte and then trickles it must pay for the megabyte up front,
    // otherwise sending slowly would be the cheapest way past the ceiling.
    let declared = declared as usize;
    let Some(mut reservation) = budget.reserve(declared) else {
        return Err(HttpRequestError::BudgetExhausted);
    };

    let bytes = match timeout(
        body_read_timeout,
        read_http_body(&mut body, declared, limit, &mut reservation),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => return Err(HttpRequestError::Timeout),
    };
    debug_assert!(
        !budget.is_enabled() || bytes.capacity() <= reservation.held(),
        "buffered {} bytes against a {} byte reservation",
        bytes.capacity(),
        reservation.held()
    );
    Ok(AdmittedRequest {
        request: build_worker_request(parts, http_version, connection, bytes),
        body: reservation,
    })
}

async fn read_http_body(
    body: &mut RequestBody,
    declared: usize,
    limit: usize,
    reservation: &mut BodyReservation,
) -> Result<Vec<u8>, HttpRequestError> {
    // Do not pre-allocate `declared` before the first bytes arrive, so a client
    // that declares a large Content-Length and sends nothing (or a trickle)
    // stays within `BODY_GROWTH_FLOOR`. Once real data passes that floor, jump
    // straight to `declared` (already admitted by `reservation`) rather than
    // doubling repeatedly through 16 KiB, 32 KiB, ..., 1 MiB.
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| HttpRequestError::Body)?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let needed = bytes.len().saturating_add(data.len());
        if needed > limit {
            return Err(HttpRequestError::TooLarge);
        }
        if needed > bytes.capacity() {
            let target =
                next_body_capacity(bytes.capacity(), bytes.is_empty(), needed, declared, limit);
            // Reserve, then allocate. The other order would let the process
            // hold memory the counter has not admitted yet.
            if !reservation.grow_to(target) {
                return Err(HttpRequestError::BudgetExhausted);
            }
            bytes.reserve_exact(target - bytes.len());
        }
        bytes.extend_from_slice(&data);
    }
    Ok(bytes)
}

/// Chooses the next buffer capacity for a request body.
///
/// A client that declares a large `Content-Length` and sends only a trickle
/// stays within [`BODY_GROWTH_FLOOR`]. Once real bytes pass that floor, the
/// buffer jumps straight to `declared` (already admitted by the reservation)
/// instead of doubling repeatedly through 16 KiB, 32 KiB, ..., 1 MiB.
fn next_body_capacity(
    current_capacity: usize,
    is_empty: bool,
    needed: usize,
    declared: usize,
    limit: usize,
) -> usize {
    if declared >= needed && needed > BODY_GROWTH_FLOOR {
        return declared;
    }
    if is_empty && declared == needed {
        return declared;
    }
    // Mirror Vec's own doubling, floored so a trickle of tiny frames does not
    // consult the budget on every frame, and capped at the per-request limit.
    let mut target = current_capacity.saturating_mul(2).max(BODY_GROWTH_FLOOR);
    if target > limit {
        target = limit;
    }
    if declared > 0 && declared < target && declared >= needed {
        target = declared;
    }
    target.max(needed)
}

fn unsupported_transfer_coding(headers: &hyper::HeaderMap) -> bool {
    let mut values = headers.get_all(hyper::header::TRANSFER_ENCODING).iter();
    let Some(value) = values.next() else {
        return false;
    };
    values.next().is_some()
        || !value
            .to_str()
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("chunked"))
}

fn build_worker_request(
    mut parts: hyper::http::request::Parts,
    http_version: WorkerHttpVersion,
    connection: ConnectionInfo,
    bytes: Vec<u8>,
) -> WorkerRequest {
    // Defense in depth for CVE-2016-5385 (httpoxy): never forward a `Proxy`
    // request header to any PHP worker even when called outside `RequestService`.
    parts.headers.remove(&crate::header_names::PROXY);
    let transport = connection.transport();
    WorkerRequest {
        http_version,
        scheme: connection.scheme(),
        peer_addr: transport.peer_addr(),
        local_addr: transport.local_addr(),
        method: parts.method,
        target: parts.uri,
        headers: parts.headers,
        body: bytes,
    }
}

fn http_response(worker: WorkerResponse) -> Result<HandlerResponse, String> {
    if !(200..=599).contains(&worker.status) {
        return Err(format!("invalid final status {}", worker.status));
    }
    let status = StatusCode::from_u16(worker.status).map_err(|error| error.to_string())?;
    let body = match worker.stream {
        Some(stream) => ResponseBody::worker(stream),
        None => ResponseBody::buffered(worker.body),
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    for (raw_name, raw_value) in worker.headers {
        let name = HeaderName::from_bytes(&raw_name).map_err(|error| error.to_string())?;
        if reserved_response_header(&name) {
            return Err(format!("worker may not set response header {name}"));
        }
        // Shares the payload's buffer instead of copying the value.
        let value = HeaderValue::from_maybe_shared(raw_value).map_err(|error| error.to_string())?;
        response.headers_mut().append(name, value);
    }
    response
        .headers_mut()
        .insert(SERVER, HeaderValue::from_static(SERVER_NAME));
    Ok(response)
}

/// Response headers a worker may not send. The PHP adapters drop the same names
/// from what an application returns, so their lists must match this one.
const RESERVED_RESPONSE_HEADERS: [&str; 11] = [
    "connection",
    "content-length",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "server",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn reserved_response_header(name: &HeaderName) -> bool {
    RESERVED_RESPONSE_HEADERS.contains(&name.as_str())
}

#[cfg(target_os = "linux")]
fn lane_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("HAMSTER_STREAM_LANE").is_ok_and(|value| value == "1"))
}

/// Writes the chunk at `position`, and those the worker announces right after
/// it, from one thread that waits on the worker's pipe
/// (`src/stream_lane.rs`). `None` when the connection cannot be lent, with
/// nothing done; else whether the stream ended.
#[cfg(target_os = "linux")]
async fn write_from_lane(
    worker: &mut RunningWorker,
    sender: &mut Option<WorkerStreamSender>,
    link: &std::sync::Arc<crate::stream_lane::StreamLink>,
    request_id: u64,
    position: u64,
    length: u64,
    idle: Duration,
) -> Option<Result<bool, ProtocolError>> {
    let client = sender.as_ref()?;
    let ring = std::sync::Arc::clone(worker.ring.as_ref()?);
    // Chunks already queued for hyper go first: it only lends a connection
    // whose body has nothing to give.
    let socket = tokio::select! {
        socket = link.request() => socket?,
        () = client.closed() => return None,
    };
    let (pipe, announced) = {
        let buffered = worker.stdout.buffer().to_vec();
        if !stream_ring::only_announcements(&buffered, request_id) {
            return None;
        }
        let WorkerOutput::Split(output) = worker.stdout.get_mut() else {
            return None;
        };
        let (pipe, mut inner) = output.lane_begin()?;
        let mut announced = buffered;
        let count = announced.len();
        announced.append(&mut inner);
        tokio::io::AsyncBufRead::consume(Pin::new(&mut worker.stdout), count);
        (pipe, announced)
    };
    let shared = std::sync::Arc::clone(link);
    let done = tokio::task::spawn_blocking(move || {
        stream_ring::run_lane(
            pipe, announced, socket, &ring, &shared, request_id, position, length,
        )
    })
    .await
    .expect("the lane does not panic");
    let WorkerOutput::Split(output) = worker.stdout.get_mut() else {
        unreachable!("checked above");
    };
    output.lane_end(&done.rest);
    match done.end {
        stream_ring::LaneEnd::Ended => Some(Ok(true)),
        stream_ring::LaneEnd::Idle => Some(Ok(false)),
        stream_ring::LaneEnd::Invalid(error) => Some(Err(error)),
        stream_ring::LaneEnd::ClientGone => {
            *sender = None;
            Some(Ok(false))
        }
        stream_ring::LaneEnd::Slow(mut chunk) => {
            let size = chunk.data_len() as u64;
            tokio::select! {
                written = chunk.finish(done.socket, idle) => match written {
                    Ok(_) => link.wrote(size),
                    Err(_) => *sender = None,
                },
                () = client.closed() => *sender = None,
            }
            Some(Ok(false))
        }
    }
}

/// Passes one chunk of a streamed response to its client, waiting while the
/// client reads up to `idle`. A client gone, or one that read nothing for
/// that long, is let go: dropping the sender ends its body as an error.
async fn deliver(sender: &mut Option<WorkerStreamSender>, chunk: bytes::Bytes, idle: Duration) {
    let Some(current) = sender else {
        return;
    };
    if !matches!(
        tokio::time::timeout(idle, current.send(Ok(chunk))).await,
        Ok(Ok(()))
    ) {
        *sender = None;
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, sync::Arc};

    use super::*;

    /// The repository PHP runtime, vendored per platform like benches/php_ipc.rs.
    #[cfg(windows)]
    const PHP_RELATIVE_PATH: &str = "php/8.5/php.exe";
    #[cfg(not(windows))]
    const PHP_RELATIVE_PATH: &str = "php/8.5/php";

    #[test]
    fn php_adapters_drop_every_header_the_server_refuses() {
        for (file, source) in [
            (
                "adapter_support.php",
                include_str!("../fixtures/php-worker/adapter_support.php"),
            ),
            (
                "laravel_fresh_worker.php",
                include_str!("../fixtures/php-worker/laravel_fresh_worker.php"),
            ),
        ] {
            let list = source
                .split_once("FORBIDDEN_RESPONSE_HEADERS = [")
                .and_then(|(_, rest)| rest.split_once("];"))
                .expect("the adapter declares its list")
                .0;
            let dropped: Vec<&str> = list.split('\'').skip(1).step_by(2).collect();
            assert_eq!(dropped, RESERVED_RESPONSE_HEADERS, "{file}");
        }
    }

    #[test]
    fn unsupported_transfer_coding_and_proxy_headers_are_blocked() {
        let mut single_chunked = hyper::HeaderMap::new();
        single_chunked.insert(
            hyper::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        assert!(!unsupported_transfer_coding(&single_chunked));

        let mut gzip_chunked = hyper::HeaderMap::new();
        gzip_chunked.insert(
            hyper::header::TRANSFER_ENCODING,
            HeaderValue::from_static("gzip, chunked"),
        );
        assert!(unsupported_transfer_coding(&gzip_chunked));

        let mut repeated_chunked = hyper::HeaderMap::new();
        repeated_chunked.append(
            hyper::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        repeated_chunked.append(
            hyper::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        assert!(unsupported_transfer_coding(&repeated_chunked));

        let refused = body_admission_response(HttpRequestError::UnsupportedTransferEncoding);
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            refused
                .headers()
                .get(hyper::header::CONNECTION)
                .and_then(|value| value.to_str().ok()),
            Some("close")
        );

        assert!(reserved_response_header(&HeaderName::from_static(
            "proxy-connection"
        )));

        let request = Request::builder()
            .uri("/hello")
            .header("host", "localhost")
            .header("proxy", "http://203.0.113.9")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let conn = ConnectionInfo::new(
            crate::transport::TransportInfo::new(
                "127.0.0.1:8080".parse().unwrap(),
                "127.0.0.1:40000".parse().unwrap(),
            ),
            crate::transport::Scheme::Http,
        );
        let worker_request =
            build_worker_request(parts, WorkerHttpVersion::Http11, conn, Vec::new());
        assert!(worker_request.headers.get("proxy").is_none());
    }

    fn worker_config(script: &str) -> PhpWorkerConfig {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        PhpWorkerConfig {
            executable: root.join(PHP_RELATIVE_PATH),
            script: root.join("fixtures/php-worker").join(script),
            ..Default::default()
        }
    }

    #[test]
    fn workers_never_inherit_the_systemd_notification_socket() {
        let mut config = worker_config("worker.php");
        // Even a pool that names the variables cannot pass them on.
        config
            .env
            .insert("NOTIFY_SOCKET".to_owned(), "/run/systemd/notify".to_owned());
        let command = worker_command(&config);
        let envs: Vec<_> = command.as_std().get_envs().collect();
        for name in crate::sd_notify::ENVIRONMENT
            .iter()
            .chain(&crate::listen_fds::ENVIRONMENT)
        {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(name), None)),
                "{name} must be removed from the worker environment"
            );
        }
    }

    fn fixture(script: &str) -> PhpWorkerConfig {
        let config = worker_config(script);
        assert!(
            config.executable.is_file(),
            "PHP-dependent test requires repository {PHP_RELATIVE_PATH}"
        );
        config
    }

    fn pool(script: &str, workers: usize, queue_capacity: usize) -> Arc<PhpWorkerPool> {
        pool_with(fixture(script), workers, queue_capacity)
    }

    /// A pool whose workers are never started. Dispatcher tests drive its job
    /// channels directly, so they must not require a PHP runtime to exist.
    fn unstarted_pool(workers: usize, queue_capacity: usize) -> Arc<PhpWorkerPool> {
        pool_with(worker_config("worker.php"), workers, queue_capacity)
    }

    fn pool_with(
        worker: PhpWorkerConfig,
        workers: usize,
        queue_capacity: usize,
    ) -> Arc<PhpWorkerPool> {
        Arc::new(PhpWorkerPool::new(PhpWorkerPoolConfig {
            worker,
            workers,
            queue_capacity,
            label: Arc::from("test"),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            max_requests: None,
            max_worker_age: None,
            max_worker_memory: None,
            max_idle_time: None,
            slow_request: None,
            body_budget: BodyBudget::disabled(),
        }))
    }

    fn admitted(request: WorkerRequest) -> AdmittedRequest {
        AdmittedRequest {
            request,
            body: BodyReservation::none(),
        }
    }

    fn request(method: &str, path: &str, query: &str, body: Vec<u8>) -> WorkerRequest {
        let uri = if query.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{query}")
        };
        let mut headers = hyper::HeaderMap::new();
        headers.append("x-repeat", HeaderValue::from_static("one"));
        headers.append("x-repeat", HeaderValue::from_static("two"));
        WorkerRequest {
            http_version: WorkerHttpVersion::Http11,
            scheme: crate::transport::Scheme::Http,
            peer_addr: "127.0.0.2:43210".parse().unwrap(),
            local_addr: "127.0.0.1:8080".parse().unwrap(),
            method: method.parse().unwrap(),
            target: uri.parse().unwrap(),
            headers,
            body,
        }
    }

    #[tokio::test]
    async fn only_a_provably_unstarted_job_is_queued_again_and_only_once() {
        let pool = unstarted_pool(1, 1);
        let (jobs_tx, mut jobs_rx) = mpsc::channel(1);
        pool.shared.jobs_tx.set(jobs_tx).unwrap();

        let job = |redispatches: u8| {
            let (response_tx, response_rx) = oneshot::channel();
            (
                PhpJob {
                    request: request("GET", "/hello", "", Vec::new()),
                    _body: BodyReservation::none(),
                    response_tx,
                    redispatches,
                    taken: None,
                    may_move: false,
                },
                response_rx,
            )
        };
        let started = PhpWorkerError::Request("timeout".to_owned());
        let not_started = PhpWorkerError::NotStarted("process exited".to_owned());

        // A failure that may have started execution is never queued again, no
        // matter how many attempts are left.
        let (candidate, _keep_alive) = job(0);
        assert!(redispatch_not_started(&pool.shared, &started, candidate).is_some());

        // A provably unstarted job goes back to the queue, carrying its spent
        // attempt with it.
        let (candidate, _keep_alive) = job(0);
        assert!(redispatch_not_started(&pool.shared, &not_started, candidate).is_none());
        let queued = jobs_rx.try_recv().expect("the job must be queued again");
        assert_eq!(queued.redispatches, 1);

        // The second unstarted failure for the same job is where it stops.
        let (candidate, _keep_alive) = job(1);
        assert!(redispatch_not_started(&pool.shared, &not_started, candidate).is_some());

        // A full queue is refused rather than dropped, so the caller still
        // answers the client.
        let (filler, _filler_alive) = job(0);
        assert!(redispatch_not_started(&pool.shared, &not_started, filler).is_none());
        let (candidate, _keep_alive) = job(0);
        assert!(redispatch_not_started(&pool.shared, &not_started, candidate).is_some());

        // A client that has already disconnected is dropped, not queued.
        let (candidate, response_rx) = job(0);
        drop(response_rx);
        assert!(redispatch_not_started(&pool.shared, &not_started, candidate).is_none());
    }

    #[tokio::test]
    async fn dispatcher_abort_releases_pending_and_future_callers() {
        let pool = unstarted_pool(1, 8);
        let (jobs_tx, jobs_rx) = mpsc::channel(8);
        let (_idle_tx, idle_rx) = mpsc::channel(1);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        pool.shared.jobs_tx.set(jobs_tx.clone()).unwrap();
        pool.shared.accepting.store(true, Ordering::Release);

        let (response_tx, response_rx) = oneshot::channel();
        jobs_tx
            .send(PhpJob {
                request: request("GET", "/hello", "", Vec::new()),
                _body: BodyReservation::none(),
                response_tx,
                redispatches: 0,
                taken: None,
                may_move: false,
            })
            .await
            .unwrap();

        let dispatcher = tokio::spawn(dispatcher_task(
            jobs_rx,
            idle_rx,
            shutdown_rx,
            Arc::clone(&pool.shared),
        ));
        timeout(Duration::from_secs(1), async {
            while jobs_tx.capacity() != 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dispatcher should take ownership of the pending job");

        dispatcher.abort();
        assert!(dispatcher.await.unwrap_err().is_cancelled());
        let result = timeout(Duration::from_secs(1), response_rx)
            .await
            .expect("pending caller must not hang");
        assert!(result.is_err());
        assert!(!pool.shared.accepting.load(Ordering::Acquire));
        assert!(matches!(
            pool.execute(admitted(request("GET", "/hello", "", Vec::new())))
                .await,
            Err(PoolExecuteError::Unavailable)
        ));
    }

    #[test]
    fn worker_config_debug_hides_environment_values() {
        let config = PhpWorkerConfig {
            executable: PathBuf::from("php.exe"),
            script: PathBuf::from("worker.php"),
            env: BTreeMap::from([
                ("HAMSTER_LARAVEL_PATH".to_owned(), "/srv/app".to_owned()),
                ("DB_PASSWORD".to_owned(), "hunter2".to_owned()),
            ]),
            respond_before_cleanup: false,
            max_response_size: DEFAULT_MAX_RESPONSE_SIZE,
            max_request_body: MAX_REQUEST_BODY,
            prefork: false,
            memory_limit: None,
            opcache: PoolOpcache::default(),
        };

        let rendered = format!("{config:?}");
        assert!(
            rendered.contains("DB_PASSWORD"),
            "names must stay visible: {rendered}"
        );
        assert!(
            !rendered.contains("hunter2") && !rendered.contains("/srv/app"),
            "values must not appear in Debug output: {rendered}"
        );
    }

    #[tokio::test]
    async fn stale_generation_channel_cannot_receive_a_job() {
        let pool = Arc::new(PhpWorkerPool::new(PhpWorkerPoolConfig {
            worker: PhpWorkerConfig {
                executable: PathBuf::from("unused-php"),
                script: PathBuf::from("unused-worker.php"),
                ..Default::default()
            },
            workers: 1,
            queue_capacity: 8,
            label: Arc::from("test"),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            max_requests: None,
            max_worker_age: None,
            max_worker_memory: None,
            max_idle_time: None,
            slow_request: None,
            body_budget: BodyBudget::disabled(),
        }));
        let (jobs_tx, jobs_rx) = mpsc::channel(1);
        let (idle_tx, idle_rx) = mpsc::channel(2);
        let (worker_tx, worker_rx) = mpsc::channel(1);
        drop(worker_rx);
        idle_tx
            .send(IdleWorker {
                slot: 0,
                generation: 1,
                mailbox: worker_tx,
                cleaning: Arc::default(),
            })
            .await
            .unwrap();
        drop(idle_tx);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (response_tx, response_rx) = oneshot::channel();
        jobs_tx
            .send(PhpJob {
                request: request("GET", "/hello", "", Vec::new()),
                _body: BodyReservation::none(),
                response_tx,
                redispatches: 0,
                taken: None,
                may_move: false,
            })
            .await
            .unwrap();
        drop(jobs_tx);

        dispatcher_task(jobs_rx, idle_rx, shutdown_rx, Arc::clone(&pool.shared)).await;
        assert!(matches!(
            response_rx.await.unwrap(),
            Err(PoolJobError::Unavailable)
        ));
    }

    fn idle_worker(slot: usize) -> (IdleWorker, mpsc::Receiver<WorkerCommand>) {
        let (mailbox, worker_rx) = mpsc::channel(1);
        let idle = IdleWorker {
            slot,
            generation: 1,
            mailbox,
            cleaning: Arc::default(),
        };
        (idle, worker_rx)
    }

    fn hello_job() -> (
        PhpJob,
        oneshot::Receiver<Result<WorkerResponse, PoolJobError>>,
    ) {
        let (response_tx, response_rx) = oneshot::channel();
        let job = PhpJob {
            request: request("GET", "/hello", "", Vec::new()),
            _body: BodyReservation::none(),
            response_tx,
            redispatches: 0,
            taken: None,
            may_move: false,
        };
        (job, response_rx)
    }

    #[tokio::test]
    async fn a_request_takes_an_idle_worker_itself_only_when_nothing_is_queued() {
        let pool = PhpWorkerPool::new(PhpWorkerPoolConfig {
            worker: PhpWorkerConfig {
                executable: PathBuf::from("unused-php"),
                script: PathBuf::from("unused-worker.php"),
                ..Default::default()
            },
            workers: 2,
            queue_capacity: 4,
            label: Arc::from("test"),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            max_requests: None,
            max_worker_age: None,
            max_worker_memory: None,
            max_idle_time: None,
            slow_request: None,
            body_budget: BodyBudget::disabled(),
        });
        let shared = &pool.shared;
        let (idle_tx, mut idle_rx) = mpsc::channel(4);
        let (first, mut first_rx) = idle_worker(0);
        shared.publish_idle(&idle_tx, first).unwrap();

        // Nothing queued: the job goes straight to the idle generation.
        let (job, _response) = hello_job();
        assert!(shared.dispatch_direct(job).is_none());
        assert!(matches!(first_rx.try_recv(), Ok(WorkerCommand::Job(_))));
        assert!(shared.idle_stash().workers.is_empty());

        // A job is waiting for the dispatcher: a new one queues behind it.
        let (second, mut second_rx) = idle_worker(1);
        shared.publish_idle(&idle_tx, second).unwrap();
        shared.queued.store(1, Ordering::SeqCst);
        let (job, _response) = hello_job();
        assert!(shared.dispatch_direct(job).is_some());
        assert!(second_rx.try_recv().is_err());
        assert_eq!(shared.idle_stash().workers.len(), 1);

        // The dispatcher holds a job and found nothing idle: the next
        // capability goes to it, not to the stash.
        shared.idle_stash().workers.clear();
        shared.idle_stash().dispatcher_waiting = true;
        let (third, _third_rx) = idle_worker(1);
        shared.publish_idle(&idle_tx, third).unwrap();
        assert!(shared.idle_stash().workers.is_empty());
        assert!(!shared.idle_stash().dispatcher_waiting);
        assert_eq!(idle_rx.try_recv().unwrap().slot, 1);

        // A closed dispatcher ends the generation that tries to publish.
        drop(idle_rx);
        let (fourth, _fourth_rx) = idle_worker(0);
        assert!(shared.publish_idle(&idle_tx, fourth).is_err());

        // The count never wraps below zero.
        shared.queued.store(0, Ordering::SeqCst);
        shared.dequeued();
        assert_eq!(shared.queued.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dispatcher_drains_idle_capabilities_without_a_pending_job() {
        let pool = Arc::new(PhpWorkerPool::new(PhpWorkerPoolConfig {
            worker: PhpWorkerConfig {
                executable: PathBuf::from("unused-php"),
                script: PathBuf::from("unused-worker.php"),
                ..Default::default()
            },
            workers: 1,
            queue_capacity: 8,
            label: Arc::from("test"),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            max_requests: None,
            max_worker_age: None,
            max_worker_memory: None,
            max_idle_time: None,
            slow_request: None,
            body_budget: BodyBudget::disabled(),
        }));
        let (jobs_tx, jobs_rx) = mpsc::channel(8);
        // The production capacity for a single-slot pool.
        let (idle_tx, idle_rx) = mpsc::channel(2);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let dispatcher = tokio::spawn(dispatcher_task(
            jobs_rx,
            idle_rx,
            shutdown_rx,
            Arc::clone(&pool.shared),
        ));

        // Recycled generations publish and stop while no job is pending. The
        // third publish blocked forever before the dispatcher drained idle
        // capabilities continuously, which stalled max_worker_age recycling.
        for generation in 1..=5 {
            let (worker_tx, worker_rx) = mpsc::channel(1);
            drop(worker_rx);
            timeout(
                Duration::from_secs(5),
                idle_tx.send(IdleWorker {
                    slot: 0,
                    generation,
                    mailbox: worker_tx,
                    cleaning: Arc::default(),
                }),
            )
            .await
            .expect("publishing an idle capability must not block on an idle pool")
            .expect("dispatcher must still own the idle receiver");
        }

        let (worker_tx, mut worker_rx) = mpsc::channel(1);
        idle_tx
            .send(IdleWorker {
                slot: 0,
                generation: 6,
                mailbox: worker_tx,
                cleaning: Arc::default(),
            })
            .await
            .unwrap();
        let (response_tx, _response_rx) = oneshot::channel();
        jobs_tx
            .send(PhpJob {
                request: request("GET", "/hello", "", Vec::new()),
                _body: BodyReservation::none(),
                response_tx,
                redispatches: 0,
                taken: None,
                may_move: false,
            })
            .await
            .unwrap();

        let command = timeout(Duration::from_secs(5), worker_rx.recv())
            .await
            .expect("the live generation must receive the job");
        assert!(matches!(command, Some(WorkerCommand::Job(_))));

        drop(jobs_tx);
        drop(idle_tx);
        timeout(Duration::from_secs(5), dispatcher)
            .await
            .expect("dispatcher must converge")
            .unwrap();
    }

    #[test]
    fn repeated_crashes_apply_backoff() {
        let expected = [0, 100, 200, 400, 800, 1_600, 3_200, 5_000, 5_000, 5_000];
        for (failures, milliseconds) in (1..=MAX_CONSECUTIVE_FAILURES).zip(expected) {
            assert_eq!(backoff_delay(failures), Duration::from_millis(milliseconds));
        }
    }

    #[test]
    fn no_respawn_storm() {
        assert_eq!(MAX_CONSECUTIVE_FAILURES, 10);
        assert_eq!(backoff_delay(1), Duration::ZERO);
        assert!(
            (2..=MAX_CONSECUTIVE_FAILURES)
                .map(backoff_delay)
                .all(|delay| delay >= Duration::from_millis(100))
        );
        assert_eq!(backoff_delay(usize::MAX), Duration::from_secs(5));
        assert_eq!(
            replacement_delay(MAX_CONSECUTIVE_FAILURES),
            Duration::from_secs(5)
        );
    }

    /// Builds a capability whose generation is already gone: dropping the
    /// receiver is exactly what a finished `run_worker_generation` does.
    fn stale_capability(slot: usize, generation: u64) -> IdleWorker {
        let (mailbox, receiver) = mpsc::channel(1);
        drop(receiver);
        IdleWorker {
            slot,
            generation,
            mailbox,
            cleaning: Arc::default(),
        }
    }

    #[test]
    fn take_idle_prefers_the_newest_finished_capability() {
        let mut receivers = Vec::new();
        let mut live = |slot: usize, cleaning: u8| {
            let (mailbox, receiver) = mpsc::channel(1);
            receivers.push(receiver);
            IdleWorker {
                slot,
                generation: 1,
                mailbox,
                cleaning: Arc::new(CleanupState(AtomicU8::new(cleaning))),
            }
        };
        let capabilities = [
            live(0, CleanupState::NONE),
            live(1, CleanupState::NONE),
            live(2, CleanupState::RUNNING),
        ];
        let mut stash = VecDeque::from(capabilities);
        // Slot 2 is newest but still cleaning; slot 1 is the newest finished.
        let mut take = || take_idle(&mut stash).map(|(idle, may_move)| (idle.slot, may_move));
        assert_eq!(take(), Some((1, false)));
        assert_eq!(take(), Some((0, false)));
        // Only a cleaning generation is left: it still gets the job, which
        // waits in its mailbox until the cleanup is done.
        assert_eq!(take(), Some((2, false)));
        assert_eq!(take(), None);
    }

    #[test]
    fn take_idle_prefers_the_worker_that_is_about_to_finish_its_cleanup() {
        let mut receivers = Vec::new();
        let mut live = |slot: usize, cleaning: u8| {
            let (mailbox, receiver) = mpsc::channel(1);
            receivers.push(receiver);
            IdleWorker {
                slot,
                generation: 1,
                mailbox,
                cleaning: Arc::new(CleanupState(AtomicU8::new(cleaning))),
            }
        };
        let mut stash = VecDeque::from([
            live(0, CleanupState::NONE),
            live(1, CleanupState::BRIEF),
            live(2, CleanupState::BRIEF),
        ]);
        // The newest, whose job may still go to slot 0, which is free.
        let (idle, may_move) = take_idle(&mut stash).unwrap();
        assert_eq!((idle.slot, may_move), (2, true));
        // A job that moves takes the finished generation, never one that
        // cleans up, however briefly.
        assert_eq!(take_finished(&mut stash).unwrap().slot, 0);
        assert!(take_finished(&mut stash).is_none());
        // With no finished generation there is nowhere to move to.
        let (idle, may_move) = take_idle(&mut stash).unwrap();
        assert_eq!((idle.slot, may_move), (1, false));
    }

    #[tokio::test]
    async fn take_idle_discards_stale_capabilities_and_dispatches_once() {
        // Several dead generations queued ahead of one live generation is the
        // shape produced by a burst of replacements: the dispatcher stashes
        // capabilities faster than it consumes them.
        let mut stash = VecDeque::new();
        stash.push_back(stale_capability(0, 1));
        stash.push_back(stale_capability(0, 2));
        stash.push_back(stale_capability(1, 4));
        let (live_mailbox, mut live_rx) = mpsc::channel(1);
        stash.push_back(IdleWorker {
            slot: 2,
            generation: 7,
            mailbox: live_mailbox,
            cleaning: Arc::default(),
        });

        let (taken, may_move) = take_idle(&mut stash).expect("the live capability must survive");
        assert!(!may_move);
        assert_eq!(taken.slot, 2);
        assert_eq!(taken.generation, 7);
        assert!(
            stash.is_empty(),
            "every stale capability ahead of the live one must be discarded"
        );

        // The job reaches the live generation, and reaches it exactly once.
        // Redispatch here is only ever legal because a closed mailbox proves
        // that generation never received the job, so no possibly-started
        // transaction can be replayed.
        let (response_tx, _response_rx) = oneshot::channel();
        taken
            .mailbox
            .try_send(WorkerCommand::Job(PhpJob {
                _body: BodyReservation::none(),
                request: request("GET", "/", "", Vec::new()),
                response_tx,
                redispatches: 0,
                taken: None,
                may_move: false,
            }))
            .expect("the live mailbox must accept the job");
        let WorkerCommand::Job(delivered) = live_rx.recv().await.expect("job must be delivered");
        assert_eq!(delivered.request.target.path(), "/");
        assert!(
            live_rx.try_recv().is_err(),
            "the job must not be delivered more than once"
        );
    }

    #[test]
    fn take_idle_reports_empty_when_every_capability_is_stale() {
        let mut stash = VecDeque::new();
        stash.push_back(stale_capability(0, 1));
        stash.push_back(stale_capability(1, 1));
        assert!(take_idle(&mut stash).is_none());
        assert!(stash.is_empty());
    }

    #[test]
    fn stash_idle_stays_within_its_bound() {
        // One live capability per slot plus the freshly published one is the
        // documented ceiling; stale entries must not accumulate past it.
        let workers = 2;
        let mut stash = VecDeque::new();
        for generation in 1..=32 {
            stash_idle(&mut stash, stale_capability(0, generation), workers);
            assert!(
                stash.len() <= workers + 1,
                "stash grew to {} for {workers} workers",
                stash.len()
            );
        }
    }

    #[test]
    fn prolonged_failure_enters_bounded_cooldown() {
        // Past the ladder the delay keeps growing to a ceiling and stays
        // there. A slot is never permanently retired, so recovery after a
        // transient host problem needs no operator action.
        let expected = [30, 60, 120, 240, 300, 300, 300];
        for (index, seconds) in expected.into_iter().enumerate() {
            let failures = MAX_CONSECUTIVE_FAILURES + 1 + index;
            assert_eq!(
                replacement_delay(failures),
                Duration::from_secs(seconds),
                "failure {failures}"
            );
        }
        // Saturating shift: an unbounded failure count stays at the ceiling
        // rather than overflowing or wrapping back to a tight loop.
        assert_eq!(replacement_delay(usize::MAX), COOLDOWN_MAX);
        assert_eq!(replacement_delay(10_000), COOLDOWN_MAX);
    }

    #[test]
    fn respawn_rate_is_bounded_independently_of_load() {
        // The only inputs to the delay are the slot's own failure count and
        // fixed constants. Nothing here can be influenced by HTTP throughput,
        // concurrency, or how many requests failed, which is what keeps a
        // permanently broken slot from becoming a spawn storm.
        let ceiling = replacement_delay(usize::MAX);
        assert_eq!(ceiling, COOLDOWN_MAX);
        let spawns_per_hour = 3_600 / ceiling.as_secs();
        assert!(
            spawns_per_hour <= 12,
            "a permanently failing slot must not exceed 12 spawns per hour, got {spawns_per_hour}"
        );
        // The fast ladder is only reachable while the failure count is low.
        assert!(replacement_delay(MAX_CONSECUTIVE_FAILURES + 1) >= COOLDOWN_BASE);
    }

    #[test]
    fn stability_period_outlasts_a_single_request_budget() {
        // A generation counts as stable only after staying READY for longer
        // than its own worst-case single request, with margin. Keeping this
        // time based is what decouples respawn rate from throughput.
        // The outage notice must not fire for an ordinary replacement. The
        // worst bootstrap-to-READY this repository has measured is 403 ms for
        // a real Laravel application (`doc/BENCHMARKS.md`); the fixture is
        // ~38 ms. Anything at or below that would make routine churn look like
        // an outage.
        assert!(
            POOL_OUTAGE_NOTICE_AFTER >= Duration::from_millis(806),
            "the outage threshold must clear the worst measured bootstrap twice over"
        );
        assert!(STABILITY_RESET_PERIOD > DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(STABILITY_RESET_PERIOD, DEFAULT_REQUEST_TIMEOUT * 3);
        let worst_case_spawns_per_minute = 60 / STABILITY_RESET_PERIOD.as_secs();
        assert!(
            worst_case_spawns_per_minute <= 4,
            "a slot that fails just above the stability threshold must stay bounded"
        );
    }

    #[test]
    fn rejects_invalid_status_and_headers_from_worker() {
        let invalid_status = WorkerResponse {
            request_id: 1,
            status: 99,
            headers: Vec::new(),
            body: bytes::Bytes::new(),
            stream: None,
        };
        assert!(http_response(invalid_status).is_err());
        let invalid_header = WorkerResponse {
            request_id: 1,
            status: 200,
            headers: vec![(
                bytes::Bytes::from_static(b"bad header"),
                bytes::Bytes::from_static(b"value"),
            )],
            body: bytes::Bytes::new(),
            stream: None,
        };
        assert!(http_response(invalid_header).is_err());
        let reserved = WorkerResponse {
            request_id: 1,
            status: 200,
            headers: vec![(
                bytes::Bytes::from_static(b"content-length"),
                bytes::Bytes::from_static(b"7"),
            )],
            body: bytes::Bytes::new(),
            stream: None,
        };
        assert!(http_response(reserved).is_err());
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn persistent_worker_preserves_request_data_and_binary_payloads() {
        let mut worker = PhpWorker::new(fixture("worker.php"));
        let started = worker.start().await.unwrap();
        assert_eq!(worker.pid(), Some(started.pid));

        let empty = worker
            .execute(&request("GET", "/state", "", Vec::new()))
            .await
            .unwrap();
        let state = String::from_utf8(empty.body.to_vec()).unwrap();
        assert!(state.contains(&format!("\"pid\":{}", started.pid)));
        assert!(state.contains("\"bootstrap\":1"));
        assert!(state.contains("\"request\":1"));

        let inspected = worker
            .execute(&request(
                "POST",
                "/inspect",
                "name=hamster&mode=worker",
                b"request body".to_vec(),
            ))
            .await
            .unwrap();
        let inspected = String::from_utf8(inspected.body.to_vec()).unwrap();
        assert!(inspected.contains("\"method\":\"POST\""));
        assert!(inspected.contains("\"uri\":\"/inspect?name=hamster&mode=worker\""));
        assert!(inspected.contains("\"query\":\"name=hamster&mode=worker\""));
        assert!(inspected.contains("[\"x-repeat\",\"one\"]"));
        assert!(inspected.contains("[\"x-repeat\",\"two\"]"));
        assert!(inspected.contains("\"body\":\"request body\""));

        let binary = vec![0, 10, 13, 128, 255];
        let echoed = worker
            .execute(&request("POST", "/echo", "", binary.clone()))
            .await
            .unwrap();
        assert_eq!(echoed.status, 201);
        assert_eq!(echoed.body, binary);
        assert_eq!(
            echoed
                .headers
                .iter()
                .filter(|(name, _)| name == &b"x-repeat"[..])
                .count(),
            2
        );

        let large = vec![b'x'; 256 * 1024];
        let echoed = worker
            .execute(&request("POST", "/large", "", large.clone()))
            .await
            .unwrap();
        assert_eq!(echoed.body, large);
        worker.shutdown().await.unwrap();
        assert_eq!(worker.state(), WorkerState::Stopped);
        assert_eq!(worker.pid(), None);
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php"]
    async fn only_the_option_tells_a_worker_it_may_respond_before_cleanup() {
        // The variable in php.env (which configuration also refuses) or in
        // Hamster's own environment must not reach the child by itself.
        let mut config = fixture("worker.php");
        config
            .env
            .insert(RESPOND_BEFORE_CLEANUP_ENV.to_owned(), "1".to_owned());
        let mut worker = PhpWorker::new(config.clone());
        worker.start().await.unwrap();
        let mode = worker
            .execute(&request("GET", "/early-mode", "", Vec::new()))
            .await
            .unwrap();
        assert_eq!(mode.body, &b"unset"[..]);
        worker.shutdown().await.unwrap();

        config.respond_before_cleanup = true;
        let mut worker = PhpWorker::new(config);
        worker.start().await.unwrap();
        let mode = worker
            .execute(&request("GET", "/early-mode", "", Vec::new()))
            .await
            .unwrap();
        assert_eq!(mode.body, &b"set"[..]);
        // execute() waits for CLEANUP_DONE, so the worker is ready after it.
        let early = worker
            .execute(&request("GET", "/early", "ms=10", Vec::new()))
            .await
            .unwrap();
        assert_eq!(early.body, &b"early"[..]);
        assert_eq!(worker.state(), WorkerState::Ready);
        worker.shutdown().await.unwrap();
    }

    /// The worker that has just answered is preferred while it cleans up, but
    /// a cleanup that turns out long must not keep a request waiting while
    /// another worker is free.
    #[tokio::test]
    #[ignore = "requires repository php/8.5/php"]
    async fn a_long_cleanup_gives_its_waiting_job_to_a_free_worker() {
        let mut config = fixture("worker.php");
        config.respond_before_cleanup = true;
        let pool = pool_with(config, 2, 8);
        pool.start().await.unwrap();
        let send = |path: &'static str, query: &'static str| {
            pool.execute(admitted(request("GET", path, query, Vec::new())))
        };
        for query in ["ms=600", "ms=0", "ms=600"] {
            let early = send("/early", query).await.unwrap();
            assert_eq!(early.body, &b"early"[..]);
            let asked = Instant::now();
            let hello = send("/hello", "").await.unwrap();
            assert_eq!(hello.body, &b"Hello from PHP"[..]);
            assert!(
                asked.elapsed() < Duration::from_millis(300),
                "{query}: waited {:?} behind another request's cleanup",
                asked.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        // Both workers are whole: each still serves, at the same time.
        let (first, second) = tokio::join!(send("/early", "ms=300"), send("/early", "ms=300"));
        assert!(first.is_ok() && second.is_ok());
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.total_respawns, 0);
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn one_worker_pool_serializes_without_protocol_corruption() {
        let pool = pool("worker.php", 1, 32);
        pool.start().await.unwrap();
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let pool = Arc::clone(&pool);
            tasks.push(tokio::spawn(async move {
                pool.execute(admitted(request("GET", "/hello", "", Vec::new())))
                    .await
            }));
        }
        for task in tasks {
            let response = task.await.unwrap().unwrap();
            assert_eq!(response.body, &b"Hello from PHP"[..]);
        }
        let state = pool
            .execute(admitted(request("GET", "/state", "", Vec::new())))
            .await
            .unwrap();
        assert!(
            String::from_utf8(state.body.to_vec())
                .unwrap()
                .contains("\"request\":17")
        );
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn startup_failures_are_detected_before_ready() {
        for script in ["exit_before_ready.php", "malformed_ready.php"] {
            let mut worker = PhpWorker::with_timeouts(
                fixture(script),
                WorkerTimeouts {
                    startup: Duration::from_millis(500),
                    ..WorkerTimeouts::default()
                },
            );
            assert!(matches!(
                worker.start().await,
                Err(PhpWorkerError::Startup(_))
            ));
            assert_eq!(worker.state(), WorkerState::Unavailable);
        }

        let mut worker = PhpWorker::with_timeouts(
            fixture("slow_ready.php"),
            WorkerTimeouts {
                startup: Duration::from_millis(50),
                ..WorkerTimeouts::default()
            },
        );
        let error = worker.start().await.unwrap_err();
        assert!(error.to_string().contains("READY timeout"));
        assert_eq!(worker.state(), WorkerState::Unavailable);
    }

    /// Failure history is forgiven once a slot has gone a full stability
    /// period without a counted failure, even when every generation in that
    /// time was replaced early by a recycle or an execution timeout. Before,
    /// the period was measured per generation, so with `max_requests` under
    /// load such a slot was never forgiven and a rare crash climbed to the
    /// cooldown: a ten-minute soak with four workers ended with no live worker
    /// and the next one scheduled two minutes later.
    #[test]
    fn failure_history_is_forgiven_across_generations_replaced_without_failing() {
        // Only the pool's bookkeeping runs; no worker is started, so the test
        // needs no PHP and is not ignored.
        let pool = PhpWorkerPool::with_worker_configs(vec![worker_config("worker.php")], 8);
        let shared = &pool.shared;
        let failures = || shared.slots[0].read().unwrap().consecutive_failures;
        let long_ago = Instant::now()
            .checked_sub(STABILITY_RESET_PERIOD + Duration::from_secs(1))
            .expect("instant in the past");

        shared.mark_ready(0, 1, 100, WorkerSpawnReason::Initial, long_ago);
        shared.increment_failure(0);
        shared.increment_failure(0);
        // The replacement after the last failure reached READY a stability
        // period ago; every generation since lived a moment and was recycled.
        shared.mark_ready(0, 2, 101, WorkerSpawnReason::Respawn, long_ago);
        for generation in 3..8 {
            shared.mark_ready(
                0,
                generation,
                100 + u32::try_from(generation).unwrap(),
                WorkerSpawnReason::MaxRequests,
                Instant::now(),
            );
            shared.record_success(0, generation);
        }
        assert_eq!(failures(), 0, "a failure-free period forgives the slot");

        // A counted failure starts the period again: a slot that keeps
        // failing within it is not forgiven, which keeps the crash-loop bound.
        shared.increment_failure(0);
        shared.mark_ready(0, 8, 108, WorkerSpawnReason::Respawn, Instant::now());
        shared.record_success(0, 8);
        shared.increment_failure(0);
        shared.mark_ready(0, 9, 109, WorkerSpawnReason::Respawn, Instant::now());
        shared.record_success(0, 9);
        assert_eq!(failures(), 2, "failures inside the period still count");
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn partial_pool_startup_failure_stops_workers_that_reached_ready() {
        let pool = PhpWorkerPool::with_worker_configs(
            vec![fixture("worker.php"), fixture("malformed_ready.php")],
            8,
        );
        let error = pool.start().await.unwrap_err();
        assert!(error.to_string().contains("worker"));
        assert!(pool.pids().is_empty());
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn partial_pool_startup_preserves_cause_and_reports_cleanup_failure() {
        let pool = PhpWorkerPool::with_worker_configs(
            vec![
                fixture("ignores_shutdown.php"),
                fixture("malformed_ready.php"),
            ],
            8,
        );
        let error = pool.start().await.unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("expected READY frame"), "{diagnostic}");
        assert!(
            diagnostic.contains("additional startup cleanup failure"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("worker 0"), "{diagnostic}");
        assert!(
            error.source().is_some(),
            "startup cause must remain chained"
        );
        assert!(pool.pids().is_empty());
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn malformed_truncated_timeout_and_exit_fail_closed() {
        for path in ["/malformed", "/truncated"] {
            let mut worker = PhpWorker::new(fixture("worker.php"));
            worker.start().await.unwrap();
            assert!(
                worker
                    .execute(&request("GET", path, "", Vec::new()))
                    .await
                    .is_err()
            );
            assert_eq!(worker.state(), WorkerState::Unavailable);
            assert!(matches!(
                worker
                    .execute(&request("GET", "/hello", "", Vec::new()))
                    .await,
                Err(PhpWorkerError::Unavailable(_))
            ));
            worker.shutdown().await.unwrap();
        }

        let mut worker = PhpWorker::with_timeouts(
            fixture("worker.php"),
            WorkerTimeouts {
                request: Duration::from_millis(50),
                ..WorkerTimeouts::default()
            },
        );
        worker.start().await.unwrap();
        let error = worker
            .execute(&request("GET", "/delay", "ms=500", Vec::new()))
            .await
            .unwrap_err();
        // The variant, not just the message. This is what routes the failure
        // away from the slot's infrastructure backoff ladder, so a regression
        // that reclassified it would otherwise pass on the message alone.
        assert!(
            matches!(error, PhpWorkerError::ExecutionTimeout(_)),
            "an expired deadline is an application execution timeout: {error}"
        );
        assert!(error.to_string().contains("timeout"));
        assert_eq!(worker.state(), WorkerState::Unavailable);
        worker.shutdown().await.unwrap();

        let mut worker = PhpWorker::with_timeouts(
            fixture("exit_mid_request.php"),
            WorkerTimeouts {
                request: Duration::from_secs(1),
                ..WorkerTimeouts::default()
            },
        );
        worker.start().await.unwrap();
        let error = worker
            .execute(&request("POST", "/large", "", vec![b'x'; MAX_REQUEST_BODY]))
            .await
            .expect_err("a worker exiting after the frame prefix must fail the request");
        assert!(
            matches!(error, PhpWorkerError::Request(_)),
            "a partial frame write is possibly started and must not be retry-safe: {error}"
        );
        assert_eq!(worker.state(), WorkerState::Unavailable);
        worker.shutdown().await.unwrap();

        let mut worker = PhpWorker::new(fixture("worker.php"));
        worker.start().await.unwrap();
        let response = worker
            .execute(&request("GET", "/exit-after-response", "", Vec::new()))
            .await
            .unwrap();
        assert_eq!(response.body, &b"exiting"[..]);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            worker
                .execute(&request("GET", "/hello", "", Vec::new()))
                .await
                .is_err()
        );
        assert_eq!(worker.state(), WorkerState::Unavailable);
        worker.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn shutdown_cleans_up_ready_and_used_workers() {
        for send_request in [false, true] {
            let mut worker = PhpWorker::new(fixture("worker.php"));
            worker.start().await.unwrap();
            if send_request {
                worker
                    .execute(&request("GET", "/hello", "", Vec::new()))
                    .await
                    .unwrap();
            }
            worker.shutdown().await.unwrap();
            assert_eq!(worker.state(), WorkerState::Stopped);
            assert_eq!(worker.pid(), None);
        }

        let mut worker = PhpWorker::new(fixture("worker.php"));
        worker.start().await.unwrap();
        worker
            .execute(&request("GET", "/exit-after-response", "", Vec::new()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        worker.shutdown().await.unwrap();
        assert_eq!(worker.state(), WorkerState::Stopped);
    }

    #[test]
    fn only_a_request_past_the_threshold_is_slow() {
        let slow = SlowRequest::new(
            Duration::from_millis(500),
            &request("GET", "/report", "token=secret", Vec::new()),
        );
        let at = |ms| slow.started + Duration::from_millis(ms);
        assert_eq!(slow.line(at(499), StatusCode::OK, "site/"), None);
        assert_eq!(
            slow.line(at(700), StatusCode::SERVICE_UNAVAILABLE, "site/")
                .unwrap(),
            "slow PHP request: GET /report status=503 total_ms=700 waited_ms=700 pid=none pool=site/"
        );
        *slow.taken.0.lock().unwrap() = Some((at(100), Some(42)));
        assert_eq!(
            slow.line(at(700), StatusCode::OK, "site/").unwrap(),
            "slow PHP request: GET /report status=200 total_ms=700 waited_ms=100 php_ms=600 pid=42 pool=site/"
        );
    }

    /// Two requests for one worker: the second waits for the first, and its
    /// line says so.
    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn a_slow_request_is_split_into_its_wait_and_php() {
        let pool = pool("worker.php", 1, 8);
        let pid = pool.start().await.unwrap()[0].pid;
        let timed = |pool: Arc<PhpWorkerPool>| async move {
            let request = request("GET", "/delay", "ms=200", Vec::new());
            let slow = SlowRequest::new(Duration::from_millis(150), &request);
            let taken = Arc::clone(&slow.taken);
            pool.execute_noting(admitted(request), Some(taken))
                .await
                .unwrap();
            let (at, by) = slow.taken.0.lock().unwrap().unwrap();
            assert_eq!(by, Some(pid));
            (at - slow.started, at.elapsed())
        };
        let first = tokio::spawn(timed(Arc::clone(&pool)));
        tokio::time::sleep(Duration::from_millis(25)).await;
        let second = tokio::spawn(timed(Arc::clone(&pool)));
        let (waited, ran) = first.await.unwrap();
        assert!(waited < Duration::from_millis(100), "{waited:?}");
        assert!(ran >= Duration::from_millis(190), "{ran:?}");
        let (waited, ran) = second.await.unwrap();
        assert!(waited >= Duration::from_millis(100), "{waited:?}");
        assert!(ran >= Duration::from_millis(190), "{ran:?}");
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires repository php/8.5/php.exe"]
    async fn shutdown_waits_for_busy_request_then_stops_worker() {
        let pool = pool("worker.php", 1, 8);
        pool.start().await.unwrap();

        let request_pool = Arc::clone(&pool);
        let request_task = tokio::spawn(async move {
            request_pool
                .execute(admitted(request("GET", "/delay", "ms=200", Vec::new())))
                .await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;

        let shutdown_started = Instant::now();
        pool.shutdown().await.unwrap();
        let response = request_task.await.unwrap().unwrap();
        assert_eq!(response.body, &b"delayed"[..]);
        assert!(shutdown_started.elapsed() >= Duration::from_millis(100));
        assert!(pool.pids().is_empty());
    }

    #[tokio::test]
    #[ignore = "100,000-request PHP correctness soak; requires repository php/8.5/php.exe"]
    async fn one_hundred_thousand_request_pool_soak_preserves_workers_and_state() {
        const REQUESTS: usize = 100_000;
        const CONCURRENCY: usize = 32;
        let pool = pool("worker.php", 4, 128);
        let starts = pool.start().await.unwrap();
        let expected_pids = starts
            .iter()
            .map(|start| start.pid)
            .collect::<std::collections::HashSet<_>>();

        let mut initial = JoinSet::new();
        for _ in 0..4 {
            let pool = Arc::clone(&pool);
            initial.spawn(async move {
                pool.execute(admitted(request(
                    "GET",
                    "/state-delay",
                    "ms=25",
                    Vec::new(),
                )))
                .await
                .unwrap()
            });
        }
        let mut initial_pids = std::collections::HashSet::new();
        while let Some(response) = initial.join_next().await {
            let body = String::from_utf8(response.unwrap().body.to_vec()).unwrap();
            initial_pids.insert(json_field(&body, "pid") as u32);
            assert_eq!(json_field(&body, "bootstrap"), 1);
            assert_eq!(json_field(&body, "request"), 1);
        }
        assert_eq!(initial_pids, expected_pids);

        let mut clients = JoinSet::new();
        for _ in 0..CONCURRENCY {
            let pool = Arc::clone(&pool);
            let count = REQUESTS / CONCURRENCY;
            clients.spawn(async move {
                for _ in 0..count {
                    let response = pool
                        .execute(admitted(request("GET", "/hello", "", Vec::new())))
                        .await
                        .unwrap();
                    assert_eq!(response.body, &b"Hello from PHP"[..]);
                }
            });
        }
        while let Some(client) = clients.join_next().await {
            client.unwrap();
        }

        let mut final_states = JoinSet::new();
        for _ in 0..4 {
            let pool = Arc::clone(&pool);
            final_states.spawn(async move {
                pool.execute(admitted(request(
                    "GET",
                    "/state-delay",
                    "ms=25",
                    Vec::new(),
                )))
                .await
                .unwrap()
            });
        }
        let mut final_pids = std::collections::HashSet::new();
        let mut final_request_sum = 0_u64;
        while let Some(response) = final_states.join_next().await {
            let body = String::from_utf8(response.unwrap().body.to_vec()).unwrap();
            final_pids.insert(json_field(&body, "pid") as u32);
            assert_eq!(json_field(&body, "bootstrap"), 1);
            final_request_sum += json_field(&body, "request");
        }
        assert_eq!(final_pids, expected_pids);
        assert_eq!(final_request_sum, (REQUESTS + 8) as u64);
        pool.shutdown().await.unwrap();
        assert!(pool.pids().is_empty());
    }

    #[test]
    fn declared_large_body_jumps_past_floor_without_preallocating_for_trickles() {
        let limit = 1024 * 1024;
        // Trickle client declaring 1 MiB and sending 1 byte stays at 8 KiB.
        assert_eq!(
            next_body_capacity(0, true, 1, limit, limit),
            BODY_GROWTH_FLOOR
        );
        // Once real data passes 8 KiB, jump straight to the declared 1 MiB.
        assert_eq!(
            next_body_capacity(
                BODY_GROWTH_FLOOR,
                false,
                BODY_GROWTH_FLOOR + 1,
                limit,
                limit
            ),
            limit
        );
        // A single 64 KiB first frame jumps straight to 1 MiB in one allocation.
        assert_eq!(next_body_capacity(0, true, 64 * 1024, limit, limit), limit);
        // A small single-frame body allocates its exact declared size.
        assert_eq!(next_body_capacity(0, true, 200, 200, limit), 200);
        // Chunked (declared == 0) doubles from 8 KiB up to the limit.
        assert_eq!(
            next_body_capacity(0, true, 100, 0, limit),
            BODY_GROWTH_FLOOR
        );
        assert_eq!(
            next_body_capacity(BODY_GROWTH_FLOOR, false, BODY_GROWTH_FLOOR + 1, 0, limit),
            BODY_GROWTH_FLOOR * 2
        );
        assert_eq!(
            next_body_capacity(768 * 1024, false, 800 * 1024, 0, limit),
            limit
        );
    }

    fn json_field(body: &str, field: &str) -> u64 {
        let marker = format!("\"{field}\":");
        let start = body.find(&marker).unwrap() + marker.len();
        let end = body[start..]
            .find(|character: char| !character.is_ascii_digit())
            .map_or(body.len(), |offset| start + offset);
        body[start..end].parse().unwrap()
    }
}

/// Ties a PHP worker's life to Hamster's on Linux.
///
/// `PR_SET_PDEATHSIG` delivers SIGKILL to the child when the thread that
/// forked it exits. Workers are spawned from async code, so that thread is a
/// runtime worker thread (or the main thread), which lives as long as the
/// server; a `spawn_blocking` thread, which can retire when idle, would kill
/// the worker with it, so spawning must stay off the blocking pool. The
/// setting survives `exec` (not across a set-user-ID program) and an `exec`
/// wrapper script. If the parent died between fork and `prctl`, the child is
/// already orphaned and the spawn fails instead.
#[cfg(target_os = "linux")]
mod parent_death {
    use std::{
        ffi::{c_int, c_ulong},
        io,
    };

    const PR_SET_PDEATHSIG: c_int = 1;
    const SIGKILL: c_ulong = 9;
    const ESRCH: i32 = 3;

    unsafe extern "C" {
        fn prctl(option: c_int, ...) -> c_int;
        fn getppid() -> c_int;
    }

    pub(super) fn arm(parent: u32) -> io::Result<()> {
        // SAFETY: plain system calls with integer arguments.
        if unsafe { prctl(PR_SET_PDEATHSIG, SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above.
        let current = unsafe { getppid() };
        if u32::try_from(current).ok() != Some(parent) {
            return Err(io::Error::from_raw_os_error(ESRCH));
        }
        Ok(())
    }
}

/// Resident memory of a worker process, for `max_worker_memory`.
///
/// Linux reads `VmRSS` from `/proc/<pid>/status`; Windows asks for the
/// process's working set. Both count pages a forked worker still shares with
/// its prefork parent, so a prefork pool's limit should sit above what one
/// worker shows right after it is forked. `None` when the process is gone or
/// the platform has no reading, which never triggers a recycle.
mod resident_memory {
    #[cfg(target_os = "linux")]
    pub(super) fn bytes(pid: u32) -> Option<u64> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        parse_vm_rss(&status)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn parse_vm_rss(status: &str) -> Option<u64> {
        let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
        let kib: u64 = line["VmRSS:".len()..]
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse()
            .ok()?;
        kib.checked_mul(1024)
    }

    #[cfg(windows)]
    pub(super) fn bytes(pid: u32) -> Option<u64> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

        #[repr(C)]
        #[derive(Default)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
            fn K32GetProcessMemoryInfo(
                process: RawHandle,
                counters: *mut ProcessMemoryCounters,
                size: u32,
            ) -> i32;
        }

        // SAFETY: plain call with integer arguments; a null result is failure.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is a handle this call just opened and owns; dropping
        // the `OwnedHandle` closes it.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        let size = u32::try_from(std::mem::size_of::<ProcessMemoryCounters>()).ok()?;
        let mut counters = ProcessMemoryCounters {
            cb: size,
            ..Default::default()
        };
        // SAFETY: `counters` is writable and `size` is its exact size.
        let ok = unsafe { K32GetProcessMemoryInfo(process.as_raw_handle(), &mut counters, size) };
        (ok != 0).then_some(counters.working_set_size as u64)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    pub(super) fn bytes(_pid: u32) -> Option<u64> {
        None
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn reads_vm_rss_in_bytes() {
            let status = "Name:\tphp\nVmPeak:\t  200 kB\nVmRSS:\t   31744 kB\nRssAnon:\t 1 kB\n";
            assert_eq!(super::parse_vm_rss(status), Some(31_744 * 1024));
            assert_eq!(super::parse_vm_rss("Name:\tphp\n"), None);
            assert_eq!(super::parse_vm_rss("VmRSS:\t12 MB\n"), None);
        }

        #[cfg(any(target_os = "linux", windows))]
        #[test]
        fn reads_this_process() {
            let bytes = super::bytes(std::process::id()).expect("own resident memory");
            assert!(bytes > 1024 * 1024, "{bytes}");
        }
    }
}

/// Names the descriptor of a worker's shared body file; see [`shared_body`].
const SHARED_BODY_ENV: &str = "HAMSTER_BODY_FD";

/// A spawned worker on Linux gets an anonymous in-memory file (`memfd`) as
/// descriptor 3, named by `HAMSTER_BODY_FD`. A worker may write a large body
/// there, from offset 0, and send RESPONSE_SHARED, a RESPONSE head without
/// its body bytes. The worker writes into pages the file already holds,
/// which costs a plain memory copy, and Hamster reads them back with
/// `pread`; a pipe or socket allocates and frees kernel buffers for every
/// write. The file keeps the size of the largest body written to it.
#[cfg(target_os = "linux")]
mod shared_body {
    use std::{
        fs::File,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::FileExt,
        },
    };

    use bytes::Bytes;
    use tokio::process::Command;

    use crate::php_protocol::ProtocolError;

    use super::SHARED_BODY_ENV as ENV;
    const CHILD_FD: i32 = 3;
    const MFD_CLOEXEC: u32 = 1;
    const F_SETFD: i32 = 2;

    unsafe extern "C" {
        fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
        fn fcntl(fd: i32, command: i32, ...) -> i32;
    }

    /// Creates the file and arranges for the worker to receive it as
    /// descriptor 3. Best effort: without it the worker sends bodies in
    /// frames, as before.
    pub(super) fn attach(command: &mut Command) -> Option<File> {
        // SAFETY: a NUL-terminated name and flags; returns a new descriptor
        // or -1.
        let fd = unsafe { memfd_create(c"hamster-body".as_ptr(), MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` was just created and is owned by nobody else.
        let file = unsafe { File::from_raw_fd(fd) };
        let raw = file.as_raw_fd();
        // SAFETY: runs in the forked child before exec, and calls only
        // async-signal-safe functions.
        unsafe {
            command.pre_exec(move || {
                if raw == CHILD_FD {
                    if fcntl(CHILD_FD, F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if dup2(raw, CHILD_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.env(ENV, CHILD_FD.to_string());
        Some(file)
    }

    /// The first `length` bytes of the worker's shared body file. A file
    /// shorter than that is the worker's error, not a crash.
    pub(super) fn read(file: Option<&File>, length: usize) -> Result<Bytes, ProtocolError> {
        let file = file.ok_or_else(|| {
            ProtocolError::Invalid("RESPONSE_SHARED without a shared body file".to_owned())
        })?;
        let mut body = vec![0; length];
        file.read_exact_at(&mut body, 0).map_err(|error| {
            ProtocolError::Invalid(format!(
                "reading the shared body of {length} bytes failed: {error}"
            ))
        })?;
        // A large body's pages are given back; up to KEEP_BYTES stay, so the
        // next response of a common size writes into pages already there.
        if length > KEEP_BYTES {
            let _ = file.set_len(KEEP_BYTES as u64);
        }
        Ok(Bytes::from(body))
    }

    /// What the file keeps between responses: 1 MiB per worker at most.
    const KEEP_BYTES: usize = 1024 * 1024;

    #[cfg(test)]
    mod tests {
        use std::io::Write;

        #[test]
        fn the_body_is_read_back_and_a_short_file_is_an_error() {
            // SAFETY: a NUL-terminated name and flags.
            let fd = unsafe { super::memfd_create(c"test".as_ptr(), super::MFD_CLOEXEC) };
            assert!(fd >= 0);
            // SAFETY: just created, owned here.
            let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
            let body = vec![7_u8; 2 * super::KEEP_BYTES];
            file.write_all(&body).unwrap();
            assert_eq!(super::read(Some(&file), 10).unwrap(), &body[..10]);
            assert_eq!(super::read(Some(&file), body.len()).unwrap(), &body[..]);
            // A large body's pages are given back down to what is kept.
            assert_eq!(file.metadata().unwrap().len(), super::KEEP_BYTES as u64);
            assert!(super::read(Some(&file), super::KEEP_BYTES + 1).is_err());
            assert!(super::read(None, 1).is_err());
        }
    }
}

/// Names the descriptor of a spawned worker's bulk socket; see
/// [`worker_bulk`].
const BULK_ENV: &str = "HAMSTER_BULK_FD";

/// On Linux a spawned worker writes its frames to a stdout pipe, and large
/// frame payloads to a second descriptor, one end of a Unix socket pair,
/// named by `HAMSTER_BULK_FD` (descriptor 4). A frame whose length prefix on
/// the pipe has its top bit set has its payload on the socket instead,
/// right after; Hamster reads the two in order, so the frames reach the
/// protocol code as if they had all come through the pipe.
///
/// Each channel carries what it moves cheaply. A pipe appends a small write
/// to a page it already holds, while a socket allocates and frees a buffer
/// for every write: an SSE stream of 20 events, one write each, ran 20,098
/// RPS with stdout on a socket and 23,599 with this split, four workers at
/// C16.
/// A pipe moves a large body a page at a time instead: a 64 KiB write loop
/// measured 1.5 GB/s through a pipe (2.4 with the pipe grown to 1 MiB) and
/// 5.0 GB/s through a socket pair, the reader spending 655, 432 and 167 µs
/// of system time per MiB (doc/BENCHMARKS.md, 2026-12-19 and 2026-12-20).
/// A worker without the variable, or one that never sets the bit, uses the
/// pipe alone. Prefork workers talk over one Unix socket in both directions.
#[cfg(target_os = "linux")]
mod worker_bulk {
    use std::{
        io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        os::unix::net::UnixStream,
        pin::Pin,
        task::{Context, Poll, ready},
    };

    use tokio::{
        io::{AsyncRead, ReadBuf},
        net::unix::OwnedReadHalf,
        process::{Child, ChildStdout, Command},
    };

    use super::{BULK_ENV as ENV, WorkerInput, WorkerOutput};

    /// The top bit of a length prefix on the pipe: the payload is on the
    /// socket.
    pub(super) const BULK_BIT: u32 = 0x8000_0000;
    /// The worker's descriptor for its end of the socket.
    const CHILD_FD: i32 = 4;
    /// Above the descriptors a worker is given, so `dup2` onto 3 or 4 in the
    /// child never closes this one first.
    const LOWEST_PARENT_FD: i32 = 10;
    /// What the socket may hold.
    const BUFFER_BYTES: usize = 256 * 1024;
    /// Pipe bytes read ahead of the frame being returned.
    const PIPE_BUFFER: usize = 64 * 1024;

    const SOL_SOCKET: i32 = 1;
    const SO_SNDBUF: i32 = 7;
    const SO_RCVBUF: i32 = 8;
    const F_DUPFD_CLOEXEC: i32 = 1030;

    unsafe extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, length: u32) -> i32;
        fn fcntl(fd: i32, command: i32, ...) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
    }

    /// Hamster's end of the socket, and the worker's until it is spawned.
    pub(super) struct Channel {
        parent: UnixStream,
        child: OwnedFd,
    }

    /// Makes the socket pair and arranges for the worker to receive its end
    /// as descriptor 4. Call it after any other `pre_exec` that places a
    /// descriptor, and drop the command after spawning it, so the worker's
    /// exit is the last close of its end.
    pub(super) fn attach(command: &mut Command) -> io::Result<Channel> {
        let (parent, child) = UnixStream::pair()?;
        set_buffer(&child, SO_SNDBUF);
        set_buffer(&parent, SO_RCVBUF);
        // SAFETY: duplicates a descriptor this process owns to the lowest
        // free one at or above LOWEST_PARENT_FD, close-on-exec; returns -1
        // and changes nothing on failure.
        let raw = unsafe { fcntl(child.as_raw_fd(), F_DUPFD_CLOEXEC, LOWEST_PARENT_FD) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        drop(child);
        // SAFETY: `raw` was just returned by fcntl and is owned by nobody
        // else.
        let child = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: runs in the forked child before exec and calls only
        // `dup2`, which is async-signal-safe. The copy on descriptor 4 is not
        // close-on-exec; `child` is, and closes at exec.
        unsafe {
            command.pre_exec(move || {
                if dup2(raw, CHILD_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.env(ENV, CHILD_FD.to_string());
        Ok(Channel { parent, child })
    }

    impl Channel {
        /// Hamster's ends of the spawned worker's protocol: its stdin pipe,
        /// and its stdout pipe joined with this socket, both pipes grown.
        /// Closes Hamster's copy of the worker's end, so the worker's exit
        /// reads as end of file.
        pub(super) fn into_parent(
            self,
            child: &mut Child,
        ) -> io::Result<(WorkerInput, WorkerOutput)> {
            let Self {
                parent,
                child: worker_end,
            } = self;
            drop(worker_end);
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("PHP worker stdin was not piped"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("PHP worker stdout was not piped"))?;
            super::pipe_capacity::grow(&stdin);
            super::pipe_capacity::grow(&stdout);
            // Only read: requests go through the stdin pipe.
            // PROTOTYPE: a lent connection goes the other way.
            parent.set_nonblocking(true)?;
            let (bulk, back) = tokio::net::UnixStream::from_std(parent)?.into_split();
            back.forget();
            Ok((
                WorkerInput::Pipe(stdin),
                WorkerOutput::Split(Box::new(SplitOutput::new(stdout, bulk))),
            ))
        }
    }

    /// Best effort: past `net.core.wmem_max` the kernel caps the size, and a
    /// failure keeps the default, which only costs more round trips.
    fn set_buffer(socket: &UnixStream, option: i32) {
        let bytes = i32::try_from(BUFFER_BYTES).unwrap_or(i32::MAX);
        // SAFETY: `setsockopt` on a descriptor this process owns, with a
        // pointer to a live `i32` and its size.
        unsafe {
            setsockopt(
                socket.as_raw_fd(),
                SOL_SOCKET,
                option,
                &raw const bytes,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }

    /// Joins the pipe and the socket into one stream of frames. It follows
    /// the frame boundaries on the pipe: a length prefix with [`BULK_BIT`]
    /// set is returned without the bit, followed by that many bytes from the
    /// socket; any other prefix is followed by its payload from the pipe.
    pub(super) struct SplitOutput {
        pipe: Source<ChildStdout>,
        bulk: Source<OwnedReadHalf>,
        state: SplitState,
    }

    /// A reader with the read-ahead buffer used for the pipe.
    struct Source<R> {
        reader: R,
        buffer: Box<[u8]>,
        start: usize,
        end: usize,
        eof: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum SplitState {
        /// At a frame boundary: the next bytes on the pipe are a prefix.
        Boundary,
        /// Returning a prefix, from this offset of its four bytes.
        Prefix {
            bytes: [u8; 4],
            sent: usize,
            then: Body,
        },
        /// Returning a payload.
        Body(Body),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Body {
        Pipe(usize),
        Bulk(usize),
    }

    impl<R: AsyncRead + Unpin> Source<R> {
        fn new(reader: R, capacity: usize) -> Self {
            Self {
                reader,
                buffer: vec![0; capacity].into_boxed_slice(),
                start: 0,
                end: 0,
                eof: false,
            }
        }

        fn buffered(&self) -> &[u8] {
            &self.buffer[self.start..self.end]
        }

        fn consume(&mut self, count: usize) {
            self.start += count;
            if self.start == self.end {
                self.start = 0;
                self.end = 0;
            }
        }

        /// Reads more into the buffer, keeping what is there. Ready with
        /// false at end of file.
        fn poll_fill(&mut self, context: &mut Context<'_>) -> Poll<io::Result<bool>> {
            if self.eof {
                return Poll::Ready(Ok(false));
            }
            if self.start > 0 {
                self.buffer.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                self.start = 0;
            }
            let mut read = ReadBuf::new(&mut self.buffer[self.end..]);
            ready!(Pin::new(&mut self.reader).poll_read(context, &mut read))?;
            let filled = read.filled().len();
            if filled == 0 {
                self.eof = true;
                return Poll::Ready(Ok(false));
            }
            self.end += filled;
            Poll::Ready(Ok(true))
        }

        /// Copies up to `limit` bytes into `out`, from the buffer if it holds
        /// any, else straight from the reader. Returns how many; 0 at end of
        /// file.
        fn poll_copy(
            &mut self,
            context: &mut Context<'_>,
            out: &mut ReadBuf<'_>,
            limit: usize,
        ) -> Poll<io::Result<usize>> {
            let limit = limit.min(out.remaining());
            if self.start < self.end {
                let count = limit.min(self.end - self.start);
                out.put_slice(&self.buffer[self.start..self.start + count]);
                self.consume(count);
                return Poll::Ready(Ok(count));
            }
            if self.eof {
                return Poll::Ready(Ok(0));
            }
            // Into the caller's unfilled space as it is: initializing it first
            // would clear the rest of a large body on every read.
            let mut read = out.take(limit);
            ready!(Pin::new(&mut self.reader).poll_read(context, &mut read))?;
            let count = read.filled().len();
            if count == 0 {
                self.eof = true;
            }
            // SAFETY: the reader filled `count` bytes of the space `take`
            // lent it, which starts at `out`'s first unfilled byte.
            unsafe { out.assume_init(count) };
            out.advance(count);
            Poll::Ready(Ok(count))
        }
    }

    impl SplitOutput {
        /// The pipe's descriptor and what was read ahead from it, for a
        /// thread that reads frames from it itself until [`Self::lane_end`].
        /// `None` inside a frame.
        pub(super) fn lane_begin(&mut self) -> Option<(std::os::fd::OwnedFd, Vec<u8>)> {
            use std::os::fd::AsRawFd;
            if self.state != SplitState::Boundary || self.pipe.eof {
                return None;
            }
            let pipe = crate::stream_lane::duplicate(self.pipe.reader.as_raw_fd())?;
            let ahead = self.pipe.buffered().to_vec();
            self.pipe.consume(ahead.len());
            Some((pipe, ahead))
        }

        pub(super) fn bulk_fd(&self) -> i32 {
            use std::os::fd::AsRawFd;
            self.bulk.reader.as_ref().as_raw_fd()
        }

        /// Gives back what that thread read and did not use.
        pub(super) fn lane_end(&mut self, rest: &[u8]) {
            self.pipe.buffer[..rest.len()].copy_from_slice(rest);
            self.pipe.start = 0;
            self.pipe.end = rest.len();
        }

        pub(super) fn new(pipe: ChildStdout, bulk: OwnedReadHalf) -> Self {
            Self {
                pipe: Source::new(pipe, PIPE_BUFFER),
                // Read straight into the caller's buffer.
                bulk: Source::new(bulk, 0),
                state: SplitState::Boundary,
            }
        }
    }

    impl AsyncRead for SplitOutput {
        fn poll_read(
            self: Pin<&mut Self>,
            context: &mut Context<'_>,
            out: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            poll_split(
                &mut this.pipe,
                &mut this.bulk,
                &mut this.state,
                context,
                out,
            )
        }
    }

    /// The reading of [`SplitOutput`], over any two readers, for tests. It
    /// fills `out` as far as it can without waiting: one call can return the
    /// end of a frame, several small frames and the start of the next.
    fn poll_split<P: AsyncRead + Unpin, B: AsyncRead + Unpin>(
        pipe: &mut Source<P>,
        bulk: &mut Source<B>,
        state: &mut SplitState,
        context: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = out.filled().len();
        // Returns what was filled so far, or `poll` when that is nothing.
        macro_rules! wait {
            ($poll:expr) => {
                match $poll {
                    Poll::Ready(value) => value?,
                    Poll::Pending if out.filled().len() > start => return Poll::Ready(Ok(())),
                    Poll::Pending => return Poll::Pending,
                }
            };
        }
        while out.remaining() > 0 {
            match state {
                SplitState::Boundary => {
                    while pipe.buffered().len() < 4 {
                        if !wait!(pipe.poll_fill(context)) {
                            // End of file. A partial prefix is passed on as
                            // it is, for the protocol code to call truncated.
                            let count = pipe.buffered().len().min(out.remaining());
                            out.put_slice(&pipe.buffered()[..count]);
                            pipe.consume(count);
                            return Poll::Ready(Ok(()));
                        }
                    }
                    let mut prefix = [0; 4];
                    prefix.copy_from_slice(&pipe.buffered()[..4]);
                    pipe.consume(4);
                    let length = u32::from_be_bytes(prefix);
                    let then = if length & BULK_BIT != 0 {
                        let length = length & !BULK_BIT;
                        prefix = length.to_be_bytes();
                        Body::Bulk(length as usize)
                    } else {
                        Body::Pipe(length as usize)
                    };
                    *state = SplitState::Prefix {
                        bytes: prefix,
                        sent: 0,
                        then,
                    };
                }
                SplitState::Prefix { bytes, sent, then } => {
                    let count = (4 - *sent).min(out.remaining());
                    out.put_slice(&bytes[*sent..*sent + count]);
                    *sent += count;
                    if *sent == 4 {
                        *state = match *then {
                            Body::Pipe(0) | Body::Bulk(0) => SplitState::Boundary,
                            body => SplitState::Body(body),
                        };
                    }
                }
                SplitState::Body(Body::Pipe(left)) => {
                    let count = wait!(pipe.poll_copy(context, out, *left));
                    if count == 0 {
                        // End of file inside a frame: the protocol code sees
                        // it cut short.
                        return Poll::Ready(Ok(()));
                    }
                    *left -= count;
                    if *left == 0 {
                        *state = SplitState::Boundary;
                    }
                }
                SplitState::Body(Body::Bulk(left)) => {
                    let count = wait!(bulk.poll_copy(context, out, *left));
                    if count == 0 && out.filled().len() > start {
                        // What came before is returned; the next call fails.
                        return Poll::Ready(Ok(()));
                    }
                    if count == 0 {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "PHP worker bulk socket closed inside a frame",
                        )));
                    }
                    *left -= count;
                    if *left == 0 {
                        *state = SplitState::Boundary;
                    }
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    #[cfg(test)]
    mod tests {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use super::*;

        struct Joined<P, B> {
            pipe: Source<P>,
            bulk: Source<B>,
            state: SplitState,
        }

        impl<P: AsyncRead + Unpin, B: AsyncRead + Unpin> AsyncRead for Joined<P, B> {
            fn poll_read(
                self: Pin<&mut Self>,
                context: &mut Context<'_>,
                out: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                let this = self.get_mut();
                poll_split(
                    &mut this.pipe,
                    &mut this.bulk,
                    &mut this.state,
                    context,
                    out,
                )
            }
        }

        fn joined<P: AsyncRead + Unpin, B: AsyncRead + Unpin>(
            pipe: P,
            bulk: B,
            pipe_buffer: usize,
        ) -> Joined<P, B> {
            Joined {
                pipe: Source::new(pipe, pipe_buffer),
                bulk: Source::new(bulk, 0),
                state: SplitState::Boundary,
            }
        }

        fn frame(payload: &[u8]) -> Vec<u8> {
            let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(payload);
            bytes
        }

        #[tokio::test]
        async fn frames_from_both_channels_come_out_in_pipe_order() {
            let large = vec![b'x'; 100_000];
            let mut pipe = frame(b"small one");
            pipe.extend_from_slice(&((large.len() as u32) | BULK_BIT).to_be_bytes());
            pipe.extend_from_slice(&frame(b"after"));
            pipe.extend_from_slice(&(3 | BULK_BIT).to_be_bytes());
            pipe.extend_from_slice(&frame(b""));
            let mut bulk = large.clone();
            bulk.extend_from_slice(b"end");

            let mut expected = frame(b"small one");
            expected.extend_from_slice(&frame(&large));
            expected.extend_from_slice(&frame(b"after"));
            expected.extend_from_slice(&frame(b"end"));
            expected.extend_from_slice(&frame(b""));

            // Through tiny buffers and reads, so every boundary is crossed.
            for pipe_buffer in [4, 7, 64 * 1024] {
                for read_size in [1, 3, 4096, 1 << 20] {
                    let mut reader = joined(&pipe[..], &bulk[..], pipe_buffer);
                    let mut got = Vec::new();
                    let mut piece = vec![0; read_size];
                    loop {
                        let count = reader.read(&mut piece).await.unwrap();
                        if count == 0 {
                            break;
                        }
                        got.extend_from_slice(&piece[..count]);
                    }
                    assert_eq!(got, expected, "buffer {pipe_buffer}, reads of {read_size}");
                }
            }
        }

        #[tokio::test]
        async fn a_bulk_payload_cut_short_is_an_error_and_a_cut_prefix_passes_through() {
            let pipe = (10 | BULK_BIT).to_be_bytes();
            let mut reader = joined(&pipe[..], &b"short"[..], 64);
            let mut got = Vec::new();
            let error = reader.read_to_end(&mut got).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(got, b"\0\0\0\x0ashort");

            let mut reader = joined(&b"\0\0"[..], &b""[..], 64);
            let mut got = Vec::new();
            reader.read_to_end(&mut got).await.unwrap();
            assert_eq!(got, b"\0\0");
        }

        #[tokio::test]
        async fn a_socket_pair_carries_the_payload_written_after_its_prefix() {
            let (parent, mut child) = tokio::net::UnixStream::pair().unwrap();
            let (bulk, _) = parent.into_split();
            let (pipe_reader, mut pipe_writer) = tokio::io::duplex(64);
            let writer = tokio::spawn(async move {
                let payload = vec![7_u8; 300_000];
                pipe_writer
                    .write_all(&((payload.len() as u32) | BULK_BIT).to_be_bytes())
                    .await
                    .unwrap();
                child.write_all(&payload).await.unwrap();
                pipe_writer.write_all(&frame(b"done")).await.unwrap();
            });
            let mut reader = joined(pipe_reader, bulk, 16);
            let mut length = [0; 4];
            reader.read_exact(&mut length).await.unwrap();
            assert_eq!(u32::from_be_bytes(length), 300_000);
            let mut payload = vec![0; 300_000];
            reader.read_exact(&mut payload).await.unwrap();
            assert!(payload.iter().all(|byte| *byte == 7));
            let mut rest = [0; 8];
            reader.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest, b"\0\0\0\x04done");
            writer.await.unwrap();
        }
    }
}

/// The kind byte of STREAM_CHUNK_SHARED, as php_protocol.rs reads it.
#[cfg(target_os = "linux")]
const STREAM_CHUNK_SHARED_KIND: u8 = 19;
/// The kind byte of STREAM_END.
#[cfg(target_os = "linux")]
const STREAM_END_KIND: u8 = 15;

/// Names the descriptor of a spawned worker's stream ring; see
/// [`stream_ring`].
const RING_ENV: &str = "HAMSTER_RING_FD";
/// Names the size of the ring's data region, in bytes.
const RING_BYTES_ENV: &str = "HAMSTER_RING_BYTES";

/// A spawned worker on Linux gets a second in-memory file (`memfd`) as
/// descriptor 5, named by `HAMSTER_RING_FD`, which Hamster also maps into
/// its own memory. A large streamed chunk is written there instead of
/// through a pipe or socket, and announced with STREAM_CHUNK_SHARED (its
/// position and length); Hamster hands the client the mapped bytes
/// themselves, so the chunk is copied once, by the kernel, into the client's
/// socket. Through the bulk socket the server first copied it out of the
/// socket's buffers into its own (`unix_stream_recvmsg`, a quarter of the
/// server's CPU on a 1 MiB stream; doc/BENCHMARKS.md, 2026-12-20).
///
/// The file is a header page and a data region of [`RING_BYTES`] used as a
/// ring. Positions only grow; position `p` lives at `4096 + p % RING_BYTES`.
/// A chunk never wraps: one that would cross the end starts at the next
/// multiple of the size instead. The header's first eight bytes are the
/// position up to which Hamster has finished with the data (sent it, or
/// dropped it), little-endian; the worker writes a chunk only where that
/// leaves room, and sends it through the bulk socket otherwise. Hamster
/// checks every announced chunk against what it has handed out and released
/// and retires a worker that claims anything else.
/// The stream ring's claim checks, for `fuzz::worker_ring`.
#[cfg(all(feature = "fuzzing", target_os = "linux"))]
pub(crate) fn fuzz_stream_ring(data: &[u8]) {
    stream_ring::fuzz_claims(data);
}

#[cfg(target_os = "linux")]
mod stream_ring {
    use std::{
        collections::BTreeMap,
        fs::File,
        io,
        os::fd::{AsRawFd, FromRawFd},
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    use bytes::Bytes;
    use tokio::process::Command;

    use super::{RING_BYTES_ENV, RING_ENV};
    use crate::php_protocol::ProtocolError;

    /// The data region: enough for the chunks a few clients have in flight.
    pub(super) const RING_BYTES: u64 = 4 * 1024 * 1024;
    const HEADER_BYTES: u64 = 4096;
    const CHILD_FD: i32 = 5;
    const LOWEST_PARENT_FD: i32 = 10;
    const MFD_CLOEXEC: u32 = 1;
    const MFD_ALLOW_SEALING: u32 = 2;
    const F_DUPFD_CLOEXEC: i32 = 1030;
    const F_ADD_SEALS: i32 = 1033;
    const F_SEAL_SEAL: i32 = 1;
    const F_SEAL_SHRINK: i32 = 2;
    const F_SEAL_GROW: i32 = 4;
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_SHARED: i32 = 1;

    unsafe extern "C" {
        fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32;
        fn fcntl(fd: i32, command: i32, ...) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
        fn mmap(
            address: *mut std::ffi::c_void,
            length: usize,
            protection: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut std::ffi::c_void;
        fn munmap(address: *mut std::ffi::c_void, length: usize) -> i32;
    }

    /// The mapping of one worker's ring file, shared by every chunk handed
    /// out from it.
    pub(super) struct StreamRing {
        base: *mut u8,
        length: usize,
        /// The worker's end until it is spawned.
        child: Mutex<Option<File>>,
        state: Mutex<RingState>,
    }

    // SAFETY: the mapping is plain shared memory; the header is only
    // accessed through an AtomicU64 and data ranges are read-only views
    // whose reuse the release protocol orders.
    unsafe impl Send for StreamRing {}
    unsafe impl Sync for StreamRing {}

    struct RingState {
        /// Where the next chunk may start (or the next multiple of the size).
        next: u64,
        /// Everything before this is finished with and may be reused.
        released: u64,
        /// Finished ranges past `released`, by start.
        finished: BTreeMap<u64, u64>,
    }

    impl StreamRing {
        /// Creates and maps the file and arranges for the worker to receive
        /// it as descriptor 5. Call after the other descriptors are placed.
        /// Best effort: without it streamed chunks use the bulk socket.
        pub(super) fn attach(command: &mut Command) -> Option<Arc<Self>> {
            // SAFETY: a NUL-terminated name and flags.
            let fd =
                unsafe { memfd_create(c"hamster-ring".as_ptr(), MFD_CLOEXEC | MFD_ALLOW_SEALING) };
            if fd < 0 {
                return None;
            }
            // SAFETY: `fd` was just created and is owned by nobody else.
            let file = unsafe { File::from_raw_fd(fd) };
            let length = (HEADER_BYTES + RING_BYTES) as usize;
            file.set_len(length as u64).ok()?;
            // The worker shares this file. Had it shrunk the file, reading a
            // chunk past the new end would raise SIGBUS in the server and
            // take down every pool. Sealed, its size can no longer change;
            // without the seals the ring is not used.
            // SAFETY: adds seals to a descriptor this process owns.
            if unsafe {
                fcntl(
                    file.as_raw_fd(),
                    F_ADD_SEALS,
                    F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL,
                )
            } < 0
            {
                return None;
            }
            // SAFETY: maps `length` bytes of a file this process owns, shared;
            // checked for MAP_FAILED below.
            let base = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    length,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if base as isize == -1 {
                return None;
            }
            // SAFETY: duplicates a descriptor this process owns, close-on-exec.
            let raw = unsafe { fcntl(file.as_raw_fd(), F_DUPFD_CLOEXEC, LOWEST_PARENT_FD) };
            if raw < 0 {
                // SAFETY: unmaps the mapping made above.
                unsafe { munmap(base, length) };
                return None;
            }
            drop(file);
            // SAFETY: `raw` was just returned by fcntl.
            let child = unsafe { File::from_raw_fd(raw) };
            // SAFETY: runs in the forked child before exec and calls only
            // `dup2`.
            unsafe {
                command.pre_exec(move || {
                    if dup2(raw, CHILD_FD) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command
                .env(ENV_NAME, CHILD_FD.to_string())
                .env(RING_BYTES_ENV, RING_BYTES.to_string());
            Some(Arc::new(Self {
                base: base.cast(),
                length,
                child: Mutex::new(Some(child)),
                state: Mutex::new(RingState {
                    next: 0,
                    released: 0,
                    finished: BTreeMap::new(),
                }),
            }))
        }

        /// Closes Hamster's copy of the worker's end, once it is spawned.
        pub(super) fn spawned(&self) {
            self.child
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
        }

        fn released_cell(&self) -> &AtomicU64 {
            // SAFETY: the header page is mapped, aligned to a page, and only
            // ever accessed as this atomic.
            unsafe { &*self.base.cast::<AtomicU64>() }
        }

        /// The bytes of a chunk the worker announced at `position`, as a view
        /// of the mapping that releases its range when dropped.
        pub(super) fn take(
            self: &Arc<Self>,
            position: u64,
            length: u64,
        ) -> Result<Bytes, ProtocolError> {
            let invalid = |why: &str| {
                Err(ProtocolError::Invalid(format!(
                    "STREAM_CHUNK_SHARED at {position} of {length} bytes: {why}"
                )))
            };
            if length == 0 || length > RING_BYTES {
                return invalid("bad length");
            }
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let skip_to = state.next.div_ceil(RING_BYTES) * RING_BYTES;
            let fits = state.next % RING_BYTES + length <= RING_BYTES;
            if !(position == state.next && fits) && !(position == skip_to && !fits) {
                return invalid("not where the ring continues");
            }
            let Some(end) = position.checked_add(length) else {
                return invalid("past the end of positions");
            };
            if end - state.released > RING_BYTES {
                return invalid("over data still in use");
            }
            if position > state.next {
                // The skipped tail of the ring holds nothing.
                let skipped = state.next;
                finish(&mut state, skipped, position);
                self.publish(&state);
            }
            state.next = end;
            drop(state);
            Ok(Bytes::from_owner(Slice {
                ring: Arc::clone(self),
                start: position,
                end,
            }))
        }

        fn publish(&self, state: &RingState) {
            self.released_cell()
                .store(state.released.to_le(), Ordering::Release);
        }

        fn release(&self, start: u64, end: u64) {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            finish(&mut state, start, end);
            self.publish(&state);
        }
    }

    /// Records `start..end` as finished and moves `released` past every
    /// finished range that now joins it.
    fn finish(state: &mut RingState, start: u64, end: u64) {
        state.finished.insert(start, end);
        while let Some(end) = state.finished.remove(&state.released) {
            state.released = end;
        }
    }

    impl Drop for StreamRing {
        fn drop(&mut self) {
            // SAFETY: unmaps the mapping this value made; every `Slice` holds
            // an `Arc` to it, so none outlives it.
            unsafe { munmap(self.base.cast(), self.length) };
        }
    }

    /// One chunk's range of the mapping.
    struct Slice {
        ring: Arc<StreamRing>,
        start: u64,
        end: u64,
    }

    impl AsRef<[u8]> for Slice {
        fn as_ref(&self) -> &[u8] {
            let offset = (HEADER_BYTES + self.start % RING_BYTES) as usize;
            let length = (self.end - self.start) as usize;
            // SAFETY: the range lies in the data region (a chunk never wraps)
            // and the worker does not write it until this slice is dropped.
            unsafe { std::slice::from_raw_parts(self.ring.base.add(offset), length) }
        }
    }

    impl Drop for Slice {
        fn drop(&mut self) {
            self.ring.release(self.start, self.end);
        }
    }

    const ENV_NAME: &str = RING_ENV;

    /// A STREAM_CHUNK_SHARED frame on the wire: prefix, kind, ID, position
    /// and length.
    const SHARED_FRAME: usize = 4 + 21;
    /// The most one joined view covers.
    const JOIN_BYTES: u64 = 1024 * 1024;

    /// Chunks from this size on are worth a thread that follows the worker.
    pub(super) const LANE_BYTES: u64 = 32 * 1024;
    /// How long that thread waits for the next announcement, and for a
    /// client that reads slower than the worker writes.
    const LANE_WAIT: std::time::Duration = std::time::Duration::from_millis(1);
    const END_FRAME: usize = 4 + 9;

    pub(super) enum LaneEnd {
        /// STREAM_END was read; every chunk is written.
        Ended,
        /// Nothing more came, or a frame that is not for the lane.
        Idle,
        /// The client does not keep up: this chunk is partly written.
        Slow(crate::stream_lane::Chunk),
        ClientGone,
        Invalid(ProtocolError),
    }

    pub(super) struct LaneDone {
        pub(super) end: LaneEnd,
        /// Bytes read from the pipe and not used, from a frame's start.
        pub(super) rest: Vec<u8>,
        pub(super) socket: std::os::fd::OwnedFd,
    }

    enum Announced {
        Chunk { position: u64, length: u64 },
        End,
        Other,
        Partial,
    }

    fn announced(buffer: &[u8], request_id: u64) -> Announced {
        let is = |size: u32, kind: u8| {
            buffer.starts_with(&size.to_be_bytes())
                && buffer.get(4).is_none_or(|found| *found == kind)
                && buffer
                    .get(5..13)
                    .is_none_or(|id| id == request_id.to_be_bytes())
        };
        if buffer.len() < 4 {
            return Announced::Partial;
        }
        if is(21, super::STREAM_CHUNK_SHARED_KIND) {
            if buffer.len() < SHARED_FRAME {
                return Announced::Partial;
            }
            return Announced::Chunk {
                position: u64::from_be_bytes(buffer[13..21].try_into().expect("eight bytes")),
                length: u64::from(u32::from_be_bytes(
                    buffer[21..25].try_into().expect("four bytes"),
                )),
            };
        }
        if is(9, super::STREAM_END_KIND) {
            return if buffer.len() < END_FRAME {
                Announced::Partial
            } else {
                Announced::End
            };
        }
        Announced::Other
    }

    /// Whether `buffer` holds nothing but whole announcements.
    pub(super) fn only_announcements(mut buffer: &[u8], request_id: u64) -> bool {
        while !buffer.is_empty() {
            let size = match announced(buffer, request_id) {
                Announced::Chunk { .. } => SHARED_FRAME,
                Announced::End => END_FRAME,
                Announced::Other | Announced::Partial => return false,
            };
            buffer = &buffer[size..];
        }
        true
    }

    /// The lane: writes the chunk at `position`, then each one announced on
    /// `pipe`, until the stream ends, pauses or its client falls behind.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_lane(
        pipe: std::os::fd::OwnedFd,
        mut buffer: Vec<u8>,
        socket: std::os::fd::OwnedFd,
        ring: &Arc<StreamRing>,
        link: &crate::stream_lane::StreamLink,
        request_id: u64,
        position: u64,
        length: u64,
    ) -> LaneDone {
        use crate::stream_lane::{Chunk, read_some};
        let mut used = 0;
        let mut next = Some((position, length));
        let end = 'lane: loop {
            let (position, mut length) = match next.take() {
                Some(chunk) => chunk,
                None => loop {
                    match announced(&buffer[used..], request_id) {
                        Announced::Chunk { position, length } => {
                            used += SHARED_FRAME;
                            break (position, length);
                        }
                        Announced::End => {
                            used += END_FRAME;
                            break 'lane LaneEnd::Ended;
                        }
                        Announced::Other => break 'lane LaneEnd::Idle,
                        Announced::Partial => {
                            buffer.drain(..used);
                            used = 0;
                            let held = buffer.len();
                            buffer.resize(held + 1024, 0);
                            let count = read_some(pipe.as_raw_fd(), &mut buffer[held..], LANE_WAIT);
                            let count = count.ok().flatten().unwrap_or(0);
                            buffer.truncate(held + count);
                            if count == 0 {
                                break 'lane LaneEnd::Idle;
                            }
                        }
                    }
                },
            };
            // What was announced right behind it goes out with it.
            while let Announced::Chunk {
                position: more,
                length: size,
            } = announced(&buffer[used..], request_id)
                && more == position + length
                && !more.is_multiple_of(RING_BYTES)
                && more % RING_BYTES + size <= RING_BYTES
                && length + size <= JOIN_BYTES
                && size > 0
            {
                used += SHARED_FRAME;
                length += size;
            }
            let data = match ring.take(position, length) {
                Ok(data) => data,
                Err(error) => break LaneEnd::Invalid(error),
            };
            let mut chunk = Chunk::new(data);
            match chunk.write_within(socket.as_raw_fd(), LANE_WAIT) {
                Ok(true) => link.wrote(length),
                Ok(false) => break LaneEnd::Slow(chunk),
                Err(_) => break LaneEnd::ClientGone,
            }
        };
        buffer.drain(..used);
        LaneDone {
            end,
            rest: buffer,
            socket,
        }
    }

    /// The total length of the STREAM_CHUNK_SHARED frames for `request_id`
    /// already in `reader`'s buffer that continue the ring at `end` without
    /// a turn, consumed; 0 when the next buffered frame is anything else.
    /// Nothing is awaited.
    pub(super) fn buffered_continuation<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut tokio::io::BufReader<R>,
        request_id: u64,
        mut end: u64,
    ) -> u64 {
        use tokio::io::AsyncBufRead;
        let mut joined = 0;
        loop {
            let buffer = reader.buffer();
            if buffer.len() < SHARED_FRAME
                || buffer[..4] != 21_u32.to_be_bytes()
                || buffer[4] != super::STREAM_CHUNK_SHARED_KIND
                || buffer[5..13] != request_id.to_be_bytes()
            {
                return joined;
            }
            let position = u64::from_be_bytes(buffer[13..21].try_into().expect("eight bytes"));
            let length = u64::from(u32::from_be_bytes(
                buffer[21..25].try_into().expect("four bytes"),
            ));
            if position != end
                || end.is_multiple_of(RING_BYTES)
                || end % RING_BYTES + length > RING_BYTES
                || joined + length > JOIN_BYTES
                || length == 0
            {
                return joined;
            }
            std::pin::Pin::new(&mut *reader).consume(SHARED_FRAME);
            joined += length;
            end += length;
        }
    }

    /// Drives one ring through the claims and releases `data` describes, as
    /// a worker that writes anything to its protocol pipe could, and checks
    /// what makes the views memory safe: every accepted chunk lies in the
    /// data region without wrapping, no two chunks still held overlap, and
    /// the released position the worker reads never passes a chunk still
    /// held.
    ///
    /// Each operation takes three bytes: a kind, then two that pick a
    /// length. Kinds 0 to 2 claim at the position the ring continues from,
    /// at the next turn, or at a position the input chooses; kind 3 drops
    /// one held chunk. The ring is fresh for each input.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn fuzz_claims(data: &[u8]) {
        // One ring for every input, as a worker keeps one for its life: each
        // input starts where the last ended, with every chunk released.
        static RING: std::sync::OnceLock<Option<Arc<StreamRing>>> = std::sync::OnceLock::new();
        let Some(ring) = RING
            .get_or_init(|| {
                let ring = StreamRing::attach(&mut Command::new("true"))?;
                ring.spawned();
                Some(ring)
            })
            .clone()
        else {
            return;
        };
        let mut held: Vec<(u64, u64, Bytes, u8)> = Vec::new();
        let mut cursor = ring
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .next;
        let mut stamp = 0_u8;
        // The first and last byte of a chunk carry its stamp: a later claim
        // that overlapped it would overwrite one of them.
        let intact = |view: &Bytes, mark: u8| view[0] == mark && view[view.len() - 1] == mark;
        for operation in data.as_chunks::<3>().0 {
            let pick = u64::from(u16::from_be_bytes([operation[1], operation[2]]));
            let kind = operation[0] % 4;
            if kind == 3 {
                if !held.is_empty() {
                    let index = (pick as usize) % held.len();
                    let (start, end, view, mark) = held.swap_remove(index);
                    assert!(intact(&view, mark), "{start}..{end} was overwritten");
                }
                continue;
            }
            // Lengths up to the whole data region, small ones most often.
            let length = match operation[0] / 4 % 4 {
                0 => pick % 64,
                1 => pick * 16,
                2 => pick * 64,
                _ => RING_BYTES - pick,
            };
            let position = match kind {
                0 => cursor,
                1 => cursor.div_ceil(RING_BYTES) * RING_BYTES,
                _ => cursor.saturating_add(pick).saturating_sub(32_768),
            };
            stamp = stamp.wrapping_add(1).max(1);
            // The worker writes the chunk before it announces it; a chunk
            // refused here is one it must not have been allowed to write.
            let Ok(view) = ring.take(position, length) else {
                continue;
            };
            let end = position + length;
            assert!(length > 0 && length <= RING_BYTES, "length {length}");
            assert!(
                position % RING_BYTES + length <= RING_BYTES,
                "{position}..{end} wraps"
            );
            assert_eq!(view.len() as u64, length);
            for &(start, other_end, _, _) in &held {
                assert!(
                    end <= start || other_end <= position,
                    "{position}..{end} overlaps held {start}..{other_end}"
                );
                // Equal positions modulo the ring are the same bytes.
                let (a, b) = (position % RING_BYTES, start % RING_BYTES);
                let (a_end, b_end) = (a + length, b + (other_end - start));
                assert!(
                    a_end <= b || b_end <= a,
                    "{position}..{end} shares bytes with held {start}..{other_end}"
                );
            }
            let offset = (HEADER_BYTES + position % RING_BYTES) as usize;
            // SAFETY: the harness plays the worker, writing the chunk it
            // was just allowed to; the assertions above put it in the data
            // region, apart from every chunk still held.
            unsafe {
                *ring.base.add(offset) = stamp;
                *ring.base.add(offset + length as usize - 1) = stamp;
            }
            let released = u64::from_le(ring.released_cell().load(Ordering::Acquire));
            for &(start, _, _, _) in &held {
                assert!(released <= start, "released {released} past held {start}");
            }
            held.push((position, end, view, stamp));
            cursor = end;
        }
        for (start, end, view, mark) in held {
            assert!(intact(&view, mark), "{start}..{end} was overwritten");
        }
        // Everything is released again, so the next input starts clean.
        let state = ring.state.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(state.released, state.next, "a released ring keeps nothing");
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn ring() -> Arc<StreamRing> {
            let mut command = Command::new("true");
            StreamRing::attach(&mut command).expect("memfd ring")
        }

        fn write(ring: &StreamRing, position: u64, bytes: &[u8]) {
            let offset = (HEADER_BYTES + position % RING_BYTES) as usize;
            // SAFETY: a test writing into its own mapping.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ring.base.add(offset), bytes.len());
            }
        }

        #[test]
        fn chunks_come_back_as_views_and_release_in_order() {
            let ring = ring();
            write(&ring, 0, b"hello");
            let first = ring.take(0, 5).unwrap();
            assert_eq!(first, "hello");
            write(&ring, 5, b"world");
            let second = ring.take(5, 5).unwrap();
            assert_eq!(second, "world");
            // Out of order: nothing is released until the first is done.
            drop(second);
            assert_eq!(ring.released_cell().load(Ordering::Acquire), 0);
            drop(first);
            assert_eq!(
                u64::from_le(ring.released_cell().load(Ordering::Acquire)),
                10
            );
        }

        #[test]
        fn a_chunk_that_would_wrap_starts_at_the_next_turn() {
            let ring = ring();
            let near_end = RING_BYTES - 3;
            let filler = ring.take(0, near_end).unwrap();
            drop(filler);
            // Crossing the end is refused; the next turn is accepted.
            assert!(ring.take(near_end, 8).is_err());
            write(&ring, RING_BYTES, b"turned");
            let turned = ring.take(RING_BYTES, 6).unwrap();
            assert_eq!(turned, "turned");
            // The skipped tail counts as released.
            assert_eq!(
                u64::from_le(ring.released_cell().load(Ordering::Acquire)),
                RING_BYTES
            );
            drop(turned);
            assert_eq!(
                u64::from_le(ring.released_cell().load(Ordering::Acquire)),
                RING_BYTES + 6
            );
        }

        #[test]
        fn the_worker_cannot_resize_the_ring_file() {
            use std::os::unix::fs::FileExt;
            let ring = ring();
            let child = ring
                .child
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .try_clone()
                .unwrap();
            // A shrunk file would turn a read of a held chunk into SIGBUS.
            assert!(child.set_len(0).is_err(), "shrinking must be refused");
            assert!(child.set_len(1 << 30).is_err(), "growing must be refused");
            // Writing inside the file, as the worker does, still works.
            child.write_all_at(b"sealed", HEADER_BYTES).unwrap();
            let view = ring.take(0, 6).unwrap();
            assert_eq!(view, "sealed");
        }

        #[test]
        fn the_fuzz_harness_accepts_claims_and_checks_them() {
            // Claims at the continuing position, a drop, a turn, a refused
            // claim over held data and a large one.
            fuzz_claims(&[
                0, 0, 5, 0, 0, 9, 3, 0, 0, 1, 0, 3, 2, 0x80, 0, 12, 0, 0, 0, 1, 0,
            ]);
            fuzz_claims(&[12, 0, 1, 0, 0, 4, 3, 0, 1, 3, 0, 0, 1, 0, 2]);
        }

        #[test]
        fn claims_over_data_in_use_or_out_of_place_are_refused() {
            let ring = ring();
            let held = ring.take(0, RING_BYTES / 2).unwrap();
            let held_too = ring.take(RING_BYTES / 2, RING_BYTES / 2).unwrap();
            // The next turn would overwrite data still held.
            assert!(ring.take(RING_BYTES, 1).is_err());
            assert!(ring.take(5, 1).is_err(), "not where the ring continues");
            assert!(ring.take(RING_BYTES, 0).is_err(), "empty");
            drop(held);
            drop(held_too);
            assert!(ring.take(RING_BYTES, 1).is_ok());
        }
    }
}

/// Linux gives a pipe 64 KiB. A response frame larger than that cannot be
/// written in one go: the worker blocks until Hamster has read the first
/// part, and each round costs two wake-ups. An 81 KB Laravel page spent
/// about 100 µs in that write at one connection, more than the rest of the
/// encoding together. The worker's stdout is raised to
/// [`pipe_capacity::BYTES`] so most pages leave PHP in one `write`. Its stdin
/// gets the same size for the other direction: a 1 MiB request body took
/// about 19 writes into the default pipe, each waiting for PHP to drain it,
/// and about 6 into this one (doc/BENCHMARKS.md, 2026-12-14).
///
/// Best effort: an unprivileged user past `/proc/sys/fs/pipe-user-pages-soft`
/// gets `EPERM`, and the pipe keeps its default size. The size is kept small
/// because the kernel charges it to the user whether or not it is used.
#[cfg(target_os = "linux")]
mod pipe_capacity {
    use std::{ffi::c_int, os::fd::AsRawFd};

    pub(super) const BYTES: c_int = 256 * 1024;
    const F_SETPIPE_SZ: c_int = 1031;

    unsafe extern "C" {
        fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    }

    pub(super) fn grow(pipe: &impl AsRawFd) -> Option<usize> {
        // SAFETY: `fcntl` on a descriptor this process owns, with an integer
        // argument; on failure it returns -1 and changes nothing.
        let capacity = unsafe { fcntl(pipe.as_raw_fd(), F_SETPIPE_SZ, BYTES) };
        usize::try_from(capacity).ok()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn grows_a_pipe_to_at_least_the_requested_size() {
            let (reader, _writer) = std::io::pipe().expect("pipe");
            let capacity = super::grow(&reader).expect("F_SETPIPE_SZ");
            assert!(capacity >= super::BYTES as usize, "{capacity}");
        }
    }
}
