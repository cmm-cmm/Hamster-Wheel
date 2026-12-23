//! systemd service notifications (`sd_notify`), Linux only.
//!
//! Under a unit with `Type=notify` systemd starts the service, waits for
//! `READY=1`, and only then reports the start as done and starts the units
//! ordered after it. Hamster sends it once every listener is bound and every
//! PHP worker pool has started, so `systemctl start` returns when the server
//! is actually serving, and a worker pool that fails to boot fails the start
//! instead of leaving a unit that is "active" and serving nothing.
//!
//! The protocol is a datagram of `KEY=value` lines to the socket named by
//! `NOTIFY_SOCKET`: a path, or an abstract name written with a leading `@`.
//! Learned from RoadRunner's `internal/sdnotify`
//! (`doc/research/ROADRUNNER_COMPARISON_20261214.md`); Hamster adds
//! `RELOADING=1`, `MAINPID` and `STATUS` and leaves the variables out of
//! the PHP workers' environment.
//!
//! Without `NOTIFY_SOCKET`, and on every platform but Linux, each function
//! here does nothing. A failed send is logged once and never stops the
//! server: the notification is advisory to systemd, and a server that runs
//! without it is better than one that exits over it.

/// The variables systemd sets for a notifying service. They are removed from
/// every PHP worker's environment: a worker is not the service, and one that
/// sent `READY=1` or `STOPPING=1` would mislead systemd about Hamster.
pub(crate) const ENVIRONMENT: [&str; 3] = ["NOTIFY_SOCKET", "WATCHDOG_USEC", "WATCHDOG_PID"];

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::{c_int, c_long, c_void},
        io,
        os::{
            fd::{AsRawFd, BorrowedFd},
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        },
        sync::{
            OnceLock,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    struct Target {
        socket: UnixDatagram,
        address: SocketAddr,
        described: String,
    }

    static TARGET: OnceLock<Option<Target>> = OnceLock::new();
    static FAILED: AtomicBool = AtomicBool::new(false);

    /// Where `NOTIFY_SOCKET` points, if it can be used.
    pub(super) fn address(value: &str) -> Result<SocketAddr, String> {
        if let Some(name) = value.strip_prefix('@') {
            return SocketAddr::from_abstract_name(name.as_bytes())
                .map_err(|error| format!("abstract socket {value}: {error}"));
        }
        if value.starts_with('/') {
            return SocketAddr::from_pathname(value)
                .map_err(|error| format!("socket {value}: {error}"));
        }
        Err(format!(
            "NOTIFY_SOCKET={value} is neither a path nor an abstract name"
        ))
    }

    fn target() -> Option<&'static Target> {
        TARGET
            .get_or_init(|| {
                let value = std::env::var("NOTIFY_SOCKET").ok()?;
                let made = address(&value).and_then(|address| {
                    UnixDatagram::unbound()
                        .map(|socket| Target {
                            socket,
                            address,
                            described: value.clone(),
                        })
                        .map_err(|error| format!("cannot open a datagram socket: {error}"))
                });
                match made {
                    Ok(target) => Some(target),
                    Err(error) => {
                        log_warn!("systemd notification disabled: {error}");
                        None
                    }
                }
            })
            .as_ref()
    }

    pub(super) fn send(message: &str) {
        let Some(target) = target() else {
            return;
        };
        if let Err(error) = target
            .socket
            .send_to_addr(message.as_bytes(), &target.address)
            && !FAILED.swap(true, Ordering::Relaxed)
        {
            log_warn!(
                "systemd notification to {} failed: {error}; later failures are not logged",
                target.described
            );
        }
    }

    /// Sends `message` with one descriptor attached (`SCM_RIGHTS`), which
    /// systemd receives as a duplicate. The standard library cannot attach
    /// descriptors on stable Rust.
    pub(super) fn send_with_descriptor(message: &str, descriptor: BorrowedFd<'_>) {
        let Some(target) = target() else {
            return;
        };
        let sent = UnixDatagram::unbound().and_then(|socket| {
            socket.connect_addr(&target.address)?;
            sendmsg_with(&socket, message.as_bytes(), descriptor)
        });
        if let Err(error) = sent {
            log_warn!(
                "handing a listener to systemd over {} failed: {error}; a restart will close it",
                target.described
            );
        }
    }

    fn sendmsg_with(
        socket: &UnixDatagram,
        message: &[u8],
        descriptor: BorrowedFd<'_>,
    ) -> io::Result<()> {
        #[repr(C)]
        struct IoVec {
            base: *const c_void,
            length: usize,
        }
        // `struct msghdr` and `struct cmsghdr` of 64-bit Linux.
        #[repr(C)]
        struct Message {
            name: *const c_void,
            name_length: u32,
            parts: *const IoVec,
            part_count: usize,
            control: *const c_void,
            control_length: usize,
            flags: c_int,
        }
        #[repr(C)]
        struct Control {
            length: usize,
            level: c_int,
            kind: c_int,
            descriptor: c_int,
            padding: c_int,
        }
        const SOL_SOCKET: c_int = 1;
        const SCM_RIGHTS: c_int = 1;
        const MSG_NOSIGNAL: c_int = 0x4000;
        const {
            assert!(cfg!(target_pointer_width = "64"));
            assert!(size_of::<Control>() == 24);
        }
        unsafe extern "C" {
            fn sendmsg(socket: c_int, message: *const Message, flags: c_int) -> isize;
        }
        let part = IoVec {
            base: message.as_ptr().cast(),
            length: message.len(),
        };
        let control = Control {
            // CMSG_LEN of one descriptor: the header without the padding.
            length: size_of::<Control>() - size_of::<c_int>(),
            level: SOL_SOCKET,
            kind: SCM_RIGHTS,
            descriptor: descriptor.as_raw_fd(),
            padding: 0,
        };
        let header = Message {
            name: std::ptr::null(),
            name_length: 0,
            parts: &raw const part,
            part_count: 1,
            control: (&raw const control).cast(),
            control_length: size_of::<Control>(),
            flags: 0,
        };
        // SAFETY: every pointer in `header` refers to a live local for the
        // length given beside it, and the kernel only reads them.
        if unsafe { sendmsg(socket.as_raw_fd(), &raw const header, MSG_NOSIGNAL) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `CLOCK_MONOTONIC` in microseconds, which `RELOADING=1` carries so a
    /// `Type=notify-reload` unit can tell this reload from an earlier one.
    pub(super) fn monotonic_usec() -> io::Result<u64> {
        #[repr(C)]
        struct Timespec {
            tv_sec: c_long,
            tv_nsec: c_long,
        }
        const CLOCK_MONOTONIC: c_int = 1;
        unsafe extern "C" {
            fn clock_gettime(clock: c_int, time: *mut Timespec) -> c_int;
        }
        let mut time = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid, writable timespec for the call.
        if unsafe { clock_gettime(CLOCK_MONOTONIC, &mut time) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let seconds = u64::try_from(time.tv_sec).unwrap_or(0);
        let nanos = u64::try_from(time.tv_nsec).unwrap_or(0);
        Ok(seconds * 1_000_000 + nanos / 1_000)
    }

    /// Half of `WATCHDOG_USEC`, when systemd asked this process for pings.
    pub(super) fn watchdog_interval(usec: Option<&str>, pid: Option<&str>) -> Option<Duration> {
        if let Some(pid) = pid
            && pid.trim().parse::<u32>().ok() != Some(std::process::id())
        {
            return None;
        }
        let usec = usec?.trim().parse::<u64>().ok().filter(|usec| *usec > 0)?;
        Some(Duration::from_micros(usec / 2))
    }

    pub(super) fn start_watchdog() {
        if target().is_none() {
            return;
        }
        let Some(interval) = watchdog_interval(
            std::env::var("WATCHDOG_USEC").ok().as_deref(),
            std::env::var("WATCHDOG_PID").ok().as_deref(),
        ) else {
            return;
        };
        log_info!(
            "systemd watchdog: pinging every {} ms",
            interval.as_millis()
        );
        // The ping proves that the runtime still schedules tasks: a server
        // whose every runtime thread is stuck stops pinging, and systemd
        // restarts it as the unit's `Restart=` says.
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            loop {
                ticks.tick().await;
                send("WATCHDOG=1");
            }
        });
    }
}

/// Any other message, for the descriptor store (`crate::listen_fds`).
#[cfg(target_os = "linux")]
pub(crate) fn send(message: &str) {
    linux::send(message);
}

/// The same with one descriptor attached.
#[cfg(target_os = "linux")]
pub(crate) fn send_with_descriptor(message: &str, descriptor: std::os::fd::BorrowedFd<'_>) {
    linux::send_with_descriptor(message, descriptor);
}

/// `READY=1`: every listener is bound and every worker pool started.
pub(crate) fn ready(generation: u64) {
    #[cfg(target_os = "linux")]
    {
        linux::send(&format!(
            "READY=1\nMAINPID={}\nSTATUS=Serving configuration generation {generation}",
            std::process::id()
        ));
        linux::start_watchdog();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = generation;
}

/// `RELOADING=1`: a configuration reload has started. Off Windows only,
/// where SIGUSR1 is the reload trigger.
#[cfg(not(windows))]
pub(crate) fn reloading() {
    #[cfg(target_os = "linux")]
    match linux::monotonic_usec() {
        Ok(usec) => linux::send(&format!(
            "RELOADING=1\nMONOTONIC_USEC={usec}\nSTATUS=Reloading configuration"
        )),
        Err(_) => linux::send("RELOADING=1\nSTATUS=Reloading configuration"),
    }
}

/// `READY=1` again after a reload, published or refused: either way one
/// generation is serving and the reload is over.
#[cfg(not(windows))]
pub(crate) fn reloaded(generation: u64, refused: bool) {
    #[cfg(target_os = "linux")]
    linux::send(&if refused {
        format!(
            "READY=1\nSTATUS=Reload refused; configuration generation {generation} still serving"
        )
    } else {
        format!("READY=1\nSTATUS=Serving configuration generation {generation}")
    });
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    let _ = (generation, refused);
}

/// `STOPPING=1`: the graceful drain has started.
pub(crate) fn stopping() {
    #[cfg(target_os = "linux")]
    linux::send("STOPPING=1\nSTATUS=Draining connections");
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::time::Duration;

    use super::linux::{address, monotonic_usec, watchdog_interval};

    #[test]
    fn notify_socket_accepts_paths_and_abstract_names_only() {
        assert!(
            address("/run/systemd/notify")
                .unwrap()
                .as_pathname()
                .is_some()
        );
        assert!(address("@hamster-test").unwrap().as_pathname().is_none());
        assert!(address("run/relative").is_err());
        assert!(address("vsock:2:1234").is_err());
        assert!(address("").is_err());
    }

    #[test]
    fn watchdog_pings_at_half_the_timeout_for_this_process_only() {
        let own = std::process::id().to_string();
        assert_eq!(
            watchdog_interval(Some("2000000"), None),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            watchdog_interval(Some("2000000"), Some(&own)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(watchdog_interval(Some("2000000"), Some("1")), None);
        assert_eq!(watchdog_interval(Some("0"), None), None);
        assert_eq!(watchdog_interval(Some("soon"), None), None);
        assert_eq!(watchdog_interval(None, None), None);
    }

    #[test]
    fn monotonic_clock_moves_forward() {
        let first = monotonic_usec().unwrap();
        std::thread::sleep(Duration::from_millis(2));
        assert!(monotonic_usec().unwrap() > first);
    }
}
