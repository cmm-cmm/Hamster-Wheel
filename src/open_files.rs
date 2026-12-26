//! How many files this process may have open, and what the accept loops do
//! when a connection cannot be accepted.
//!
//! Every connection is an open file, and so are the file, upstream or FastCGI
//! connection a request uses. Linux gives a process a soft limit it may raise
//! itself up to a hard one; many systems start a shell or a container with a
//! soft limit of 1,024 and a hard limit far above it. Hamster raises its own,
//! as Go programs and database servers do, and gives its children the limit
//! it was started with: a program that uses `select(2)` cannot handle
//! descriptors past 1,023.
//!
//! The limit that remains bounds admission (`admissible`), so requests keep
//! descriptors to work with, and an accept that fails anyway never ends a
//! listener (`AcceptFailures`).

use std::{
    io,
    time::{Duration, Instant},
};

/// Most files Hamster asks for. A hard limit can be about a billion, and the
/// kernel sizes a table from the highest descriptor in use.
#[cfg(target_os = "linux")]
const MOST: u64 = 1 << 20;

/// Descriptors kept from connections, at most: files, upstreams, workers.
const RESERVE: usize = 256;

/// How long an accept loop rests after an error that is not about one
/// connection. The usual cause, no descriptor left, ends when some connection
/// does, and waiting ones stay in the kernel's queue until then.
pub(crate) const ACCEPT_REST: Duration = Duration::from_millis(100);

/// Between two log lines about failed accepts.
const NOTICE_PERIOD: Duration = Duration::from_mins(1);

/// What `raise` found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limit {
    pub(crate) started_with: u64,
    pub(crate) now: u64,
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::c_int,
        io,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::{Limit, MOST};

    const RLIMIT_NOFILE: c_int = 7;

    /// `struct rlimit64`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rlimit {
        soft: u64,
        hard: u64,
    }

    unsafe extern "C" {
        fn getrlimit64(resource: c_int, limit: *mut Rlimit) -> c_int;
        fn setrlimit64(resource: c_int, limit: *const Rlimit) -> c_int;
    }

    /// The limits before `raise`, for child processes. 0: not raised.
    static SOFT: AtomicU64 = AtomicU64::new(0);
    static HARD: AtomicU64 = AtomicU64::new(0);

    fn read() -> io::Result<Rlimit> {
        let mut limit = Rlimit { soft: 0, hard: 0 };
        // SAFETY: `limit` is a valid, writable rlimit64 for the call.
        if unsafe { getrlimit64(RLIMIT_NOFILE, &raw mut limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(limit)
    }

    fn write(limit: Rlimit) -> io::Result<()> {
        // SAFETY: `limit` is a valid rlimit64, which the kernel only reads.
        if unsafe { setrlimit64(RLIMIT_NOFILE, &raw const limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn raise() -> io::Result<Limit> {
        let found = read()?;
        let wanted = found.hard.min(MOST);
        if wanted <= found.soft {
            return Ok(Limit {
                started_with: found.soft,
                now: found.soft,
            });
        }
        write(Rlimit {
            soft: wanted,
            hard: found.hard,
        })?;
        HARD.store(found.hard, Ordering::Relaxed);
        SOFT.store(found.soft, Ordering::Release);
        Ok(Limit {
            started_with: found.soft,
            now: wanted,
        })
    }

    /// Async-signal-safe: loads two integers and makes one system call.
    pub(super) fn restore() -> io::Result<()> {
        match SOFT.load(Ordering::Acquire) {
            0 => Ok(()),
            soft => write(Rlimit {
                soft,
                hard: HARD.load(Ordering::Relaxed),
            }),
        }
    }

    pub(super) fn soft() -> Option<u64> {
        read().ok().map(|limit| limit.soft)
    }
}

/// Raises the soft limit as far as the hard one allows. `None` where the
/// platform has no such limit or refuses.
#[cfg(target_os = "linux")]
pub(crate) fn raise() -> Option<Limit> {
    linux::raise().ok()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn raise() -> Option<Limit> {
    None
}

/// Gives a child process the limit Hamster was started with. For `pre_exec`:
/// async-signal-safe.
#[cfg(target_os = "linux")]
pub(crate) fn restore_in_child() -> io::Result<()> {
    linux::restore()
}

/// How many connections to serve at once: `max_connections`, or fewer when
/// the process may not open that many files.
pub(crate) fn admissible(max_connections: usize) -> usize {
    #[cfg(target_os = "linux")]
    let limit = linux::soft();
    #[cfg(not(target_os = "linux"))]
    let limit = None;
    bounded(max_connections, limit)
}

fn bounded(max_connections: usize, limit: Option<u64>) -> usize {
    let Some(limit) = limit else {
        return max_connections;
    };
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    max_connections.min(limit - RESERVE.min(limit / 4)).max(1)
}

/// Whether an accept error is about the one connection that was being
/// accepted, which is gone, and says nothing about the next.
///
/// `accept(2)` hands over network errors already pending on the new socket,
/// and Windows reports a client that reset before it was accepted this way.
fn is_the_connections(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
    )
}

/// The failed accepts of one accept loop: what to do about each, and when to
/// say so.
#[derive(Default)]
pub(crate) struct AcceptFailures {
    unreported: u64,
    reported: Option<Instant>,
}

impl AcceptFailures {
    /// Takes note of `error` and returns how long to rest before the next
    /// accept: not at all when only that connection was lost.
    pub(crate) fn rest_after(&mut self, listener: &str, error: &io::Error) -> Option<Duration> {
        if is_the_connections(error) {
            log_debug!("a connection to the {listener} ended before it was accepted: {error}");
            return None;
        }
        if let Some(count) = self.notice(Instant::now()) {
            log_error!(
                "the {listener} could not accept a connection: {error}; new connections wait while it keeps trying ({count} failed since the last report; reported at most once per {} s)",
                NOTICE_PERIOD.as_secs()
            );
        }
        Some(ACCEPT_REST)
    }

    /// Counts a failure; the count since the last report when one is due.
    fn notice(&mut self, now: Instant) -> Option<u64> {
        self.unreported += 1;
        if self
            .reported
            .is_some_and(|last| now.duration_since(last) < NOTICE_PERIOD)
        {
            return None;
        }
        self.reported = Some(now);
        Some(std::mem::take(&mut self.unreported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_leaves_descriptors_for_the_requests() {
        assert_eq!(bounded(1_024, None), 1_024);
        assert_eq!(bounded(1_024, Some(65_536)), 1_024);
        assert_eq!(bounded(1_024, Some(1_280)), 1_024);
        assert_eq!(bounded(1_024, Some(1_024)), 768);
        assert_eq!(bounded(1_024, Some(128)), 96);
        assert_eq!(bounded(1_024, Some(0)), 1);
        assert_eq!(bounded(10, Some(1_024)), 10);
    }

    #[test]
    fn only_errors_about_the_listener_pause_it() {
        let mut failures = AcceptFailures::default();
        for kind in [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::NetworkUnreachable,
        ] {
            assert_eq!(failures.rest_after("listener", &kind.into()), None);
        }
        // EMFILE.
        #[cfg(unix)]
        assert_eq!(
            failures.rest_after("listener", &io::Error::from_raw_os_error(24)),
            Some(ACCEPT_REST)
        );
    }

    #[test]
    fn failures_are_counted_between_reports() {
        let mut failures = AcceptFailures::default();
        let start = Instant::now();
        assert_eq!(failures.notice(start), Some(1));
        assert_eq!(failures.notice(start + NOTICE_PERIOD / 2), None);
        assert_eq!(failures.notice(start + NOTICE_PERIOD / 2), None);
        assert_eq!(failures.notice(start + NOTICE_PERIOD), Some(3));
    }
}
