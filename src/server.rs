use std::{
    collections::BTreeMap,
    fmt,
    future::{Future, poll_fn},
    io,
    net::SocketAddr,
    sync::Arc,
    task::Poll,
};

use hyper::{body::Body as _, server::conn::http1, service::Service as _};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::time::{Instant, timeout};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};

use crate::{
    access_log::{AccessLog, MaybeObserved, event},
    admin::{AdminState, Settings as AdminSettings},
    config::{HttpLimits, PhpPoolsError, RuntimeConfig},
    connection_room::{self, FullNotice, Room},
    http2::{ActiveBody, ActiveGuard, Activity},
    lingering_close::{CloseSignals, LingeringClose},
    metrics::ServerMetrics,
    php_sizing::{MEMORY_LIMIT_ENV, OPCACHE_ENV, PhpSettings, WORKERS_ENV, ask_php},
    request_body::RequestBody,
    router::HostRouter,
    tls::{CertificateScope, TlsListener},
    transport::{ConnectionInfo, Scheme, TransportInfo},
    write_progress::WriteProgressTimeout,
};

/// A listener that could not be bound, named by its key and address, so an
/// operator sees which one ("Address already in use" alone does not say).
/// The error's kind is kept for callers that match on it.
fn listen_error(key: &str, address: SocketAddr, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot listen on {address} ({key}): {error}"),
    )
}

#[derive(Debug)]
pub enum ServerError {
    Io(io::Error),
    #[cfg(windows)]
    ChildContainment(Arc<crate::windows_child_containment::ContainmentError>),
    Worker(PhpPoolsError),
    IoWithWorkerCleanup {
        source: io::Error,
        cleanup: PhpPoolsError,
    },
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "server I/O: {error}"),
            #[cfg(windows)]
            Self::ChildContainment(error) => {
                write!(formatter, "Windows PHP child containment: {error}")
            }
            Self::Worker(error) => write!(formatter, "{error}"),
            Self::IoWithWorkerCleanup { source, cleanup } => write!(
                formatter,
                "server I/O: {source}; additional worker cleanup failure: {cleanup}"
            ),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            #[cfg(windows)]
            Self::ChildContainment(error) => Some(error.as_ref()),
            Self::Worker(error) => Some(error),
            Self::IoWithWorkerCleanup { source, .. } => Some(source),
        }
    }
}

impl From<io::Error> for ServerError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PhpPoolsError> for ServerError {
    fn from(error: PhpPoolsError) -> Self {
        Self::Worker(error)
    }
}

pub async fn run(config: Arc<RuntimeConfig>) -> Result<(), ServerError> {
    let open_files = crate::open_files::raise();
    crate::memory_return::watch();
    // Before anything that can start a child process: an inherited descriptor
    // is inheritable until it is taken.
    let mut inherited = crate::listen_fds::Inherited::take();
    // Generation 1 is what starts; a reload publishes into this holder, and
    // every later reader takes the generation that is current for it.
    let generations = Generations::new(Arc::clone(&config));
    // Reported by the control endpoint's `status`, so it is taken before any
    // startup work rather than when the endpoint happens to be bound.
    #[cfg(windows)]
    let started = std::time::Instant::now();
    #[cfg(windows)]
    if !config.php_workers().is_empty() {
        crate::windows_child_containment::establish().map_err(ServerError::ChildContainment)?;
    }

    // The operational log first, so every line after this one is written
    // where and how the operator asked.
    if let Some(settings) = config.log() {
        crate::oplog::install(settings).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot open server.log.path {}: {error}",
                    settings
                        .path()
                        .map_or_else(String::new, |path| path.display().to_string())
                ),
            )
        })?;
        log_info!("Server log {}", settings.description());
    }
    if let Some(settings) = config.request_id() {
        log_info!("Request identifiers: {}", settings.description());
    }
    warn_request_id(&config);
    if let Some(limit) = open_files {
        report_open_files(limit, config.http_limits().max_connections());
    }
    #[cfg(unix)]
    warn_unsafe_runtime_permissions(&config);

    // Started before any worker or listener: a log target that cannot be
    // written is a startup failure, not something an operator discovers under
    // load. Absent configuration means no queue and no writer task at all.
    let (access_log, log_writer) = match config.access_log() {
        None => (None, None),
        Some(settings) => {
            let (log, writer) = crate::access_log::start(settings)?;
            log_info!(
                "Access log writing to {} (queue {}, query {}, rotation {})",
                settings.target_description(),
                settings.queue_capacity(),
                if settings.include_query() {
                    "included"
                } else {
                    "omitted"
                },
                settings.rotation_description()
            );
            crate::access_log::install_lifecycle(&log);
            lifecycle!(
                event::STARTED,
                "pid" = std::process::id(),
                "generation" = config.generation(),
                "version" = crate::config::VERSION,
                "build" = crate::config::BUILD_STAMP,
            );
            (Some(log), Some(writer))
        }
    };

    // Counters exist only when something reads them, so a server with no
    // administrative listener pays nothing per request.
    let (metrics, admin_listener) = match config.admin() {
        None => (None, None),
        Some(settings) => {
            let listener = crate::admin::bind(settings)
                .await
                .map_err(|error| admin_bind_error(settings, error))?;
            (Some(ServerMetrics::new()), Some((settings, listener)))
        }
    };

    // Asked beside the boot, so the report costs no start-up time. Workers
    // come first: on Windows that is what contains every child process.
    let (workers, php_settings) = tokio::join!(config.start_workers(), ask_php(&config));
    report_php_settings(&config, &php_settings);
    let workers = match workers {
        Ok(workers) => workers,
        Err(mut startup_error) => {
            // start_workers rolls back pools that completed startup. This
            // second convergence is intentional: the top-level owner must
            // still attempt every pool, including the pool that failed and
            // pools not yet reached, before it returns without a listener.
            if let Err(cleanup_error) = config.shutdown_workers().await {
                startup_error.append(cleanup_error);
            }
            return Err(ServerError::Worker(startup_error));
        }
    };
    for worker in workers {
        log_info!(
            "PHP worker pool {} worker {} ready after {:.3} ms",
            worker.label,
            worker.pid,
            worker.elapsed.as_secs_f64() * 1_000.0
        );
        lifecycle!(
            event::WORKER_READY,
            "pool" = worker.label.to_string(),
            "pid" = worker.pid,
            "startup_ms" = worker.elapsed.as_secs_f64() * 1_000.0,
        );
    }
    for upstream in config.upstreams() {
        // The address was resolved once during configuration and is never
        // re-resolved, so it is printed where the operator will look for it.
        match upstream.health() {
            None => log_info!(
                "Proxy upstream {} -> http://{}",
                upstream.label(),
                upstream.address()
            ),
            Some(health) => log_info!(
                "Proxy upstream {} -> http://{} (health check GET {} every {} s)",
                upstream.label(),
                upstream.address(),
                health.path,
                health.interval.as_secs()
            ),
        }
        // A reload carries members and never creates one, so starting each
        // check here, once, covers the life of the process.
        crate::proxy::start_health_check(upstream);
    }
    for backend in config.fastcgi_backends() {
        // Hamster does not start or supervise these endpoints; saying where
        // it will connect is what lets an operator match them up.
        let servers = backend
            .servers()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        log_info!("FastCGI {} -> {servers}", backend.label());
    }
    // Every listener is bound before any is served, so a failure to bind the
    // second one never leaves the first serving on its own.
    let mut listeners = Vec::with_capacity(2);
    let addresses: Vec<_> = config
        .listen_address()
        .into_iter()
        .chain(config.tls().map(|tls| tls.address()))
        .collect();
    inherited.release_all_but(&addresses);
    if let Some(address) = config.listen_address() {
        match inherited.bind(address).await {
            Ok(socket) => listeners.push(Listener::cleartext(socket)),
            Err(error) => {
                let error = listen_error("server.listen", address, error);
                return Err(stop_workers_after(&config, error).await);
            }
        }
    }
    if let Some(tls) = config.tls() {
        match inherited.bind(tls.address()).await {
            Ok(socket) => listeners.push(Listener::tls(socket, Arc::clone(tls))),
            Err(error) => {
                let error = listen_error("server.tls.listen", tls.address(), error);
                return Err(stop_workers_after(&config, error).await);
            }
        }
        if tls.http3() {
            let transport = Arc::new(crate::http3::transport(&config.http_limits()));
            if let Err(error) = tls.bind_http3(transport) {
                let error = io::Error::new(
                    error.kind(),
                    format!("cannot bind HTTP/3 (UDP) on {}: {error}", tls.address()),
                );
                return Err(stop_workers_after(&config, error).await);
            }
        }
    }
    // From here on a restart, or a crash, leaves the sockets open in systemd's
    // hands when the unit has a descriptor store (doc/LINUX_PACKAGING.md).
    for listener in &listeners {
        crate::listen_fds::keep(&listener.socket);
    }
    let console_shutdown = match shutdown_signal() {
        Ok(shutdown) => shutdown,
        Err(error) => return Err(stop_workers_after(&config, error).await),
    };
    // Finish fallible signal setup before starting administrative tasks. A
    // later startup error must not leave a control task owning the config.
    let reload: Option<SignalTask> = match config.tls() {
        Some(tls) => match certificate_reload_signal(Arc::clone(tls)) {
            Ok(reload) => Some(Box::pin(reload)),
            Err(error) => return Err(stop_workers_after(&config, error).await),
        },
        None => match hangup_without_certificates() {
            Ok(ignore) => ignore,
            Err(error) => return Err(stop_workers_after(&config, error).await),
        },
    };
    // A control `stop` must reach the same graceful path as Ctrl+C, so the two
    // triggers are merged into the one future `serve_listeners` already takes.
    // The endpoint is bound before serving: a name already in use is a startup
    // failure, not something discovered when an operator first needs it.
    let (stop_tx, mut stop_rx) = mpsc::channel::<()>(1);
    // Read by the control endpoint's `status` and by the administrative
    // `/ready`. Both keep answering while connections drain, so a health poll
    // during a stop must be able to see that the stop is deliberate.
    let draining = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Annotated because the only assignment is Windows-only; without this the
    // type could not be inferred on other targets.
    let mut control_task: Option<(oneshot::Sender<()>, tokio::task::JoinHandle<()>)> = None;
    #[cfg(windows)]
    if let Some(name) = config.control_name() {
        match crate::control::ControlListener::bind(name) {
            Ok(listener) => {
                log_info!("Control endpoint listening on {}", listener.path());
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                control_task = Some((
                    shutdown_tx,
                    tokio::spawn(listener.serve(
                        Arc::clone(&generations),
                        started,
                        Arc::clone(&draining),
                        access_log.clone(),
                        stop_tx.clone(),
                        shutdown_rx,
                    )),
                ));
            }
            Err(error) => return Err(stop_workers_after(&config, error).await),
        }
    }
    let drain_flag = Arc::clone(&draining);
    let shutdown = async move {
        // The sender is held here for the lifetime of the wait. Dropping it
        // would close the channel, `recv` would return `None` at once, and a
        // server with no control endpoint would shut down the moment it
        // started serving.
        let _stop_tx = stop_tx;
        let trigger = tokio::select! {
            signal = console_shutdown => signal,
            _ = stop_rx.recv() => {
                log_info!("Control endpoint requested shutdown");
                "control"
            }
        };
        lifecycle!(event::DRAINING, "trigger" = trigger);
        // Set before the graceful drain starts, so the first `status` or
        // `/ready` that can observe a drain already reports it.
        drain_flag.store(true, std::sync::atomic::Ordering::Release);
        crate::sd_notify::stopping();
    };
    let mut reload_task = reload.map(tokio::spawn);
    // Off Windows this is the only way to ask for a configuration reload, so
    // a failure to install it is a startup failure rather than a server that
    // silently cannot be reloaded.
    #[cfg(not(windows))]
    let mut configuration_reload_task = match configuration_reload_signal(Arc::clone(&generations))
    {
        Ok(task) => Some(tokio::spawn(task)),
        Err(error) => return Err(stop_workers_after(&config, error).await),
    };
    #[cfg(not(windows))]
    let mut worker_reload_task = match worker_reload_signal(Arc::clone(&generations)) {
        Ok(task) => Some(tokio::spawn(task)),
        Err(error) => return Err(stop_workers_after(&config, error).await),
    };
    // Printed once at startup, beside the other readiness lines. A refused
    // request is only explainable if the operator can see what the ceiling was
    // set to, and a configured limit is not something a running server should
    // have to be asked for.
    match config.http_limits().max_body_memory() {
        0 => log_info!("Request body memory budget disabled (server.max_body_memory = 0)"),
        limit => log_info!("Request body memory budget {limit} bytes"),
    }
    for listener in &listeners {
        let address = listener.address();
        match &listener.tls {
            None => {
                log_info!("Hamster Wheel listening on http://{address}");
                lifecycle!(
                    event::LISTENER_BOUND,
                    "scheme" = "http",
                    "address" = address.to_string(),
                );
            }
            Some(tls) => {
                log_info!(
                    "Hamster Wheel listening on https://{address} ({} certificate(s), {}, ALPN {}, handshake timeout {} s)",
                    tls.certificates().len(),
                    tls.versions_label(),
                    if tls.http2() {
                        "h2,http/1.1"
                    } else {
                        "http/1.1"
                    },
                    tls.handshake_timeout().as_secs()
                );
                if let Some(endpoint) = tls.http3_endpoint() {
                    log_info!(
                        "Hamster Wheel serving HTTP/3 on udp://{} (QUIC, TLS 1.3, ALPN h3)",
                        endpoint.local_addr().map_or_else(
                            |_| tls.address().to_string(),
                            |address| address.to_string()
                        )
                    );
                }
                // Report the current generation at startup and after reload.
                for certificate in tls.certificates().iter() {
                    log_info!(
                        "TLS certificate {} for {}: valid until {} ({} days)",
                        certificate.field,
                        certificate.names,
                        certificate.not_after,
                        certificate.days_left
                    );
                    if let Some(note) = certificate.note {
                        log_info!("TLS certificate {}: note: {note}", certificate.field);
                    }
                    if certificate.ocsp {
                        log_info!(
                            "TLS certificate {}: OCSP response stapled",
                            certificate.field
                        );
                    }
                }
                log_info!("TLS settings: {}", tls.options_summary());
            }
        }
    }

    // Started after the application listeners are bound and reported, and
    // stopped after they drain: a load balancer must be able to read `/ready`
    // for the whole of a graceful stop.
    let (admin_shutdown, admin_task) = match admin_listener {
        None => (None, None),
        Some((settings, listener)) => {
            log_info!(
                "Admin listener on http://{} serving /health, /ready and /metrics",
                settings.listen()
            );
            if settings.is_public() {
                log_warn!(
                    "Admin listener {} is not a loopback address: health, readiness and metrics are reachable from the network, with no TLS and no authentication",
                    settings.listen()
                );
            }
            let state = Arc::new(AdminState {
                generations: Arc::clone(&generations),
                started: admin_started(),
                draining: Arc::clone(&draining),
                access_log: access_log.clone(),
                metrics: metrics
                    .clone()
                    .expect("counters exist with an admin listener"),
            });
            let (stop_tx, stop_rx) = watch::channel(false);
            (
                Some(stop_tx),
                Some(tokio::spawn(crate::admin::serve(listener, state, stop_rx))),
            )
        }
    };

    // Every listener is bound, every worker pool started and the admin
    // listener answers: this is the point a `Type=notify` unit waits for.
    crate::sd_notify::ready(config.generation());
    let serve_result = serve_listeners(
        listeners,
        Serving::Published(Arc::clone(&generations)),
        access_log.clone(),
        metrics.clone(),
        shutdown,
    )
    .await;
    if let Some(stop_tx) = admin_shutdown {
        let _ = stop_tx.send(true);
    }
    if let Some(task) = admin_task {
        let _ = task.await;
    }
    if let Some(task) = reload_task.take() {
        task.abort();
        let _ = task.await;
    }
    #[cfg(not(windows))]
    if let Some(task) = configuration_reload_task.take() {
        task.abort();
        let _ = task.await;
    }
    #[cfg(not(windows))]
    if let Some(task) = worker_reload_task.take() {
        task.abort();
        let _ = task.await;
    }
    // Accepting another control request after the listeners have stopped would
    // answer for a server that is already going away.
    if let Some((shutdown_tx, task)) = control_task.take() {
        let _ = shutdown_tx.send(());
        let _ = task.await;
    }
    // Every downstream connection, and therefore every active proxy exchange,
    // has ended. Close what remains idle instead of leaving it to process exit.
    for upstream in config.upstreams() {
        upstream.close_idle();
    }
    let shutdown_result = config.shutdown_workers().await;
    let outcome = match (serve_result, shutdown_result) {
        (Ok(()), Ok(())) => {
            log_info!("Hamster Wheel stopped");
            lifecycle!(event::STOPPED, "graceful" = true);
            Ok(())
        }
        (Err(error), Ok(())) => Err(ServerError::Io(error)),
        (Ok(()), Err(error)) => Err(ServerError::Worker(error)),
        (Err(source), Err(cleanup)) => Err(ServerError::IoWithWorkerCleanup { source, cleanup }),
    };
    // Last, because the lines above are the final records this process will
    // produce. Dropping the sink closes the queue, which is what ends the
    // writer; waiting for it is what keeps the last requests served, and the
    // last thing the server did, out of a lost tail.
    drop(access_log);
    if let Some(writer) = log_writer {
        writer.finish().await;
    }
    outcome
}

async fn stop_workers_after(config: &RuntimeConfig, error: io::Error) -> ServerError {
    match config.shutdown_workers().await {
        Ok(()) => ServerError::Io(error),
        Err(cleanup) => ServerError::IoWithWorkerCleanup {
            source: error,
            cleanup,
        },
    }
}

/// A bound socket and what the server does with a connection it accepts:
/// serve HTTP on it directly, or first complete a TLS handshake.
pub struct Listener {
    socket: TcpListener,
    tls: Option<Arc<TlsListener>>,
}

impl Listener {
    pub const fn cleartext(socket: TcpListener) -> Self {
        Self { socket, tls: None }
    }

    pub const fn tls(socket: TcpListener, tls: Arc<TlsListener>) -> Self {
        Self {
            socket,
            tls: Some(tls),
        }
    }

    fn address(&self) -> String {
        self.socket.local_addr().map_or_else(
            |error| format!("<unknown: {error}>"),
            |address| address.to_string(),
        )
    }
}

/// Keeps the active-connection gauge honest however a task ends.
struct ConnectionGuard(Arc<ServerMetrics>);

impl ConnectionGuard {
    fn new(metrics: Arc<ServerMetrics>) -> Self {
        metrics.connection_opened();
        Self(metrics)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.connection_closed();
    }
}

fn admin_started() -> std::time::Instant {
    std::time::Instant::now()
}

fn admin_bind_error(settings: AdminSettings, error: io::Error) -> ServerError {
    ServerError::Io(io::Error::new(
        error.kind(),
        format!(
            "cannot bind the admin listener {}: {error}",
            settings.listen()
        ),
    ))
}

/// The configuration generations this process has served.
///
/// A reload compiles a candidate from the same file the serving generation
/// came from, carrying every resource that owns operating-system state, and
/// publishes it by replacing one pointer. Connections already accepted keep
/// the graph they were accepted under until they end, so a request finishes
/// under the generation that admitted it; connections accepted afterwards see
/// the published one. A refused reload replaces nothing.
pub struct Generations {
    current: std::sync::RwLock<Arc<RuntimeConfig>>,
    /// One reload at a time. Two concurrent reloads could both read the
    /// serving generation and publish over each other, so the second would
    /// silently lose.
    gate: tokio::sync::Mutex<()>,
}

impl Generations {
    pub fn new(config: Arc<RuntimeConfig>) -> Arc<Self> {
        Arc::new(Self {
            current: std::sync::RwLock::new(config),
            gate: tokio::sync::Mutex::new(()),
        })
    }

    /// The generation new connections are served under.
    pub fn current(&self) -> Arc<RuntimeConfig> {
        Arc::clone(
            &self
                .current
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Re-reads the configuration and publishes it, or refuses it.
    ///
    /// On any error the serving generation is untouched, because nothing is
    /// written until a candidate has compiled. The compile itself runs on the
    /// blocking pool: it reads a file and canonicalizes paths, which must not
    /// happen on a runtime worker.
    pub async fn reload(&self) -> Result<Arc<RuntimeConfig>, crate::config::ConfigError> {
        let _gate = self.gate.lock().await;
        let serving = self.current();
        let compiled = tokio::task::spawn_blocking(move || crate::config::reload(&serving))
            .await
            .map_err(|error| {
                crate::config::ConfigError::Reload(format!("the reload task failed: {error}"))
            })??;
        let published = Arc::new(compiled);
        // The log's level is the one part of `[server.log]` a reload may
        // change (the destination and format are refused above).
        if let Some(settings) = published.log() {
            crate::oplog::set_level(settings.level());
        }
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&published);
        warn_request_id(&published);
        Ok(published)
    }
}

/// Where each accepted connection takes its route graph and limits from.
pub enum Serving {
    /// One fixed graph, which is what in-process tests and probes use.
    Fixed(Arc<HostRouter>, HttpLimits),
    /// The generations a reload publishes into.
    Published(Arc<Generations>),
}

impl Serving {
    /// Reads the graph one accepted connection will be served with.
    fn accept(
        &self,
        access_log: Option<Arc<AccessLog>>,
        metrics: Option<Arc<ServerMetrics>>,
        room: Arc<Room>,
    ) -> ServeContext {
        match self {
            Self::Fixed(router, http_limits) => ServeContext {
                router: Arc::clone(router),
                http_limits: *http_limits,
                generation: 1,
                access_log,
                metrics,
                request_id: None,
                alt_svc: None,
                room,
            },
            Self::Published(generations) => {
                let serving = generations.current();
                ServeContext {
                    router: serving.router_arc(),
                    http_limits: serving.http_limits(),
                    generation: serving.generation(),
                    access_log,
                    metrics,
                    request_id: serving.request_id().cloned(),
                    alt_svc: None,
                    room,
                }
            }
        }
    }

    /// The admission bound, which belongs to the accept loop rather than to a
    /// connection and is therefore read once.
    fn max_connections(&self) -> usize {
        match self {
            Self::Fixed(_, http_limits) => http_limits.max_connections(),
            Self::Published(generations) => generations.current().http_limits().max_connections(),
        }
    }
}

/// What every connection served by one accept loop shares.
///
/// These three are cloned per connection and never change for its lifetime.
/// Carrying them as one value keeps the serving functions' signatures about
/// the connection rather than about the server's wiring.
#[derive(Clone)]
struct ServeContext {
    router: Arc<HostRouter>,
    http_limits: HttpLimits,
    /// The generation this connection was accepted under, reported with every
    /// request it serves.
    generation: u64,
    access_log: Option<Arc<AccessLog>>,
    metrics: Option<Arc<ServerMetrics>>,
    /// `[server.request_id]` of the generation this connection was accepted
    /// under.
    request_id: Option<Arc<crate::request_id::Settings>>,
    /// Set by a TLS listener that also serves HTTP/3.
    alt_svc: Option<hyper::header::HeaderValue>,
    /// Asks this connection to end when the server is full and it is idle.
    room: Arc<Room>,
}

/// Serves one cleartext listener. Kept as the entry point every existing
/// integration test and probe uses.
pub async fn serve_with_router<F>(
    listener: TcpListener,
    router: Arc<HostRouter>,
    http_limits: HttpLimits,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()>,
{
    serve_listeners(
        vec![Listener::cleartext(listener)],
        Serving::Fixed(router, http_limits),
        None,
        None,
        shutdown,
    )
    .await
}

/// Serves every listener from one accept loop.
///
/// All listeners share one `max_connections` admission bound and one
/// `JoinSet`: a connection still in its TLS handshake holds a slot exactly as
/// an HTTP connection does, which is what makes the handshake deadline the
/// bound on how long a silent peer can occupy one.
pub async fn serve_listeners<F>(
    listeners: Vec<Listener>,
    serving: Serving,
    access_log: Option<Arc<AccessLog>>,
    metrics: Option<Arc<ServerMetrics>>,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()>,
{
    tokio::pin!(shutdown);

    // Admission is the accept loop's own bound, read once: changing it is a
    // restart-only setting, so it cannot drift under a reload.
    let max_connections = crate::open_files::admissible(serving.max_connections());
    let mut failures = crate::open_files::AcceptFailures::default();
    // Set while the listeners rest after a failed accept. Everything else in
    // the loop goes on, and a connection that ends is what usually helps.
    let mut resume_at: Option<Instant> = None;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut connections = JoinSet::new();
    let mut next_listener = 0;
    // At most one TLS listener exists, so at most one QUIC endpoint.
    let mut quic = listeners.iter().find_map(|listener| {
        let tls = listener.tls.as_ref()?;
        tls.http3_endpoint()
            .map(|endpoint| (endpoint.clone(), Arc::clone(tls)))
    });
    let endpoint = quic.as_ref().map(|(endpoint, _)| endpoint.clone());
    // At `max_connections` one more is accepted and waits here for an idle
    // one to end (`src/connection_room.rs`); the rest stay in the kernel's
    // queue.
    let room = Arc::new(Room::default());
    let mut waiting: Option<(usize, TcpStream, SocketAddr)> = None;
    let mut ask_at = Instant::now();
    let mut full = FullNotice::default();

    loop {
        let has_room = connections.len() < max_connections;
        tokio::select! {
            accept_result = async {
                match waiting.take() {
                    Some(accepted) => Ok(accepted),
                    None => accept_any(&listeners, &mut next_listener).await,
                }
            }, if if waiting.is_some() { has_room } else { resume_at.is_none() } => {
                let (index, stream, peer_addr) = match accept_result {
                    Ok(accepted) if !has_room => {
                        waiting = Some(accepted);
                        ask_at = Instant::now();
                        full.report(max_connections, &room);
                        continue;
                    }
                    Ok(accepted) => accepted,
                    // Either about that one connection or something that
                    // passes, so serving goes on.
                    Err(error) => {
                        resume_at = failures
                            .rest_after("HTTP listener", &error)
                            .map(|rest| Instant::now() + rest);
                        continue;
                    }
                };
                let accepted_at = Instant::now();
                // A response head and a streamed body (a file, for one) are
                // separate writes. Nagle would hold the body until the client
                // acknowledged the head, and the client delays that ACK: 40 ms
                // per keep-alive exchange on Linux.
                let _ = stream.set_nodelay(true);
                let local_addr = match stream.local_addr() {
                    Ok(local_addr) => local_addr,
                    Err(error) => {
                        log_warn!("failed to identify accepted connection: {error}");
                        continue;
                    }
                };
                let transport = TransportInfo::new(peer_addr, local_addr);
                let tls = listeners[index].tls.clone();
                let shutdown_rx = shutdown_rx.clone();
                // Read here, so a connection is served by the generation that
                // was published when it was accepted.
                let context =
                    serving.accept(access_log.clone(), metrics.clone(), Arc::clone(&room));

                connections.spawn(async move {
                    serve_connection(stream, transport, tls, accepted_at, context, shutdown_rx)
                        .await;
                });
            }
            // A QUIC connection holds an admission slot from its first
            // packet, exactly as a TCP connection in its TLS handshake does.
            // At the bound a new one is refused at once (CONNECTION_REFUSED)
            // rather than left waiting: TCP has the kernel's backlog for
            // that, QUIC would buffer its packets in the endpoint.
            incoming = accept_quic(quic.as_ref()) => {
                let Some(incoming) = incoming else {
                    // The endpoint was closed; nothing more will arrive.
                    quic = None;
                    continue;
                };
                if !has_room {
                    // A client that tries again finds a place.
                    room.ask(connections.len());
                    full.report(max_connections, &room);
                    incoming.refuse();
                    continue;
                }
                let accepted_at = Instant::now();
                let tls = quic.as_ref().map(|(_, tls)| Arc::clone(tls)).expect("an endpoint that accepted");
                let shutdown_rx = shutdown_rx.clone();
                let context =
                    serving.accept(access_log.clone(), metrics.clone(), Arc::clone(&room));
                connections.spawn(async move {
                    serve_quic(incoming, tls, accepted_at, context, shutdown_rx).await;
                });
            }
            () = tokio::time::sleep_until(ask_at), if waiting.is_some() && !has_room => {
                room.ask(connections.len());
                ask_at = Instant::now() + connection_room::ASK_AGAIN;
            }
            () = tokio::time::sleep_until(resume_at.unwrap_or_else(Instant::now)), if resume_at.is_some() => {
                resume_at = None;
            }
            join_result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = join_result {
                    log_error!("connection task failed: {error}");
                }
            }
            () = &mut shutdown => break,
        }
    }

    drop(waiting);
    drop(listeners);
    // New QUIC connections are refused from here; established ones drain
    // with the TCP ones below.
    if let Some(endpoint) = &endpoint {
        endpoint.set_server_config(None);
    }
    let _ = shutdown_tx.send(true);

    while let Some(join_result) = connections.join_next().await {
        if let Err(error) = join_result {
            log_error!("connection task failed during shutdown: {error}");
        }
    }

    if let Some(endpoint) = endpoint {
        // Lets each closed connection's CONNECTION_CLOSE reach its peer.
        endpoint.close(0_u32.into(), b"");
        let _ = timeout(std::time::Duration::from_secs(1), endpoint.wait_idle()).await;
    }
    log_info!("HTTP listeners drained");
    lifecycle!(event::LISTENERS_DRAINED);
    Ok(())
}

/// Accepts from whichever listener is ready. The first listener polled
/// rotates, so a flood on one cannot starve the other.
async fn accept_any(
    listeners: &[Listener],
    next: &mut usize,
) -> io::Result<(usize, TcpStream, SocketAddr)> {
    poll_fn(|cx| {
        let count = listeners.len();
        for offset in 0..count {
            let index = (*next + offset) % count;
            if let Poll::Ready(result) = listeners[index].socket.poll_accept(cx) {
                *next = (index + 1) % count;
                return Poll::Ready(result.map(|(stream, peer)| (index, stream, peer)));
            }
        }
        Poll::Pending
    })
    .await
}

/// Waits for the next QUIC connection, or forever when there is no endpoint.
async fn accept_quic(
    quic: Option<&(quinn::Endpoint, Arc<TlsListener>)>,
) -> Option<quinn::Incoming> {
    match quic {
        Some((endpoint, _)) => endpoint.accept().await,
        None => std::future::pending().await,
    }
}

/// One QUIC connection: the handshake under the listener's deadline, then
/// HTTP/3 (`src/http3.rs`).
async fn serve_quic(
    incoming: quinn::Incoming,
    tls: Arc<TlsListener>,
    accepted_at: Instant,
    context: ServeContext,
    mut shutdown: watch::Receiver<bool>,
) {
    let _connection = context.metrics.clone().map(ConnectionGuard::new);
    let deadline = accepted_at + tls.handshake_timeout();
    let room = Arc::clone(&context.room);
    let nothing = Activity::default();
    let accepted = tokio::select! {
        accepted = tls.quic_handshake(incoming, deadline) => accepted,
        () = room.needed_by(&nothing) => None,
        _ = shutdown.wait_for(|stop| *stop) => None,
    };
    let Some((connection, scope)) = accepted else {
        return;
    };
    let local = tls
        .http3_endpoint()
        .and_then(|endpoint| endpoint.local_addr().ok())
        .unwrap_or_else(|| tls.address());
    let transport = TransportInfo::new(connection.remote_address(), local);
    let http_limits = context.http_limits;
    let requests = RequestService::new(
        context,
        ConnectionInfo::new(transport, Scheme::Https),
        Some(scope),
    );
    crate::http3::serve(connection, requests, http_limits, deadline, room, shutdown).await;
}

async fn serve_connection(
    stream: TcpStream,
    transport: TransportInfo,
    tls: Option<Arc<TlsListener>>,
    accepted_at: Instant,
    context: ServeContext,
    shutdown: watch::Receiver<bool>,
) {
    let http_limits = context.http_limits;
    // Counted here rather than in the accept loop so the gauge follows the
    // task that actually holds the connection, including a TLS handshake that
    // never becomes a request.
    let _connection = context.metrics.clone().map(ConnectionGuard::new);
    // The write deadline wraps the socket, beneath TLS. It must observe bytes
    // the kernel accepted, not plaintext rustls buffered: above TLS it would
    // count buffering as progress, and a flush or close_notify stalled on a
    // peer that stopped reading would never time out.
    //
    // Lingering close sits beneath both: it acts only when the connection is
    // shut down with request bytes still unread (`src/lingering_close.rs`).
    let lingering = LingeringClose::new(stream, http_limits.body_read_timeout());
    let close_signals = lingering.signals();
    let stream = WriteProgressTimeout::new(lingering, http_limits.write_progress_timeout());
    let Some(tls) = tls else {
        let connection = ConnectionInfo::new(transport, Scheme::Http);
        serve_http(
            stream,
            connection,
            None,
            false,
            context,
            close_signals,
            shutdown,
        )
        .await;
        return;
    };
    // Boxed so that a cleartext connection's task is not sized for the TLS
    // handshake and stream state it never uses: inline, that state machine
    // measured about 4 KiB more per idle cleartext connection.
    Box::pin(serve_tls(
        stream,
        transport,
        tls,
        accepted_at,
        context,
        close_signals,
        shutdown,
    ))
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn serve_tls(
    stream: WriteProgressTimeout<LingeringClose<TcpStream>>,
    transport: TransportInfo,
    tls: Arc<TlsListener>,
    accepted_at: Instant,
    context: ServeContext,
    close_signals: Arc<CloseSignals>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Total, from accept: no HTTP deadline applies before HTTP exists, and a
    // shutdown cancels the handshake at once because there is no request to
    // drain. Either way the socket and rustls state drop with this future.
    let deadline = accepted_at + tls.handshake_timeout();
    // Until the handshake is done there is nothing in flight.
    let nothing = Activity::default();
    let accepted = tokio::select! {
        accepted = tls.handshake(stream, deadline) => accepted,
        () = context.room.needed_by(&nothing) => None,
        _ = shutdown.wait_for(|stop| *stop) => None,
    };
    if let Some((stream, scope)) = accepted {
        let mut context = context;
        context.alt_svc = tls.alt_svc();
        let connection = ConnectionInfo::new(transport, Scheme::Https);
        // Only an h2 the listener offered can have been selected.
        let http2 = stream.get_ref().1.alpn_protocol() == Some(crate::tls::H2);
        serve_http(
            stream,
            connection,
            Some(scope),
            http2,
            context,
            close_signals,
            shutdown,
        )
        .await;
    }
}

/// Serves one connection made of fuzzer bytes, on the same path a TCP or TLS
/// connection takes after its transport layers (`doc/FUZZING.md`).
#[cfg(feature = "fuzzing")]
pub(crate) async fn serve_fuzz_connection<I>(io: I, config: &RuntimeConfig, http2: bool)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let context = ServeContext {
        router: config.router_arc(),
        http_limits: config.http_limits(),
        generation: 1,
        access_log: None,
        metrics: None,
        request_id: config.request_id().cloned(),
        alt_svc: None,
        room: Arc::default(),
    };
    let transport = TransportInfo::new(
        SocketAddr::from(([127, 0, 0, 1], 40_000)),
        SocketAddr::from(([127, 0, 0, 1], 8_080)),
    );
    let (_shutdown_tx, shutdown) = watch::channel(false);
    serve_http(
        io,
        ConnectionInfo::new(transport, Scheme::Http),
        None,
        http2,
        context,
        Arc::new(CloseSignals::default()),
        shutdown,
    )
    .await;
}

/// What every request on one connection is served with, whichever protocol
/// carries it: HTTP/1.1 and HTTP/2 through hyper, HTTP/3 through h3.
#[derive(Clone)]
pub(crate) struct RequestService {
    router: Arc<HostRouter>,
    body_read_timeout: std::time::Duration,
    generation: u64,
    access_log: Option<Arc<AccessLog>>,
    metrics: Option<Arc<ServerMetrics>>,
    request_id: Option<Arc<crate::request_id::Settings>>,
    connection_info: ConnectionInfo,
    scope: Option<Arc<CertificateScope>>,
    /// `Alt-Svc` advertising HTTP/3 on a TLS listener that serves it.
    alt_svc: Option<hyper::header::HeaderValue>,
}

impl RequestService {
    fn new(
        context: ServeContext,
        connection_info: ConnectionInfo,
        scope: Option<Arc<CertificateScope>>,
    ) -> Self {
        Self {
            router: context.router,
            body_read_timeout: context.http_limits.body_read_timeout(),
            generation: context.generation,
            access_log: context.access_log,
            metrics: context.metrics,
            request_id: context.request_id,
            connection_info,
            scope,
            alt_svc: context.alt_svc,
        }
    }

    /// Routes and serves one request. Everything that must see the request
    /// as the client sent it (the request id, the access log's start) is
    /// taken before the handler runs.
    pub(crate) fn call(
        &self,
        mut request: hyper::Request<RequestBody>,
        in_flight: Option<ActiveGuard>,
    ) -> impl Future<Output = Result<hyper::Response<MaybeObserved>, std::convert::Infallible>>
    + Send
    + use<> {
        // Made before routing, so every backend sees it as a header.
        let assigned = self.request_id.as_ref().map(|settings| {
            let value = settings.assign(request.headers_mut());
            if let Some(assigned) = settings.assigned(&value) {
                request.extensions_mut().insert(assigned);
            }
            value
        });
        // After the identifier is set, so another spelling of it goes too.
        crate::header_names::drop_other_spellings(request.headers_mut());
        let echo = self
            .request_id
            .as_ref()
            .filter(|settings| settings.response_header())
            .map(|settings| settings.header().clone())
            .zip(assigned.clone());
        let router = Arc::clone(&self.router);
        let scope = self.scope.clone();
        let connection_info = self.connection_info;
        let body_read_timeout = self.body_read_timeout;
        let alt_svc = self.alt_svc.clone();
        // Taken before the handler runs so the record measures the whole
        // request, and so a handler cannot change what was asked for.
        let started = std::time::Instant::now();
        let start = self.access_log.as_ref().map(|log| {
            log.begin(&request, connection_info, self.generation)
                .with_request_id(assigned.as_ref())
        });
        let access_log = self.access_log.clone();
        let metrics = self.metrics.clone();
        async move {
            let served: Result<_, std::convert::Infallible> = router
                .serve(
                    request,
                    connection_info,
                    body_read_timeout,
                    scope.as_deref(),
                )
                .await;
            let Ok(mut response) = served;
            if let Some((name, value)) = echo {
                response.headers_mut().insert(name, value);
            }
            if let Some(value) = alt_svc {
                response.headers_mut().insert(hyper::header::ALT_SVC, value);
            }
            Ok(MaybeObserved::wrap(
                started,
                access_log.as_ref(),
                start,
                metrics.as_ref(),
                response,
                in_flight,
            ))
        }
    }
}

/// Serves one HTTP/3 connection over the fuzzer's in-memory transport, on
/// the same `RequestService` and h3 loop a QUIC connection uses.
#[cfg(feature = "fuzzing")]
pub(crate) async fn serve_fuzz_http3<C>(transport: C, config: &RuntimeConfig)
where
    C: h3::quic::Connection<bytes::Bytes> + Send + 'static,
    C::BidiStream: h3::quic::BidiStream<bytes::Bytes> + Send + 'static,
    <C::BidiStream as h3::quic::BidiStream<bytes::Bytes>>::SendStream: Send + 'static,
    <C::BidiStream as h3::quic::BidiStream<bytes::Bytes>>::RecvStream: Send + 'static,
{
    let context = ServeContext {
        router: config.router_arc(),
        http_limits: config.http_limits(),
        generation: 1,
        access_log: None,
        metrics: None,
        request_id: config.request_id().cloned(),
        alt_svc: None,
        room: Arc::default(),
    };
    let peer = SocketAddr::from(([127, 0, 0, 1], 40_000));
    let transport_info = TransportInfo::new(peer, SocketAddr::from(([127, 0, 0, 1], 8_443)));
    let http_limits = context.http_limits;
    let requests = RequestService::new(
        context,
        ConnectionInfo::new(transport_info, Scheme::Https),
        None,
    );
    let (_shutdown_tx, shutdown) = watch::channel(false);
    crate::http3::serve_transport(
        transport,
        requests,
        http_limits,
        Instant::now() + std::time::Duration::from_secs(5),
        Arc::default(),
        shutdown,
    )
    .await;
}

/// The one HTTP serving path. Cleartext and TLS converge here. Handlers know
/// which through the trusted scheme only; the router additionally receives the
/// presented certificate's scope, which limits the hosts a TLS connection may
/// be served for.
async fn serve_http<I>(
    io: I,
    connection_info: ConnectionInfo,
    scope: Option<Arc<CertificateScope>>,
    http2: bool,
    context: ServeContext,
    close_signals: Arc<CloseSignals>,
    mut shutdown: watch::Receiver<bool>,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let http_limits = context.http_limits;
    let transport = connection_info.transport();
    let request_signals = Arc::clone(&close_signals);
    // Only HTTP/1.1 can switch protocols on the connection itself.
    let tunnels = (!http2).then(crate::tunnel::TunnelSlot::default);
    let request_tunnels = tunnels.clone();
    let room = Arc::clone(&context.room);
    let requests = RequestService::new(context, connection_info, scope);
    let activity = Arc::new(Activity::default());
    // HTTP/2 counts its streams below, where their bodies are wrapped anyway.
    let requests_in_flight = (!http2).then(|| Arc::clone(&activity));
    let service =
        hyper::service::service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
            // Whether this request may leave body bytes unread when the
            // connection closes; see `LingeringClose`.
            request_signals.request_declared_body(!request.body().is_end_stream());
            // Only a request that asks to switch protocols can use the slot,
            // and the first extension allocates a map, so every other request
            // goes without it.
            if let Some(slot) = &request_tunnels
                && request.headers().contains_key(hyper::header::UPGRADE)
            {
                request.extensions_mut().insert(slot.clone());
            }
            // Returned as is: wrapping it in another future would copy the
            // whole request state once more per request.
            requests.call(
                request.map(RequestBody::Hyper),
                requests_in_flight.as_ref().map(Activity::begin),
            )
        });
    if http2 {
        let streams = Arc::clone(&activity);
        let service =
            hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                let guard = streams.begin();
                let response = service.call(request);
                async move {
                    response.await.map(|response| {
                        response.map(|mut body| {
                            body.share_connection(guard.connection());
                            ActiveBody::new(body, guard)
                        })
                    })
                }
            });
        let connection =
            crate::http2::builder(&http_limits).serve_connection(TokioIo::new(io), service);
        tokio::pin!(connection);
        // The header deadline is HTTP/1.1's idle limit; HTTP/2 applies the
        // same interval to a connection with nothing in flight.
        let period = http_limits.header_read_timeout();
        tokio::select! {
                    result = &mut connection => {
                        if let Err(error) = result && should_report_connection_error(&error) {
                            log_warn!(
                                "failed to serve connection from {} to {}: {error}",
                                transport.peer_addr(),
                                transport.local_addr()
                            );
                        }
                    }
                    // A client that grants no flow-control window, or stops reading,
                    // leaves a response with nothing to write, so the socket write
                    // deadline beneath never arms. Drop the connection after the same
                    // interval of zero progress, as HTTP/1.1's write deadline does.
                    () = activity.stalled(http_limits.write_progress_timeout()) => {}
                    () = room.needed_by(&activity) => {
                        connection.as_mut().graceful_shutdown();
                        connection_room::leave(connection.as_mut(), connection_room::LEAVE_AFTER_GOODBYE)
        .await;
                    }
                    close = async {
                        tokio::select! {
                            () = activity.idle(period) => true,
                            stopped = shutdown.wait_for(|stop| *stop) => {
                                if stopped.is_ok() {
                                    close_signals.server_stopping();
                                }
                                stopped.is_ok()
                            }
                        }
                    } => {
                        if close {
                            // GOAWAY: no new streams; streams in flight finish within
                            // the same bounded drain HTTP/1.1 uses.
                            connection.as_mut().graceful_shutdown();
                            if let Ok(Err(error)) = timeout(period, connection.as_mut()).await
                                && should_report_connection_error(&error)
                            {
                                log_debug!(
                                    "failed to gracefully close connection from {} to {}: {error}",
                                    transport.peer_addr(),
                                    transport.local_addr()
                                );
                            }
                        }
                    }
                }
        return;
    }
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(http_limits.header_read_timeout())
        .max_buf_size(http_limits.http1_max_buffer_size());
    // Upgrades are only ever completed by a handler that asked for them (the
    // proxy's WebSocket relay); any other 101 closes the connection.
    let connection = builder
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades();
    tokio::pin!(connection);

    tokio::select! {
            result = &mut connection => {
                if let Err(error) = result && should_report_connection_error(&error) {
                    log_warn!(
                        "failed to serve connection from {} to {}: {error}",
                        transport.peer_addr(),
                        transport.local_addr()
                    );
                }
            }
            () = room.needed_by(&activity) => {
                connection.as_mut().graceful_shutdown();
                connection_room::leave(connection.as_mut(), connection_room::LEAVE_AFTER_WRITING)
    .await;
            }
            // `wait_for` also sees a stop signalled before this connection began
            // serving, for example while its TLS handshake was completing.
            stopped = async { shutdown.wait_for(|stop| *stop).await.is_ok() } => {
                if stopped {
                    close_signals.server_stopping();
                    connection.as_mut().graceful_shutdown();
                    // Graceful shutdown stops accepting another request but a peer
                    // that no longer reads a streaming response can otherwise hold
                    // this connection task, its file handle, and process shutdown
                    // forever. The ordinary header deadline is the connection's
                    // existing maximum idle lifetime; use the same finite interval
                    // to drain, then drop the connection and response body. Dropping
                    // an HTTP future still cannot cancel or replay an owned worker
                    // transaction; the pool's cancellation contract remains the
                    // authority for application work.
                    if let Ok(Err(error)) = timeout(
                        http_limits.header_read_timeout(),
                        connection.as_mut(),
                    )
                    .await
                        && should_report_connection_error(&error)
                    {
                        log_debug!(
                            "failed to gracefully close connection from {} to {}: {error}",
                            transport.peer_addr(),
                            transport.local_addr()
                        );
                    }
                }
            }
        }
    // A switched protocol carries on, on this task, so the socket stays
    // counted until it closes. A stop ends it at once: a tunnel has no
    // request boundary to drain to, and WebSocket clients reconnect.
    if let Some(tunnel) = tunnels.as_ref().and_then(crate::tunnel::TunnelSlot::take) {
        tokio::select! {
            () = tunnel => {}
            _ = shutdown.wait_for(|stop| *stop) => {}
        }
    }
}

pub(crate) fn should_report_connection_error(error: &hyper::Error) -> bool {
    // These are controlled by the remote peer and are expected admission
    // outcomes. Synchronously logging every one would turn malformed traffic
    // into a stderr backpressure path.
    !(error.is_parse()
        || error.is_timeout()
        || error_chain_has_io_kind(error, io::ErrorKind::TimedOut)
        || error.is_incomplete_message()
        || error.is_closed()
        || error.is_canceled()
        // TLS only: a peer that closes without close_notify, which browsers
        // routinely do on idle keep-alive connections, and a malformed or
        // undecryptable record. Both are peer-controlled.
        || error_chain_has_io_kind(error, io::ErrorKind::UnexpectedEof)
        || error_chain_has_io_kind(error, io::ErrorKind::InvalidData)
        // A client that reset the connection or left before its answer was
        // written: reading, writing and, over TLS, ending the connection
        // (close_notify) all find out this way.
        || peer_is_gone(error)
        // HTTP/2: the peer broke the protocol (h2 detected it and sent
        // GOAWAY) or sent its own GOAWAY or reset with an error.
        || h2_error_is_the_peers(error))
}

fn h2_error_is_the_peers(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(error) = error.downcast_ref::<h2::Error>() {
            return error.is_remote() || error.is_library();
        }
        current = error.source();
    }
    false
}

fn peer_is_gone(error: &hyper::Error) -> bool {
    [
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::NotConnected,
    ]
    .into_iter()
    .any(|kind| error_chain_has_io_kind(error, kind))
}

pub(crate) fn error_chain_has_io_kind(
    error: &(dyn std::error::Error + 'static),
    kind: io::ErrorKind,
) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == kind)
        {
            return true;
        }
        current = error.source();
    }
    false
}

#[cfg(windows)]
/// The console event that starts a graceful drain, and what to call it.
fn shutdown_signal() -> io::Result<impl Future<Output = &'static str>> {
    let mut signal = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        let _ = signal.recv().await;
        "console"
    })
}

#[cfg(windows)]
fn certificate_reload_signal(tls: Arc<TlsListener>) -> io::Result<impl Future<Output = ()>> {
    let mut signal = tokio::signal::windows::ctrl_break()?;
    Ok(async move {
        while signal.recv().await.is_some() {
            report_certificate_reload(&tls).await;
        }
    })
}

#[cfg(not(windows))]
fn certificate_reload_signal(tls: Arc<TlsListener>) -> io::Result<impl Future<Output = ()>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    Ok(async move {
        while signal.recv().await.is_some() {
            report_certificate_reload(&tls).await;
        }
    })
}

/// A signal handler task, boxed so the TLS and non-TLS cases share one slot.
type SignalTask = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// Keeps SIGHUP from stopping a server that has no certificates to reload.
///
/// SIGHUP's default action terminates the process at once: no drain, and
/// under systemd a clean-looking exit that `Restart=on-failure` does not
/// restart. Operators and log rotation tools send it expecting a reload, so a
/// server without TLS answers it with a log line instead of dying.
#[cfg(not(windows))]
fn hangup_without_certificates() -> io::Result<Option<SignalTask>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    Ok(Some(Box::pin(async move {
        while signal.recv().await.is_some() {
            log_info!(
                "SIGHUP ignored: no TLS listener has certificates to reload (SIGUSR1 reloads the configuration)"
            );
        }
    })))
}

/// Windows is unchanged: Ctrl+Break is only handled where TLS is configured.
#[cfg(windows)]
fn hangup_without_certificates() -> io::Result<Option<SignalTask>> {
    Ok(None)
}

async fn report_certificate_reload(tls: &TlsListener) {
    match tls.reload_certificates().await {
        Ok(reports) => {
            log_info!(
                "TLS certificate reload succeeded ({} certificate(s))",
                reports.len()
            );
            lifecycle!(event::CERTIFICATES_RELOADED, "certificates" = reports.len(),);
            for certificate in reports.iter() {
                log_info!(
                    "TLS certificate {} for {}: valid until {} ({} days)",
                    certificate.field,
                    certificate.names,
                    certificate.not_after,
                    certificate.days_left
                );
                if let Some(note) = certificate.note {
                    log_info!("TLS certificate {}: note: {note}", certificate.field);
                }
            }
        }
        Err(error) => {
            log_error!("TLS certificate reload failed; previous set remains active: {error}");
            lifecycle!(
                event::CERTIFICATE_RELOAD_REFUSED,
                "reason" = error.to_string(),
            );
        }
    }
}

#[cfg(not(windows))]
/// The signals that start a graceful drain, and what to call each one.
///
/// SIGTERM is what `systemctl stop` and `docker stop` send. Without it the
/// default action ended the process: no drain, and requests in flight cut.
/// Handling it is the difference between a supervised stop and a kill.
fn shutdown_signal() -> io::Result<impl Future<Output = &'static str>> {
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => "sigint",
            _ = terminate.recv() => "sigterm",
        }
    })
}

/// Says so when the process may not open enough files for the connections it
/// is configured to serve.
fn report_open_files(limit: crate::open_files::Limit, max_connections: usize) {
    let admitted = crate::open_files::admissible(max_connections);
    if admitted < max_connections {
        log_warn!(
            "this process may open {} files, so it serves at most {admitted} connections at once, not server.max_connections = {max_connections}; others wait. Raise the limit with LimitNOFILE= (systemd), --ulimit nofile= (docker run) or ulimit -Hn",
            limit.now
        );
    } else if limit.now > limit.started_with {
        log_debug!(
            "open file limit raised from {} to {}",
            limit.started_with,
            limit.now
        );
    }
}

/// Says how many workers each PHP pool runs, how much memory each may use,
/// where both came from and how to change them, and whether PHP runs with
/// OPcache and JIT.
fn report_php_settings(config: &RuntimeConfig, php_settings: &BTreeMap<String, PhpSettings>) {
    let mut reported = false;
    for (pool, sizing) in config.php_sizing() {
        let label = pool.label();
        let php = php_settings.get(label);
        log_info!("PHP worker pool {label}: {}", sizing.summary(php));
        for warning in sizing.warnings(php) {
            log_warn!("PHP worker pool {label} {warning}");
        }
        match php.and_then(|php| php.opcache.as_ref()) {
            Some(opcache) => {
                log_info!(
                    "PHP worker pool {label}: {}; {}",
                    opcache.summary(),
                    sizing.opcache_source()
                );
                for warning in opcache
                    .security_warning()
                    .into_iter()
                    .chain(opcache.warning(sizing.opcache, pool.shares_opcache()))
                {
                    log_warn!("PHP worker pool {label} {warning}");
                }
            }
            None => log_info!("PHP worker pool {label}: PHP did not say whether OPcache is on"),
        }
        reported = true;
    }
    if reported {
        log_info!(
            "To change them: {WORKERS_ENV}, {MEMORY_LIMIT_ENV} and {OPCACHE_ENV} in the environment, or workers, memory_limit and opcache under [hosts.locations.php]"
        );
    }
}

/// Reloads the configuration on SIGUSR1.
///
/// SIGHUP keeps its single tested meaning — reload the certificate files
/// transactionally — so an operator rotating a certificate cannot also pick
/// up configuration edits they did not mean to publish. A configuration
/// reload therefore gets its own signal. On Windows the control endpoint's
/// `reload` command does this; off Windows there is no endpoint yet, and this
/// is the only trigger.
#[cfg(not(windows))]
fn configuration_reload_signal(
    generations: Arc<Generations>,
) -> io::Result<impl Future<Output = ()>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
    Ok(async move {
        while signal.recv().await.is_some() {
            report_configuration_reload(&generations).await;
        }
    })
}

/// Replaces the PHP workers on SIGUSR2, so a deployment's new code is served
/// without a restart. `--control reload-workers` does this on Windows.
#[cfg(not(windows))]
fn worker_reload_signal(generations: Arc<Generations>) -> io::Result<impl Future<Output = ()>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined2())?;
    Ok(async move {
        while signal.recv().await.is_some() {
            let config = generations.current();
            if config.php_workers().is_empty() {
                log_info!("SIGUSR2 ignored: no location has PHP workers to reload");
                continue;
            }
            log_info!("Reloading PHP workers");
            config.reload_workers().await;
        }
    })
}

/// Publishes a configuration reload, or reports why it was refused.
///
/// Says the same things the control endpoint's answer says, because an
/// operator reading a log after a signal needs the same facts as one reading
/// a pipe answer: which generation is serving, and why.
#[cfg(not(windows))]
async fn report_configuration_reload(generations: &Generations) {
    let serving = generations.current().generation();
    crate::sd_notify::reloading();
    match generations.reload().await {
        Ok(published) => {
            crate::sd_notify::reloaded(published.generation(), false);
            log_info!(
                "Configuration reload published generation {} (was {serving})",
                published.generation()
            );
            if !published.php_workers().is_empty() {
                log_info!(
                    "PHP workers were kept, with the application code they started with; SIGUSR2 replaces them"
                );
            }
            lifecycle!(
                event::RELOAD_PUBLISHED,
                "generation" = published.generation(),
                "previous_generation" = serving,
            );
        }
        Err(error) => {
            crate::sd_notify::reloaded(serving, true);
            log_error!("Configuration reload refused; generation {serving} still serving: {error}");
            lifecycle!(
                event::RELOAD_REFUSED,
                "reason" = error.to_string(),
                "active_generation" = serving,
            );
        }
    }
}

#[cfg(test)]
mod http3_tests;
#[cfg(test)]
mod tls_tests;

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, path::Path, sync::Arc, time::Duration};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };

    use super::*;
    use crate::body_budget::BodyBudget;
    use crate::router::{Handler, HostRouter, LocationRouter, VirtualHost};

    #[cfg(windows)]
    struct ContainmentFailureReset;

    #[cfg(windows)]
    impl Drop for ContainmentFailureReset {
        fn drop(&mut self) {
            crate::windows_child_containment::force_setup_failure(false);
        }
    }

    #[cfg(windows)]
    fn toml_literal(path: &Path) -> String {
        format!("'{}'", path.display())
    }

    fn transport_router() -> HostRouter {
        let locations = Arc::new(
            LocationRouter::new(Vec::new(), Handler::transport_echo()).expect("valid locations"),
        );
        HostRouter::new(vec![
            VirtualHost::new("127.0.0.1", locations).expect("valid host"),
        ])
        .expect("valid router")
    }

    fn body_router(budget: Arc<BodyBudget>, hold: Option<Duration>) -> HostRouter {
        let locations = Arc::new(
            LocationRouter::new(Vec::new(), Handler::body_echo(budget, hold))
                .expect("valid locations"),
        );
        HostRouter::new(vec![
            VirtualHost::new("127.0.0.1", locations).expect("valid host"),
        ])
        .expect("valid router")
    }

    fn short_file_router(path: Arc<std::path::PathBuf>, declared_length: u64) -> HostRouter {
        let locations = Arc::new(
            LocationRouter::new(
                vec![("/broken", Handler::short_file(path, declared_length))],
                Handler::transport_echo(),
            )
            .expect("valid locations"),
        );
        HostRouter::new(vec![
            VirtualHost::new("127.0.0.1", locations).expect("valid host"),
        ])
        .expect("valid router")
    }

    fn static_router(document_root: Arc<std::path::PathBuf>) -> HostRouter {
        let locations = Arc::new(
            LocationRouter::new(Vec::new(), Handler::static_files(document_root))
                .expect("valid locations"),
        );
        HostRouter::new(vec![
            VirtualHost::new("127.0.0.1", locations).expect("valid host"),
        ])
        .expect("valid router")
    }

    async fn start_test_server(
        http_limits: HttpLimits,
    ) -> (
        std::net::SocketAddr,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(transport_router()),
            http_limits,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        (listen_addr, shutdown_tx, server)
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn php_containment_failure_precedes_worker_spawn_and_listener_bind() {
        // Outside the dynamic range, so no concurrently running test can be
        // given this port and make the final probe connect.
        let address = crate::test_ports::unused_outside_dynamic_range();
        let executable = std::env::current_exe().expect("test executable path");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/php-worker/worker.php");
        let source = format!(
            "[server]\nlisten = \"{address}\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n[hosts.locations.php]\nexecutable = {}\nscript = {}\nworkers = 1\nqueue_capacity = 1\n",
            toml_literal(&executable),
            toml_literal(&script),
        );
        let runtime = Arc::new(
            crate::config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
                .expect("test PHP config should compile"),
        );

        crate::windows_child_containment::force_setup_failure(true);
        let _reset = ContainmentFailureReset;
        let error = run(Arc::clone(&runtime))
            .await
            .expect_err("containment failure must fail server startup");

        assert!(matches!(error, ServerError::ChildContainment(_)));
        assert!(
            error
                .to_string()
                .contains("injected containment setup failure"),
            "{error}"
        );
        assert!(runtime.php_workers()[0].pids().is_empty());
        assert!(
            TcpStream::connect(address).await.is_err(),
            "listener became available after containment setup failed"
        );
    }

    /// Both listeners are bound before either serves: when the HTTPS address
    /// is taken, the cleartext socket that did bind is released again and
    /// `run` fails instead of serving on one listener.
    #[tokio::test]
    async fn a_tls_bind_failure_leaves_no_listener_serving() {
        let pki = crate::tls::test_support::Pki::new("bind-failure");
        let leaf = pki.leaf("localhost", &["localhost"]);
        let occupied = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("occupy");
        let taken = occupied.local_addr().expect("occupied address");
        let cleartext = crate::test_ports::unused_outside_dynamic_range();
        let literal = |path: &Path| format!("'{}'", path.display());
        let source = format!(
            "[server]\nlisten = \"{cleartext}\"\n\n[server.tls]\nlisten = \"{taken}\"\n\n[[server.tls.certificates]]\ncert = {}\nkey = {}\nnames = [\"localhost\"]\n\n[[hosts]]\nname = \"localhost\"\nlocations = [{{ path = \"/\", handler = \"not_found\" }}]\n",
            literal(&leaf.cert),
            literal(&leaf.key),
        );
        let runtime = Arc::new(
            crate::config::compile_str(&source, Path::new(env!("CARGO_MANIFEST_DIR")))
                .expect("the configuration itself is valid"),
        );

        let error = tokio::time::timeout(Duration::from_secs(5), run(runtime))
            .await
            .expect("run returns instead of serving")
            .expect_err("an HTTPS address in use must fail startup");
        assert!(
            matches!(&error, ServerError::Io(io) if io.kind() == io::ErrorKind::AddrInUse),
            "{error}"
        );
        // The message names the listener, not only the system error.
        assert!(error.to_string().contains("(server.tls.listen)"), "{error}");
        assert!(
            TcpStream::connect(cleartext).await.is_err(),
            "the cleartext listener must not be left serving"
        );
        drop(occupied);
    }

    async fn start_body_server(
        http_limits: HttpLimits,
    ) -> (
        std::net::SocketAddr,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(body_router(BodyBudget::disabled(), None)),
            http_limits,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        (listen_addr, shutdown_tx, server)
    }

    async fn connect(listen_addr: std::net::SocketAddr) -> TcpStream {
        TcpStream::connect(listen_addr)
            .await
            .expect("connect client")
    }

    async fn read_response_body(stream: &mut TcpStream) -> String {
        let mut response = Vec::new();
        let header_end = loop {
            if let Some(index) = response.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
            let mut chunk = [0_u8; 512];
            let count = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
                .await
                .expect("response header timeout")
                .expect("read response");
            assert_ne!(count, 0, "connection closed before response headers");
            response.extend_from_slice(&chunk[..count]);
        };

        let headers = std::str::from_utf8(&response[..header_end]).expect("ASCII response headers");
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length").then(|| {
                        value
                            .trim()
                            .parse::<usize>()
                            .expect("numeric content length")
                    })
                })
            })
            .expect("content-length header");

        while response.len() - header_end < content_length {
            let mut chunk = [0_u8; 512];
            let count = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
                .await
                .expect("response body timeout")
                .expect("read response body");
            assert_ne!(count, 0, "connection closed before response body");
            response.extend_from_slice(&chunk[..count]);
        }

        String::from_utf8(response[header_end..header_end + content_length].to_vec())
            .expect("UTF-8 response body")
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

    #[tokio::test]
    async fn carries_actual_socket_identity_across_keep_alive_requests() {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        assert!(listen_addr.ip().is_unspecified());

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(transport_router()),
            HttpLimits::default(),
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        let mut malformed = TcpStream::connect((Ipv4Addr::LOCALHOST, listen_addr.port()))
            .await
            .expect("connect malformed client");
        malformed
            .write_all(b"GET / NOT-HTTP\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write malformed request");
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut discard = [0_u8; 512];
            while malformed.read(&mut discard).await.expect("read close") != 0 {}
        })
        .await
        .expect("malformed connection must be closed");

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, listen_addr.port()))
            .await
            .expect("connect client");
        let peer_addr = client.local_addr().expect("client address");
        let local_addr = client.peer_addr().expect("server address");
        assert!(!local_addr.ip().is_unspecified());
        let expected = format!("peer={peer_addr};local={local_addr};scheme=http");

        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                  Forwarded: for=203.0.113.7\r\n\
                  X-Forwarded-For: 198.51.100.9\r\n\r\n",
            )
            .await
            .expect("write first request");
        let first = read_response_body(&mut client).await;
        assert_eq!(first, expected);
        assert!(!first.contains("203.0.113.7"));
        assert!(!first.contains("198.51.100.9"));

        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                  X-Forwarded-For: 192.0.2.1\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write second request");
        assert_eq!(read_response_body(&mut client).await, expected);
        drop(client);

        let mut clients = JoinSet::new();
        for _ in 0..32 {
            clients.spawn(async move {
                let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, listen_addr.port()))
                    .await
                    .expect("connect concurrent client");
                let peer_addr = client.local_addr().expect("concurrent client address");
                let local_addr = client.peer_addr().expect("concurrent server address");
                client
                    .write_all(
                        b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                          X-Forwarded-For: 203.0.113.200\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("write concurrent request");
                assert_eq!(
                    read_response_body(&mut client).await,
                    format!("peer={peer_addr};local={local_addr};scheme=http")
                );
            });
        }
        while let Some(result) = clients.join_next().await {
            result.expect("join concurrent client");
        }

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    #[tokio::test]
    async fn header_timeout_bounds_partial_and_idle_connections() {
        let limits = HttpLimits::for_test(
            4,
            Duration::from_millis(200),
            Duration::from_secs(1),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) = start_test_server(limits).await;

        let mut partial = connect(listen_addr).await;
        partial
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1")
            .await
            .expect("write partial header");
        let mut byte = [0_u8; 1];
        let count = tokio::time::timeout(Duration::from_secs(1), partial.read(&mut byte))
            .await
            .expect("partial header should time out")
            .expect("read partial connection close");
        assert_eq!(count, 0, "timed-out partial header must close");

        let mut idle = connect(listen_addr).await;
        idle.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write complete request");
        let body = read_response_body(&mut idle).await;
        assert!(body.starts_with("peer="));
        let count = tokio::time::timeout(Duration::from_secs(1), idle.read(&mut byte))
            .await
            .expect("idle keep-alive should time out")
            .expect("read idle connection close");
        assert_eq!(count, 0, "timed-out keep-alive must close");

        let mut healthy = connect(listen_addr).await;
        healthy
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .expect("write recovery request");
        assert!(read_response_body(&mut healthy).await.starts_with("peer="));

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    #[tokio::test]
    async fn connection_limit_pauses_accept_and_shutdown_remains_bounded() {
        // Hyper's graceful shutdown finishes a request head already being read;
        // the header deadline, rather than cancellation of a possible service
        // future, is what bounds this case.
        let limits = HttpLimits::for_test(
            1,
            Duration::from_millis(250),
            Duration::from_secs(1),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) = start_test_server(limits).await;

        let mut first = connect(listen_addr).await;
        first
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write first request");
        assert!(read_response_body(&mut first).await.starts_with("peer="));
        first
            .write_all(b"GET / HTTP/1.1\r\n")
            .await
            .expect("write partial next request");

        let mut queued = connect(listen_addr).await;
        queued
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write queued request");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read_response_body(&mut queued))
                .await
                .is_err(),
            "a second connection must not be dispatched while the slot is owned"
        );

        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), read_response_body(&mut queued))
                .await
                .expect("queued connection should be admitted after a slot is released")
                .starts_with("peer=")
        );
        queued
            .write_all(b"GET / HTTP/1.1\r\n")
            .await
            .expect("write partial request before shutdown");

        shutdown_tx.send(()).expect("signal shutdown");
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("shutdown at the connection limit must be bounded")
            .expect("join server")
            .expect("server result");

        let mut byte = [0_u8; 1];
        let count = queued
            .read(&mut byte)
            .await
            .expect("read graceful shutdown close");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn body_timeout_releases_connection_and_preserves_keep_alive() {
        let limits = HttpLimits::for_test(
            1,
            Duration::from_secs(1),
            Duration::from_millis(300),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) = start_body_server(limits).await;

        let mut slow = connect(listen_addr).await;
        slow.write_all(
            b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Length: 10\r\n\r\n",
        )
        .await
        .expect("write incomplete body headers");
        let interim = read_response_head(&mut slow).await;
        assert!(
            interim.starts_with(b"HTTP/1.1 100 Continue\r\n"),
            "body consumer should receive an interim continue response: {:?}",
            String::from_utf8_lossy(&interim)
        );
        slow.write_all(b"x").await.expect("write first body byte");

        let mut queued = connect(listen_addr).await;
        queued
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4\r\n\r\ndone")
            .await
            .expect("write queued request");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read_response_head(&mut queued))
                .await
                .is_err(),
            "queued connection must wait while the slow body owns the only slot"
        );

        // Bytes arrive more often than the deadline. This distinguishes a total
        // body-read deadline from an inactivity timer that is reset per chunk.
        let slow_started = tokio::time::Instant::now();
        let slow_writer = tokio::spawn(async move {
            let (mut reader, mut writer) = slow.into_split();
            let reader_task = tokio::spawn(async move {
                let mut response = Vec::new();
                let result =
                    tokio::time::timeout(Duration::from_secs(2), reader.read_to_end(&mut response))
                        .await;
                (result, response)
            });
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(75)).await;
                if writer.write_all(b"x").await.is_err() {
                    break;
                }
            }
            reader_task.await.expect("slow response reader task")
        });
        let (result, slow_response) = slow_writer.await.expect("slow client task");
        let elapsed = slow_started.elapsed();
        let read_result = result.expect("body timeout should close the slow connection");
        assert!(
            read_result.is_ok(),
            "timed-out body response should be readable, got {read_result:?}"
        );
        assert!(
            slow_response.starts_with(b"HTTP/1.1 408 Request Timeout\r\n"),
            "slow body must receive 408, got {:?}",
            String::from_utf8_lossy(&slow_response)
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "body timeout should close before the slow writer finishes: {elapsed:?}"
        );

        assert_eq!(read_response_body(&mut queued).await, "done");
        queued
            .write_all(
                b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            )
            .await
            .expect("write keep-alive recovery request");
        assert_eq!(read_response_body(&mut queued).await, "ok");

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    #[tokio::test]
    async fn shutdown_waits_for_body_deadline_but_not_forever() {
        let limits = HttpLimits::for_test(
            1,
            Duration::from_secs(1),
            Duration::from_millis(200),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) = start_body_server(limits).await;
        let mut slow = connect(listen_addr).await;
        slow.write_all(
            b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Length: 10\r\n\r\n",
        )
        .await
        .expect("write incomplete body headers");
        assert!(
            read_response_head(&mut slow)
                .await
                .starts_with(b"HTTP/1.1 100 Continue\r\n")
        );
        slow.write_all(b"x").await.expect("write first body byte");

        shutdown_tx.send(()).expect("signal shutdown");
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("shutdown should wait only for body deadline")
            .expect("join server")
            .expect("server result");
        drop(slow);
    }

    #[tokio::test]
    async fn http1_buffer_limit_rejects_oversized_head_and_server_recovers() {
        let limits =
            HttpLimits::for_test(4, Duration::from_secs(1), Duration::from_secs(1), 8 * 1_024);
        let (listen_addr, shutdown_tx, server) = start_test_server(limits).await;

        let mut oversized = connect(listen_addr).await;
        let request = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Oversized: {}\r\n\r\n",
            "x".repeat(9 * 1_024)
        );
        oversized
            .write_all(request.as_bytes())
            .await
            .expect("write oversized request head");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), oversized.read_to_end(&mut response))
            .await
            .expect("oversized request should be closed")
            .expect("read oversized response");
        assert!(
            response.starts_with(b"HTTP/1.1 431 "),
            "oversized request should receive 431, got {:?}",
            String::from_utf8_lossy(&response)
        );

        let mut too_many = connect(listen_addr).await;
        let mut request = String::from("GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        for index in 0..100 {
            request.push_str(&format!("X-{index}: x\r\n"));
        }
        request.push_str("\r\n");
        too_many
            .write_all(request.as_bytes())
            .await
            .expect("write request with too many headers");
        response.clear();
        tokio::time::timeout(Duration::from_secs(1), too_many.read_to_end(&mut response))
            .await
            .expect("too many headers should close")
            .expect("read too-many-headers response");
        assert!(
            response.starts_with(b"HTTP/1.1 431 "),
            "the locked 100-header parser bound should return 431, got {:?}",
            String::from_utf8_lossy(&response)
        );

        let mut healthy = connect(listen_addr).await;
        healthy
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .expect("write recovery request");
        assert!(read_response_body(&mut healthy).await.starts_with("peer="));

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    #[tokio::test]
    async fn midstream_response_error_closes_connection_and_server_recovers() {
        let fixture = std::env::temp_dir().join(format!(
            "hamster-wheel-short-response-{}",
            std::process::id()
        ));
        std::fs::write(&fixture, b"short").expect("write short response fixture");

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(short_file_router(Arc::new(fixture.clone()), 10)),
            HttpLimits::default(),
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        let mut client = connect(listen_addr).await;
        client
            .write_all(
                b"GET /broken HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n\
                  GET /healthy HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write broken and pipelined requests");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut response))
            .await
            .expect("body error must close the connection")
            .expect("read partial response");
        // What is guaranteed is that the corrupt response never looks complete,
        // not how much of it arrives. Hyper 1.11 buffers body chunks and, when
        // the body fails inside that loop, drops the connection without
        // flushing them; a pipelined request left unread can also turn the
        // close into a reset. So the head and the five bytes may or may not
        // arrive: 1 in 600 stressed runs lost them before TLS, 2 in 600 after
        // (`doc/TLS_V1.md`, Verification). Asserting their delivery made this
        // test fail intermittently.
        let response_text = String::from_utf8_lossy(&response);
        if !response.is_empty() {
            assert!(
                response_text.starts_with("HTTP/1.1 200 OK\r\n"),
                "{} bytes: {response_text:?}",
                response.len()
            );
            assert!(response_text.contains("content-length: 10\r\n"));
            let head_end = response
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map_or(response.len(), |index| index + 4);
            let body = &response[head_end..];
            assert!(
                b"short".starts_with(body),
                "only a prefix of the file may arrive, got {body:?}"
            );
        }
        assert!(
            response_text.matches("HTTP/1.1 200 OK").count() <= 1,
            "the pipelined request must not run after a corrupt response body"
        );

        let mut recovered = connect(listen_addr).await;
        recovered
            .write_all(b"GET /healthy HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .expect("write recovery request");
        assert!(
            read_response_body(&mut recovered)
                .await
                .starts_with("peer=")
        );

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
        std::fs::remove_file(fixture).expect("remove short response fixture");
    }

    #[tokio::test]
    async fn stalled_response_write_releases_connection_admission() {
        let root = std::env::temp_dir().join(format!(
            "hamster-wheel-write-progress-{}",
            std::process::id()
        ));
        std::fs::create_dir(&root).expect("create write-progress root");
        let large = root.join("large.bin");
        let fixture = std::fs::File::create(&large).expect("create large response fixture");
        fixture
            .set_len(32 * 1_024 * 1_024)
            .expect("size large response fixture");
        drop(fixture);
        std::fs::write(root.join("healthy.txt"), b"healthy").expect("write healthy fixture");
        let canonical_root = Arc::new(
            tokio::fs::canonicalize(&root)
                .await
                .expect("canonicalize write-progress root"),
        );

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let limits =
            HttpLimits::for_test(1, Duration::from_secs(5), Duration::from_secs(1), 8 * 1_024)
                .with_write_progress_timeout(Duration::from_millis(200));
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(static_router(canonical_root)),
            limits,
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        let mut stalled = connect(listen_addr).await;
        stalled
            .write_all(b"GET /large.bin HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("request large static file");
        let head = read_response_head(&mut stalled).await;
        assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));

        // max_connections=1 means this connection cannot be accepted and
        // served until the stalled writer releases its admission slot.
        let mut waiting = connect(listen_addr).await;
        waiting
            .write_all(b"GET /healthy.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .expect("queue healthy connection in the listen backlog");
        let body = tokio::time::timeout(Duration::from_secs(3), read_response_body(&mut waiting))
            .await
            .expect("write-progress timeout must release connection admission");
        assert_eq!(body, "healthy");

        let mut partial = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), stalled.read_to_end(&mut partial))
            .await
            .expect("timed-out partial response must close")
            .expect("drain partial response");
        assert!(
            partial.len() < 32 * 1_024 * 1_024,
            "a timed-out response must not silently become a complete response"
        );

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
        std::fs::remove_file(root.join("healthy.txt")).expect("remove healthy fixture");
        std::fs::remove_file(&large).expect("timed-out stream released its file handle");
        std::fs::remove_dir(&root).expect("remove write-progress root");
    }

    #[tokio::test]
    async fn shutdown_drops_a_static_stream_stalled_on_the_client() {
        let root = std::env::temp_dir().join(format!(
            "hamster-wheel-streaming-shutdown-{}",
            std::process::id()
        ));
        std::fs::create_dir(&root).expect("create static stream root");
        let large = root.join("large.bin");
        let fixture = std::fs::File::create(&large).expect("create large static fixture");
        fixture
            .set_len(32 * 1_024 * 1_024)
            .expect("size large static fixture");
        drop(fixture);
        let canonical_root = Arc::new(
            tokio::fs::canonicalize(&root)
                .await
                .expect("canonicalize static stream root"),
        );

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let limits = HttpLimits::for_test(
            1,
            Duration::from_millis(300),
            Duration::from_secs(1),
            8 * 1_024,
        );
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(static_router(canonical_root)),
            limits,
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        let mut client = connect(listen_addr).await;
        client
            .write_all(b"GET /large.bin HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("request large static file");
        let head = read_response_head(&mut client).await;
        assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(
            head.windows(24)
                .any(|window| window == b"content-length: 33554432")
        );

        shutdown_tx.send(()).expect("signal shutdown");
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("stalled static stream must not hold shutdown forever")
            .expect("join server")
            .expect("server result");

        // Completion of the connection task must have dropped the FileBody and
        // its open handle before the server reports shutdown complete.
        std::fs::remove_file(&large).expect("stream file handle was released");
        std::fs::remove_dir(&root).expect("remove static stream root");
        drop(client);
    }

    async fn start_budget_server(
        http_limits: HttpLimits,
        budget: Arc<BodyBudget>,
        hold: Option<Duration>,
    ) -> (
        std::net::SocketAddr,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind listener");
        let listen_addr = listener.local_addr().expect("listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_with_router(
            listener,
            Arc::new(body_router(budget, hold)),
            http_limits,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        (listen_addr, shutdown_tx, server)
    }

    /// Waits on the budget counter rather than on a duration, so the test
    /// asserts the state it cares about instead of guessing how long a
    /// loaded machine needs to reach it.
    async fn wait_for_reserved(budget: &Arc<BodyBudget>, expected: usize, what: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while budget.reserved() != expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what}: reserved stayed at {} instead of reaching {expected}",
                budget.reserved()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn write_sized_body(stream: &mut TcpStream, bytes: usize) {
        let head = format!("POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {bytes}\r\n\r\n");
        stream
            .write_all(head.as_bytes())
            .await
            .expect("write request head");
        stream
            .write_all(&vec![b'x'; bytes])
            .await
            .expect("write request body");
    }

    #[tokio::test]
    async fn the_body_budget_caps_concurrent_bodies_and_releases_every_one() {
        const BODY: usize = 64 * 1_024;
        const ADMITTED: usize = 3;

        let budget = BodyBudget::new(BODY * ADMITTED);
        let limits = HttpLimits::for_test(
            16,
            Duration::from_secs(10),
            Duration::from_secs(10),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) = start_budget_server(
            limits,
            Arc::clone(&budget),
            Some(Duration::from_millis(750)),
        )
        .await;

        // Saturate the budget with bodies the handler is still holding.
        let mut held = Vec::new();
        for _ in 0..ADMITTED {
            let mut stream = connect(listen_addr).await;
            write_sized_body(&mut stream, BODY).await;
            held.push(stream);
        }
        wait_for_reserved(&budget, BODY * ADMITTED, "saturating the budget").await;

        // One more body of the same, individually legal, size must be refused
        // now, and refused without waiting for anything to be released.
        //
        // The client waits for `100 Continue` before sending the body, as
        // curl does for large bodies, so the refusal must come without asking
        // for it. A client that pushes the body unconditionally is refused
        // the same way, but Hyper then closes with that body unread and
        // Windows answers with a reset that can destroy the 503 before the
        // client reads it: that race, not the budget, made this test fail
        // intermittently (`doc/TLS_V1.md`, Verification).
        let mut refused = connect(listen_addr).await;
        refused
            .write_all(
                format!(
                    "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Length: {BODY}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write request head");
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), refused.read_to_end(&mut answer))
            .await
            .expect("an over-budget request must be answered immediately, not queued")
            .expect("read the refusal");
        assert!(
            answer.starts_with(b"HTTP/1.1 503 "),
            "over-budget body should be refused with 503, got {:?}",
            String::from_utf8_lossy(&answer[..answer.len().min(64)])
        );
        // The reason is carried in the body, because Hyper writes the canonical
        // reason phrase for the status. This is the signal that separates a
        // budget refusal from the pool's own 503s, so it is asserted rather
        // than left to change silently.
        assert!(
            answer.ends_with(b"Request Body Memory Budget"),
            "a budget refusal must name itself, got {:?}",
            String::from_utf8_lossy(&answer)
        );
        // The body was never read, so the connection cannot carry another
        // request; the refusal says so, and a pooling client opens a new one.
        assert!(
            String::from_utf8_lossy(&answer)
                .to_ascii_lowercase()
                .contains("\r\nconnection: close\r\n"),
            "a refusal that leaves the body unread must close, got {:?}",
            String::from_utf8_lossy(&answer)
        );
        assert_eq!(
            budget.reserved(),
            BODY * ADMITTED,
            "a refusal must not consume or release budget"
        );
        assert_eq!(budget.rejections(), 1);

        // Every admitted body was served whole, and returning them returns the
        // budget.
        for mut stream in held {
            let body = read_response_body(&mut stream).await;
            assert_eq!(body.len(), BODY, "an admitted body must be echoed whole");
        }
        wait_for_reserved(&budget, 0, "releasing served bodies").await;

        // The ceiling is a ceiling, not a fuse: the server serves again.
        let mut recovered = connect(listen_addr).await;
        write_sized_body(&mut recovered, BODY).await;
        assert_eq!(read_response_body(&mut recovered).await.len(), BODY);
        wait_for_reserved(&budget, 0, "releasing the recovery body").await;

        assert!(
            budget.peak() <= budget.limit(),
            "peak {} crossed the {} byte ceiling",
            budget.peak(),
            budget.limit()
        );

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    /// A client that sends its whole body before reading, as .NET's HttpClient
    /// does, must receive the early refusal rather than a reset. Without
    /// lingering close the server closed with the body unread and Windows
    /// answered the next segment with a reset: .NET saw "connection reset" in
    /// 10 of 10 two-megabyte uploads and never read the response.
    #[tokio::test]
    async fn an_early_refusal_reaches_a_client_that_sends_its_whole_body_first() {
        // Larger than the 16 MiB discard bound an earlier version had, which
        // turned every bigger refused upload back into a reset.
        const BODY: usize = 20 * 1_024 * 1_024;
        let budget = BodyBudget::new(64 * 1_024);
        let limits = HttpLimits::for_test(
            16,
            Duration::from_secs(10),
            Duration::from_secs(10),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) =
            start_budget_server(limits, Arc::clone(&budget), None).await;

        // Even attempts send everything at once. Odd ones send the head and a
        // little body, pause while the server refuses and closes, then send
        // the rest, as a client writing in bursts does. At that close nothing
        // is waiting on the socket, so only the request's declared body says
        // the client is still sending.
        for attempt in 0..6 {
            let mut client = connect(listen_addr).await;
            let head =
                format!("POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {BODY}\r\n\r\n");
            let mut request = head.into_bytes();
            request.extend(std::iter::repeat_n(b'x', BODY));
            let pause_after = if attempt % 2 == 1 {
                1_024
            } else {
                request.len()
            };
            let send = async {
                client.write_all(&request[..pause_after]).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                client.write_all(&request[pause_after..]).await
            };
            tokio::time::timeout(Duration::from_secs(10), send)
                .await
                .expect("the server keeps reading until the body is sent")
                .unwrap_or_else(|error| panic!("attempt {attempt}: sending the body: {error}"));
            let mut answer = Vec::new();
            tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut answer))
                .await
                .expect("the refusal is followed by a close")
                .unwrap_or_else(|error| panic!("attempt {attempt}: reading the refusal: {error}"));
            // Declared over the handler's body limit: refused as the PHP
            // handler refuses a body over the protocol limit, before reading.
            assert!(
                answer.starts_with(b"HTTP/1.1 413 "),
                "attempt {attempt}: {:?}",
                String::from_utf8_lossy(&answer[..answer.len().min(120)])
            );
        }
        assert_eq!(budget.reserved(), 0);

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    /// Lingering is decided per connection. A closing connection whose last
    /// request had no body, and nothing waiting, is closed at once: a client
    /// that stays silent after the FIN cannot hold its connection slot for the
    /// linger timeout.
    #[tokio::test]
    async fn a_closing_connection_without_a_body_does_not_linger() {
        let budget = BodyBudget::new(64 * 1_024);
        let limits = HttpLimits::for_test(
            1,
            Duration::from_millis(300),
            Duration::from_secs(10),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) =
            start_budget_server(limits, Arc::clone(&budget), None).await;

        // One request without a body that asks to close, then silence: the
        // client reads to the server's FIN but never closes its own side.
        let mut idle = connect(listen_addr).await;
        idle.write_all(
            b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        )
        .await
        .expect("write request");
        let started = std::time::Instant::now();
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), idle.read_to_end(&mut rest))
            .await
            .expect("the idle connection is closed")
            .expect("read to the close");
        // `max_connections` is 1: the slot must be free again at once, well
        // inside even the one-second linger idle bound.
        let mut next = connect(listen_addr).await;
        next.write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write request");
        let _ = read_response_body(&mut next).await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the slot was held for {:?}",
            started.elapsed()
        );
        drop(idle);

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    /// A client refused early whose body then stops arriving is lingered on
    /// only for the idle bound. The total bound is `body_read_timeout` (ten
    /// seconds here), so it is the idle bound that frees the slot.
    #[tokio::test]
    async fn a_stalled_upload_frees_its_slot_after_the_linger_idle_bound() {
        let budget = BodyBudget::new(64 * 1_024);
        let limits = HttpLimits::for_test(
            1,
            Duration::from_secs(10),
            Duration::from_secs(10),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) =
            start_budget_server(limits, Arc::clone(&budget), None).await;

        // Declared over the handler's limit, so refused at once; one body byte
        // arrives and then nothing, with the connection left open.
        let mut stalled = connect(listen_addr).await;
        stalled
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4194304\r\n\r\nx")
            .await
            .expect("write a partial body");
        let started = std::time::Instant::now();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stalled.read_to_end(&mut answer))
            .await
            .expect("the stalled upload is refused and closed")
            .expect("read the refusal");
        assert!(
            answer.starts_with(b"HTTP/1.1 413 "),
            "{:?}",
            String::from_utf8_lossy(&answer)
        );

        // `max_connections` is 1 and the stalled client never closes.
        let mut next = connect(listen_addr).await;
        next.write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write request");
        let _ = tokio::time::timeout(Duration::from_secs(4), read_response_body(&mut next))
            .await
            .expect("the slot is released");
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_millis(2_500),
            "the slot was held for {waited:?}; the idle bound is {:?}",
            crate::lingering_close::LINGER_IDLE
        );
        drop(stalled);

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    #[tokio::test]
    async fn a_body_that_times_out_or_disconnects_returns_its_reservation() {
        const BODY: usize = 64 * 1_024;

        let budget = BodyBudget::new(BODY * 4);
        let limits = HttpLimits::for_test(
            16,
            Duration::from_secs(10),
            Duration::from_millis(300),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) =
            start_budget_server(limits, Arc::clone(&budget), None).await;

        // A body is charged by what arrived, so a client cannot shut others
        // out by declaring a length and sending a byte.
        const TRICKLE: usize = 8 * 1_024;
        let mut slow = connect(listen_addr).await;
        slow.write_all(
            format!("POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {BODY}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("write head only");
        slow.write_all(b"x").await.expect("write one body byte");
        wait_for_reserved(&budget, TRICKLE, "charging what arrived").await;

        let head = tokio::time::timeout(Duration::from_secs(2), read_response_head(&mut slow))
            .await
            .expect("the body deadline must fire");
        assert!(
            head.starts_with(b"HTTP/1.1 408 "),
            "a stalled body should still time out, got {:?}",
            String::from_utf8_lossy(&head[..head.len().min(64)])
        );
        wait_for_reserved(&budget, 0, "a timed-out body").await;
        drop(slow);

        // The same, but the client vanishes instead of waiting for the 408.
        let mut vanishing = connect(listen_addr).await;
        vanishing
            .write_all(
                format!("POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {BODY}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("write head only");
        vanishing
            .write_all(b"x")
            .await
            .expect("write one body byte");
        wait_for_reserved(&budget, TRICKLE, "charging the vanishing client").await;
        drop(vanishing);
        wait_for_reserved(&budget, 0, "a disconnected body").await;

        // And the budget is still usable afterwards.
        let mut healthy = connect(listen_addr).await;
        write_sized_body(&mut healthy, BODY).await;
        assert_eq!(read_response_body(&mut healthy).await.len(), BODY);
        wait_for_reserved(&budget, 0, "the recovery body").await;

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }

    #[tokio::test]
    async fn an_undeclared_body_is_charged_as_it_grows_and_refused_when_it_cannot_grow() {
        // No Content-Length, so nothing can be charged up front. The reader
        // must acquire budget as the buffer grows, and give it all back.
        const CHUNK: usize = 16 * 1_024;

        let budget = BodyBudget::new(32 * 1_024);
        let limits = HttpLimits::for_test(
            16,
            Duration::from_secs(10),
            Duration::from_secs(10),
            8 * 1_024,
        );
        let (listen_addr, shutdown_tx, server) =
            start_budget_server(limits, Arc::clone(&budget), None).await;

        let mut small = connect(listen_addr).await;
        small
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .expect("write chunked head");
        small
            .write_all(format!("{:x}\r\n", CHUNK).as_bytes())
            .await
            .expect("write chunk size");
        small
            .write_all(&vec![b'y'; CHUNK])
            .await
            .expect("write chunk data");
        small
            .write_all(b"\r\n0\r\n\r\n")
            .await
            .expect("write last chunk");
        assert_eq!(read_response_body(&mut small).await.len(), CHUNK);
        wait_for_reserved(&budget, 0, "a completed chunked body").await;
        assert_eq!(budget.rejections(), 0, "a body that fits is not refused");

        // Now one that outgrows the whole budget mid-stream. It must be
        // refused rather than allowed to allocate past the ceiling.
        let mut large = connect(listen_addr).await;
        large
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .expect("write chunked head");
        // The chunk announces 128 KiB but the client stops one byte past the
        // budget, so the refusal happens with nothing left unread. Unread
        // bytes at close make Windows reset the connection, which could
        // destroy the 503 before the client reads it.
        let oversized = 128 * 1_024;
        large
            .write_all(format!("{:x}\r\n", oversized).as_bytes())
            .await
            .expect("write chunk size");
        large
            .write_all(&vec![b'z'; budget.limit() + 1])
            .await
            .expect("write one byte more than the budget");
        let head = tokio::time::timeout(Duration::from_secs(2), read_response_head(&mut large))
            .await
            .expect("an over-budget chunked body must be answered");
        assert!(
            head.starts_with(b"HTTP/1.1 503 "),
            "a chunked body that outgrows the budget should be refused with 503, got {:?}",
            String::from_utf8_lossy(&head[..head.len().min(64)])
        );
        wait_for_reserved(&budget, 0, "a refused chunked body").await;
        assert!(
            budget.peak() <= budget.limit(),
            "peak {} crossed the {} byte ceiling",
            budget.peak(),
            budget.limit()
        );

        shutdown_tx.send(()).expect("signal shutdown");
        server.await.expect("join server").expect("server result");
    }
}

#[cfg(test)]
mod http2_error_tests {
    use super::should_report_connection_error;
    use crate::config::HttpLimits;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt as _;

    /// Serves one HTTP/2 connection fed `frames` after the preface and
    /// returns how it ended.
    async fn serve(frames: &[u8]) -> Result<(), hyper::Error> {
        let (mut client, server) = tokio::io::duplex(64 * 1_024);
        let mut input = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        input.extend_from_slice(frames);
        client.write_all(&input).await.expect("write frames");
        let limits = HttpLimits::for_test(
            1,
            Duration::from_secs(5),
            Duration::from_secs(5),
            64 * 1_024,
        );
        let service = hyper::service::service_fn(|_request| async {
            Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Empty::<
                bytes::Bytes,
            >::new()))
        });
        let served = tokio::time::timeout(
            Duration::from_secs(5),
            crate::http2::builder(&limits)
                .serve_connection(hyper_util::rt::TokioIo::new(server), service),
        )
        .await
        .expect("the connection ends");
        drop(client);
        served
    }

    // Found by fuzzing: every malformed HTTP/2 connection was written to
    // stderr, which the HTTP/1.1 path had been careful not to do.
    #[tokio::test]
    async fn a_peers_http2_protocol_error_is_not_logged() {
        // DATA on stream 0 is a connection error h2 detects (PROTOCOL_ERROR).
        let error = serve(&[0, 0, 0, 0, 0, 0, 0, 0, 0])
            .await
            .expect_err("DATA on stream 0 fails the connection");
        assert!(!should_report_connection_error(&error), "{error:?}");

        // The peer's own GOAWAY carrying an error.
        let error = serve(&[0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
            .await
            .expect_err("a GOAWAY with PROTOCOL_ERROR fails the connection");
        assert!(!should_report_connection_error(&error), "{error:?}");
    }

    /// A client that resets its connection, before, during or after a
    /// request, is not worth a line each time either.
    #[tokio::test]
    async fn a_client_that_resets_its_connection_is_not_logged() {
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::ConnectionAborted,
        ] {
            let reset = failing_stream(kind);
            let service = hyper::service::service_fn(|_request| async {
                Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Empty::<
                    bytes::Bytes,
                >::new()))
            });
            let error = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(reset), service)
                .await
                .expect_err("the reset ends the connection with an error");
            assert!(
                !should_report_connection_error(&error),
                "{kind:?}: {error:?}"
            );
        }
    }

    /// A stream with the start of a request, then `kind`.
    fn failing_stream(
        kind: std::io::ErrorKind,
    ) -> impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin {
        struct Failing {
            head: &'static [u8],
            kind: std::io::ErrorKind,
        }
        impl tokio::io::AsyncRead for Failing {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.head.is_empty() {
                    return std::task::Poll::Ready(Err(self.kind.into()));
                }
                buffer.put_slice(self.head);
                self.head = &[];
                std::task::Poll::Ready(Ok(()))
            }
        }
        impl tokio::io::AsyncWrite for Failing {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _bytes: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Ready(Err(self.kind.into()))
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }
        Failing {
            head: b"GET / HTTP/1.1\r\nHost: a\r\n",
            kind,
        }
    }

    #[test]
    fn world_readable_mode_bit_matches_unix_other_read() {
        assert!(!super::is_world_readable_mode(0o600));
        assert!(!super::is_world_readable_mode(0o640));
        assert!(super::is_world_readable_mode(0o644));
        assert!(super::is_world_readable_mode(0o604));
        assert!(super::is_world_readable_mode(0o100644));
    }
}

/// Whether a Unix file mode grants read permission to "other" users (`o+r`).
#[cfg(any(unix, test))]
const fn is_world_readable_mode(mode: u32) -> bool {
    mode & 0o004 != 0
}

/// Says at start and on reload what a costly `[server.request_id]` name costs.
fn warn_request_id(config: &RuntimeConfig) {
    if let Some(warning) = config.request_id().and_then(|settings| settings.warning()) {
        log_warn!("Request identifiers: {warning}");
    }
}

/// Advisory startup checks for operator mistakes on Unix: running as root, or
/// leaving a TLS private key or a configuration carrying `php.env` readable by
/// other local users. Never fails startup and never prints secret values.
#[cfg(unix)]
fn warn_unsafe_runtime_permissions(config: &RuntimeConfig) {
    use std::os::unix::fs::PermissionsExt;

    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` takes no pointers and cannot fail.
    if unsafe { geteuid() } == 0 {
        log_warn!("Running as root; prefer an unprivileged service user with CAP_NET_BIND_SERVICE");
    }
    let check = |kind: &str, path: &std::path::Path| {
        if let Ok(metadata) = std::fs::metadata(path) {
            let mode = metadata.permissions().mode();
            if is_world_readable_mode(mode) {
                log_warn!(
                    "{kind} {} is world-readable (mode {:04o}); restrict permissions (e.g. 0640 or 0600)",
                    path.display(),
                    mode & 0o777
                );
            }
        }
    };
    if let Some(tls) = config.tls() {
        for key in tls.key_paths() {
            check("TLS private key", key);
        }
    }
    if config.has_php_env()
        && let Some(path) = config.config_file_path()
    {
        check("Configuration file with php.env", path);
    }
}
