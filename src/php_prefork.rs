//! `php.prefork` on Linux: one PHP process boots the application, and the
//! pool's workers are forked from it instead of each starting PHP and booting
//! the application on its own.
//!
//! A forked worker shares every page its parent had when it forked until one
//! of the two writes to that page: the PHP binary's code (which a packed,
//! static PHP otherwise decompresses into private memory in every process),
//! the loaded classes and the booted application. Measured on the Laravel
//! test application with a static PHP 8.5, four idle workers took 683 MiB
//! of proportional set size started separately and 182 MiB forked from one
//! parent, the parent included.
//!
//! The parent speaks the same framing as a worker on its standard input and
//! output: ZYGOTE_READY once booted, then one FORKED answer for each FORK.
//! Each FORK names a Unix socket in a directory only this process can enter;
//! the forked worker connects to it, and that connection is the worker's
//! protocol stream from then on. Hamster is not the worker's parent, so it
//! watches and kills the worker through a pidfd, which cannot reach another
//! process even after the worker has exited and its PID was reused.

use std::{
    ffi::{c_int, c_long, c_short, c_ulong, c_void},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::DirBuilderExt},
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncWriteExt, Interest, unix::AsyncFd},
    net::{UnixListener, UnixStream},
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex,
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};

use crate::{
    php_protocol::{
        ProtocolError, decode_forked, decode_ready, decode_shutdown_ack, decode_zygote_ready,
        encode_fork, encode_shutdown, read_frame, write_frame,
    },
    php_worker::{PREFORK_ENV, PhpWorkerConfig, spawn_stderr_drain, worker_command},
};

/// The booted parent of one pool's workers.
pub(crate) struct Zygote {
    config: PhpWorkerConfig,
    label: Arc<str>,
    /// Holds the sockets the forked workers connect to; made by [`Self::start`].
    directory: OnceLock<PathBuf>,
    next_socket: AtomicU64,
    parent: Mutex<Option<Parent>>,
}

struct Parent {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr_task: JoinHandle<()>,
}

impl Parent {
    async fn discard(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        let _ = self.stderr_task.await;
    }
}

/// A worker forked by the parent, connected and past its READY.
pub(crate) struct Forked {
    pub(crate) pid: u32,
    pub(crate) process: ForkedProcess,
    pub(crate) stream: UnixStream,
}

impl Zygote {
    pub(crate) fn new(config: PhpWorkerConfig, label: Arc<str>) -> Self {
        Self {
            config,
            label,
            directory: OnceLock::new(),
            next_socket: AtomicU64::new(0),
            parent: Mutex::new(None),
        }
    }

    /// Starts the parent and waits for it to boot, so that a pool whose
    /// script cannot run as a prefork parent fails once and at once, not
    /// once for each of its workers.
    pub(crate) async fn start(&self, budget: Duration) -> Result<u32, String> {
        if self.directory.get().is_none() {
            let directory = private_directory().map_err(|error| {
                format!("cannot create a directory for worker sockets: {error}")
            })?;
            if let Err(directory) = self.directory.set(directory) {
                let _ = std::fs::remove_dir(directory);
            }
        }
        let mut slot = self.parent.lock().await;
        if let Some(parent) = slot.take() {
            parent.discard().await;
        }
        let (parent, pid) = self.spawn_parent(Instant::now() + budget).await?;
        *slot = Some(parent);
        Ok(pid)
    }

    /// Forks one worker and waits for its READY, all within `budget`. A
    /// parent that has exited, or that failed an earlier fork, is started
    /// again first.
    pub(crate) async fn fork(&self, budget: Duration) -> Result<Forked, String> {
        let deadline = Instant::now() + budget;
        let directory = self
            .directory
            .get()
            .ok_or_else(|| "the prefork parent was not started".to_owned())?;
        let socket = directory.join(format!(
            "w{}.sock",
            self.next_socket.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&socket)
            .map_err(|error| format!("cannot listen on {}: {error}", socket.display()))?;
        let _remove = RemoveOnDrop(&socket);
        let pid = self.request_fork(&socket, deadline).await?;

        let (stream, _) = match timeout_at(deadline, listener.accept()).await {
            Ok(Ok(accepted)) => accepted,
            Ok(Err(error)) => return Err(format!("cannot accept forked worker {pid}: {error}")),
            Err(_) => {
                return Err(format!(
                    "forked worker {pid} did not connect within {} ms",
                    budget.as_millis()
                ));
            }
        };
        drop(listener);
        let peer = stream
            .peer_cred()
            .map_err(|error| format!("cannot identify forked worker {pid}: {error}"))?
            .pid();
        if peer != i32::try_from(pid).ok() {
            return Err(format!(
                "a process other than forked worker {pid} connected (PID {peer:?})"
            ));
        }
        let process = ForkedProcess::open(pid)
            .map_err(|error| format!("cannot watch forked worker {pid}: {error}"))?;

        let mut stream = stream;
        let ready = match timeout_at(deadline, read_frame(&mut stream)).await {
            Ok(Ok(payload)) => decode_ready(&payload).map_err(|error| error.to_string()),
            Ok(Err(error)) => Err(format!("forked worker {pid} before READY: {error}")),
            Err(_) => Err(format!("READY timeout after {} ms", budget.as_millis())),
        };
        match ready {
            Ok(ready) if ready.pid == pid => Ok(Forked {
                pid,
                process,
                stream,
            }),
            Ok(ready) => {
                let _ = process.kill();
                Err(format!(
                    "READY PID {} does not match forked PID {pid}",
                    ready.pid
                ))
            }
            Err(message) => {
                let _ = process.kill();
                Err(message)
            }
        }
    }

    async fn request_fork(&self, socket: &Path, deadline: Instant) -> Result<u32, String> {
        let frame =
            encode_fork(socket.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
        let mut slot = self.parent.lock().await;
        let alive = match slot.as_mut() {
            Some(parent) => matches!(parent.child.try_wait(), Ok(None)),
            None => false,
        };
        let mut parent = match slot.take() {
            Some(parent) if alive => parent,
            Some(parent) => {
                parent.discard().await;
                errln!(
                    "PHP worker pool {} prefork parent exited; starting it again",
                    self.label
                );
                self.spawn_parent(deadline).await?.0
            }
            None => self.spawn_parent(deadline).await?.0,
        };
        // The parent stays out of the slot until its answer is read. If this
        // future is dropped half-way, the parent is dropped and killed with
        // it, rather than left between a FORK and its FORKED for the next
        // caller to misread.
        let exchange = async {
            write_frame(&mut parent.stdin, &frame).await?;
            let payload = read_frame(&mut parent.stdout).await?;
            decode_forked(&payload)
        };
        match timeout_at(deadline, exchange).await {
            Ok(Ok(Some(pid))) => {
                *slot = Some(parent);
                Ok(pid)
            }
            Ok(Ok(None)) => {
                *slot = Some(parent);
                Err("the prefork parent could not fork a worker".to_owned())
            }
            Ok(Err(error)) => {
                let status = parent.child.try_wait();
                parent.discard().await;
                Err(match status {
                    Ok(Some(status)) => {
                        format!("prefork parent exited with status {status}: {error}")
                    }
                    _ => format!("prefork parent failed: {error}"),
                })
            }
            Err(_) => {
                parent.discard().await;
                Err("prefork parent did not answer FORK in time".to_owned())
            }
        }
    }

    async fn spawn_parent(&self, deadline: Instant) -> Result<(Parent, u32), String> {
        let mut command = worker_command(&self.config);
        command.env(PREFORK_ENV, "1");
        let mut child = command.spawn().map_err(|error| {
            format!(
                "cannot start PHP executable {}: {error}",
                self.config.executable.display()
            )
        })?;
        let spawned_pid = child
            .id()
            .ok_or_else(|| "spawned PHP process has no process ID".to_owned())?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("prefork parent's standard streams were not piped".to_owned());
        };
        let stderr_task = spawn_stderr_drain(stderr, Arc::clone(&self.label));
        let mut parent = Parent {
            child,
            stdin,
            stdout,
            stderr_task,
        };
        let ready = match timeout_at(deadline, read_frame(&mut parent.stdout)).await {
            Ok(Ok(payload)) => decode_zygote_ready(&payload).map_err(|error| error.to_string()),
            Ok(Err(error)) => Err(match parent.child.try_wait() {
                Ok(Some(status)) => {
                    format!("prefork parent exited before READY with status {status}: {error}")
                }
                _ => error.to_string(),
            }),
            Err(_) => Err("prefork parent did not reach READY in time".to_owned()),
        };
        match ready {
            Ok(ready) if ready.pid == spawned_pid => Ok((parent, spawned_pid)),
            Ok(ready) => {
                parent.discard().await;
                Err(format!(
                    "prefork parent READY PID {} does not match spawned PID {spawned_pid}",
                    ready.pid
                ))
            }
            Err(message) => {
                parent.discard().await;
                Err(message)
            }
        }
    }

    /// Asks the parent to exit, and kills it if it does not within `budget`.
    /// The workers are stopped on their own connections before this.
    pub(crate) async fn shutdown(&self, budget: Duration) -> Result<(), String> {
        let Some(mut parent) = self.parent.lock().await.take() else {
            return Ok(());
        };
        let graceful = timeout(budget, async {
            write_frame(&mut parent.stdin, &encode_shutdown()).await?;
            let acknowledgment = read_frame(&mut parent.stdout).await?;
            decode_shutdown_ack(&acknowledgment)?;
            parent.stdin.shutdown().await?;
            parent.child.wait().await.map_err(ProtocolError::Io)
        })
        .await;
        match graceful {
            Ok(Ok(status)) if status.success() => {
                let _ = parent.stderr_task.await;
                Ok(())
            }
            Ok(Ok(status)) => {
                let _ = parent.stderr_task.await;
                Err(format!("prefork parent exited with status {status}"))
            }
            Ok(Err(error)) => {
                parent.discard().await;
                Err(format!("prefork parent shutdown failed: {error}"))
            }
            Err(_) => {
                parent.discard().await;
                Err(format!(
                    "prefork parent did not stop within {} ms and was killed",
                    budget.as_millis()
                ))
            }
        }
    }
}

impl Drop for Zygote {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.get() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

/// A fresh directory that only this user can enter, for the pool's sockets.
fn private_directory() -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let mut last_error = None;
    for _ in 0..16 {
        let directory = base.join(format!(
            "hamster-prefork-{}-{}-{nanos:08x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no free socket directory name")))
}

const SYS_PIDFD_SEND_SIGNAL: c_long = 424;
const SYS_PIDFD_OPEN: c_long = 434;
const SIGKILL: c_long = 9;
const ESRCH: i32 = 3;
const POLLIN: c_short = 0x1;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
}

/// A worker Hamster did not spawn itself, watched through a pidfd. The
/// numbers 424 and 434 are the same on every Linux architecture.
pub(crate) struct ForkedProcess {
    pidfd: AsyncFd<OwnedFd>,
    exited: bool,
}

impl ForkedProcess {
    fn open(pid: u32) -> io::Result<Self> {
        // SAFETY: `pidfd_open(pid, 0)` takes two integers and returns a new
        // descriptor or -1.
        let raw = unsafe { syscall(SYS_PIDFD_OPEN, c_long::from(pid), 0 as c_long) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = c_int::try_from(raw).map_err(io::Error::other)?;
        // SAFETY: the kernel just returned this descriptor, and nothing else owns it.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `pidfd` is owned by the `AsyncFd` from here on and stays
        // open for as long as it is registered.
        let pidfd = unsafe { AsyncFd::register_with_interest(pidfd, Interest::READABLE)? };
        Ok(Self {
            pidfd,
            exited: false,
        })
    }

    /// Resolves once the worker has exited. Its exit status goes to its
    /// parent, not to Hamster, so none is reported.
    pub(crate) async fn wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if !self.exited {
            let mut guard = self.pidfd.readable().await?;
            guard.retain_ready();
            self.exited = true;
        }
        Ok(None)
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<bool> {
        if !self.exited {
            let mut entry = PollFd {
                fd: self.pidfd.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            // SAFETY: one valid entry and a zero timeout.
            let ready = unsafe { poll(&mut entry, 1, 0) };
            if ready < 0 {
                return Err(io::Error::last_os_error());
            }
            self.exited = ready > 0;
        }
        Ok(self.exited)
    }

    pub(crate) fn kill(&self) -> io::Result<()> {
        // SAFETY: `pidfd_send_signal(pidfd, SIGKILL, NULL, 0)`.
        let result = unsafe {
            syscall(
                SYS_PIDFD_SEND_SIGNAL,
                c_long::from(self.pidfd.as_raw_fd()),
                SIGKILL,
                std::ptr::null::<c_void>(),
                0 as c_long,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pidfd_sees_its_process_exit_and_kills_only_it() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("sleep");
        let pid = child.id().expect("pid");
        let mut process = ForkedProcess::open(pid).expect("pidfd_open");
        assert!(!process.try_wait().expect("poll"));
        process.kill().expect("kill");
        timeout(Duration::from_secs(5), process.wait())
            .await
            .expect("exit seen")
            .expect("wait");
        assert!(process.try_wait().expect("poll"));
        let status = child.wait().await.expect("reap");
        assert!(!status.success());
        // Killing again after the process is gone is not an error.
        process.kill().expect("kill after exit");
    }

    #[test]
    fn each_pool_gets_its_own_private_directory() {
        let first = private_directory().expect("first");
        let second = private_directory().expect("second");
        assert_ne!(first, second);
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&first).expect("metadata").permissions(),
        );
        assert_eq!(mode & 0o777, 0o700);
        std::fs::remove_dir(first).expect("remove");
        std::fs::remove_dir(second).expect("remove");
    }
}
