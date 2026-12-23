//! Listening sockets that outlive the process, Linux only.
//!
//! A restart closes the listening sockets with the old process, and until the
//! new one has booted its PHP workers and bound them again every client is
//! refused. systemd can hold a duplicate of a socket for a service across its
//! restarts (the file descriptor store, `FileDescriptorStoreMax=` in the
//! unit) and passes it to the next process the way socket activation does.
//! While nobody accepts, the kernel queues new connections on that socket, so
//! a client waits for the restart instead of being refused.
//!
//! Three steps, each of which does nothing outside such a unit:
//!
//! - [`Inherited::take`] collects the descriptors `LISTEN_FDS` names, before
//!   any child process exists, and makes them close-on-exec;
//! - [`Inherited::claim`] hands out the one bound to a configured address;
//! - [`keep`] gives systemd a duplicate of each listener in use.
//!
//! A descriptor is matched by the address it is bound to, not by its name, so
//! sockets from a `.socket` unit are adopted as well.
//! <https://systemd.io/FILE_DESCRIPTOR_STORE> describes the protocol.

/// The variables that announce inherited descriptors. A PHP worker must not
/// see them: descriptors 3, 4 and 5 mean something else there.
pub(crate) const ENVIRONMENT: [&str; 4] = [
    "LISTEN_FDS",
    "LISTEN_PID",
    "LISTEN_FDNAMES",
    "LISTEN_PIDFDID",
];

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::{c_int, c_void},
        io,
        net::{SocketAddr, TcpListener},
        os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        time::{Duration, Instant},
    };

    /// The first descriptor of `sd_listen_fds(3)`.
    const FIRST: RawFd = 3;
    /// More than Hamster could ever have stored; a larger count is not ours.
    const MOST: RawFd = 64;
    const F_GETFD: c_int = 1;
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;
    const SOL_SOCKET: c_int = 1;
    const SO_ACCEPTCONN: c_int = 30;

    unsafe extern "C" {
        fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
        fn getsockopt(
            fd: c_int,
            level: c_int,
            name: c_int,
            value: *mut c_void,
            length: *mut u32,
        ) -> c_int;
    }

    /// How many descriptors `LISTEN_FDS` announces to this process.
    pub(super) fn announced(count: Option<&str>, pid: Option<&str>) -> RawFd {
        if pid.and_then(|pid| pid.trim().parse::<u32>().ok()) != Some(std::process::id()) {
            return 0;
        }
        count
            .and_then(|count| count.trim().parse::<RawFd>().ok())
            .filter(|count| (1..=MOST).contains(count))
            .unwrap_or(0)
    }

    /// Whether `fd` is a socket that is listening.
    fn is_listening(fd: BorrowedFd<'_>) -> bool {
        let mut value: c_int = 0;
        let mut length = size_of::<c_int>() as u32;
        // SAFETY: `value` and `length` are valid for writes of the sizes given.
        let result = unsafe {
            getsockopt(
                fd.as_raw_fd(),
                SOL_SOCKET,
                SO_ACCEPTCONN,
                (&raw mut value).cast(),
                &mut length,
            )
        };
        result == 0 && value != 0
    }

    /// A TCP listener ready for Tokio, or why the descriptor is not one.
    pub(super) fn adopt(fd: OwnedFd) -> io::Result<(SocketAddr, TcpListener)> {
        use std::os::fd::AsFd;
        if !is_listening(fd.as_fd()) {
            return Err(io::Error::other("not a listening socket"));
        }
        let listener = TcpListener::from(fd);
        // Fails for a family other than IPv4 and IPv6.
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        Ok((address, listener))
    }

    /// Listeners passed in by systemd and not claimed yet.
    #[derive(Default)]
    pub(crate) struct Inherited {
        listeners: Vec<(SocketAddr, TcpListener)>,
        released: bool,
    }

    impl Inherited {
        /// Takes ownership of every announced descriptor. Call once, before
        /// the first child process is spawned.
        pub(crate) fn take() -> Self {
            let count = announced(
                std::env::var("LISTEN_FDS").ok().as_deref(),
                std::env::var("LISTEN_PID").ok().as_deref(),
            );
            let mut inherited = Self::default();
            for raw in FIRST..FIRST + count {
                // SAFETY: only reads and sets the descriptor's own flags;
                // fails without effect on a closed one.
                let open = unsafe {
                    let flags = fcntl(raw, F_GETFD);
                    // Descriptors arrive inheritable (`sd_listen_fds(3)`). One
                    // this process opened itself is close-on-exec already,
                    // which no announced descriptor is.
                    flags >= 0
                        && flags & FD_CLOEXEC == 0
                        && fcntl(raw, F_SETFD, flags | FD_CLOEXEC) == 0
                };
                if !open {
                    log_warn!("Descriptor {raw} announced by LISTEN_FDS cannot be used");
                    continue;
                }
                // SAFETY: systemd passed the descriptor to this process and
                // nothing else here owns it: it was not close-on-exec, as
                // every descriptor opened by this program is.
                match adopt(unsafe { OwnedFd::from_raw_fd(raw) }) {
                    Ok(listener) => inherited.listeners.push(listener),
                    Err(error) => log_warn!(
                        "Descriptor {raw} from systemd is not a TCP listener and is closed: {error}"
                    ),
                }
            }
            inherited
        }

        #[cfg(test)]
        pub(super) fn with(listeners: Vec<(SocketAddr, TcpListener)>) -> Self {
            Self {
                listeners,
                released: false,
            }
        }

        /// Closes what no configured listener will claim, here and in
        /// systemd's store, so an address that moved is not held for ever.
        pub(crate) fn release_all_but(&mut self, wanted: &[SocketAddr]) {
            let before = self.listeners.len();
            self.listeners.retain(|(address, _)| {
                let keep = wanted.contains(address);
                if !keep {
                    log_info!(
                        "Closing the kept listener {address}: the configuration no longer has it"
                    );
                }
                keep
            });
            if self.listeners.len() != before {
                self.released = true;
                // The listeners still wanted are stored again by `keep`.
                crate::sd_notify::send(&format!("FDSTOREREMOVE=1\nFDNAME={}", super::NAME));
            }
        }

        /// The inherited listener bound to `address`, if there is one.
        fn claim(&mut self, address: SocketAddr) -> Option<TcpListener> {
            let index = self
                .listeners
                .iter()
                .position(|(bound, _)| *bound == address)?;
            Some(self.listeners.swap_remove(index).1)
        }

        /// The listener for `address`: the inherited one, or a new one.
        pub(crate) async fn bind(
            &mut self,
            address: SocketAddr,
        ) -> io::Result<tokio::net::TcpListener> {
            if let Some(listener) = self.claim(address) {
                log_info!("Listener {address} taken over from before the restart");
                return tokio::net::TcpListener::from_std(listener);
            }
            // systemd closes a released socket a moment after it is told to,
            // and until then its address can be in use.
            let give_up = Instant::now() + Duration::from_secs(2);
            loop {
                match tokio::net::TcpListener::bind(address).await {
                    Err(error)
                        if self.released
                            && error.kind() == io::ErrorKind::AddrInUse
                            && Instant::now() < give_up =>
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    result => return result,
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod elsewhere {
    use std::{io, net::SocketAddr};

    /// Nothing is ever inherited off Linux.
    #[derive(Default)]
    pub(crate) struct Inherited;

    impl Inherited {
        pub(crate) fn take() -> Self {
            Self
        }

        pub(crate) fn release_all_but(&mut self, _wanted: &[SocketAddr]) {}

        pub(crate) async fn bind(
            &mut self,
            address: SocketAddr,
        ) -> io::Result<tokio::net::TcpListener> {
            tokio::net::TcpListener::bind(address).await
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) use elsewhere::Inherited;
#[cfg(target_os = "linux")]
pub(crate) use linux::Inherited;

/// The name every listener is stored under (`FDNAME`).
#[cfg(target_os = "linux")]
const NAME: &str = "hamster-listener";

/// Gives systemd a duplicate of `listener` for the next process. systemd
/// ignores it when the unit has no `FileDescriptorStoreMax=`, and a socket it
/// already holds is not stored twice.
pub(crate) fn keep(listener: &tokio::net::TcpListener) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        crate::sd_notify::send_with_descriptor(
            &format!("FDSTORE=1\nFDNAME={NAME}"),
            listener.as_fd(),
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = listener;
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};

    use super::linux::{Inherited, adopt, announced};

    fn listener() -> (SocketAddr, TcpListener) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        (listener.local_addr().unwrap(), listener)
    }

    #[test]
    fn descriptors_are_taken_only_when_announced_to_this_process() {
        let own = std::process::id().to_string();
        assert_eq!(announced(Some("2"), Some(&own)), 2);
        assert_eq!(announced(Some("2"), Some("1")), 0);
        assert_eq!(announced(Some("2"), None), 0);
        assert_eq!(announced(None, Some(&own)), 0);
        assert_eq!(announced(Some("-1"), Some(&own)), 0);
        assert_eq!(announced(Some("65"), Some(&own)), 0);
        assert_eq!(announced(Some("many"), Some(&own)), 0);
    }

    #[test]
    fn only_a_listening_tcp_socket_is_adopted() {
        let (address, socket) = listener();
        let connected = TcpStream::connect(address).unwrap();
        assert!(adopt(connected.into()).is_err());
        assert!(adopt(std::fs::File::open("/dev/null").unwrap().into()).is_err());
        assert_eq!(adopt(socket.into()).unwrap().0, address);
    }

    #[tokio::test]
    async fn a_listener_is_claimed_by_its_address_and_the_rest_is_released() {
        let (kept, kept_socket) = listener();
        let (moved, moved_socket) = listener();
        // A client that connected while no process accepted.
        let waiting = TcpStream::connect(kept).unwrap();
        for socket in [&kept_socket, &moved_socket] {
            socket.set_nonblocking(true).unwrap();
        }
        let mut inherited = Inherited::with(vec![(kept, kept_socket), (moved, moved_socket)]);
        inherited.release_all_but(&[kept]);
        assert!(TcpStream::connect(moved).is_err(), "still open");

        let taken = inherited.bind(kept).await.unwrap();
        let (_, peer) = taken.accept().await.unwrap();
        assert_eq!(peer, waiting.local_addr().unwrap());
        // The released address can be bound again.
        assert_eq!(
            inherited.bind(moved).await.unwrap().local_addr().unwrap(),
            moved
        );
    }
}
