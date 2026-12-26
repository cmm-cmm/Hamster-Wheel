//! A streamed PHP response written to its client by one thread that follows
//! the worker (Linux, cleartext HTTP/1.1).
//!
//! The usual path takes a chunk over three threads: one reads the worker's
//! announcement, the connection's task frames it, and whichever thread that
//! runs on copies the data out of a cache that is not its own. For large
//! chunks that transfer costs more than the copy. Here one thread waits for
//! the announcements and writes the chunks, so the kernel wakes it next to
//! the worker, where the data still is.
//!
//! The connection stays hyper's. A stream borrows it only between two
//! chunks: the body says it wants to ([`StreamLink::request`]), hyper writes
//! out everything it holds and flushes, and the flush hands over a duplicate
//! of the socket ([`LaneSocket::granted_at_flush`]). While the loan lasts the
//! body has nothing for hyper, which therefore writes nothing. Only whole
//! HTTP chunks are written, so hyper, given its connection back, goes on as
//! if they had been its own. The PHP process never sees the socket.

use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Waker,
    time::{Duration, Instant},
};

use tokio::sync::Notify;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One streamed response's side of the loan, shared by its body and the
/// worker's task.
#[derive(Debug, Default)]
pub(crate) struct StreamLink {
    state: Mutex<Loan>,
    /// Told when a request is answered.
    answered: Notify,
    /// Body bytes written past hyper, for the access log and metrics.
    bytes: AtomicU64,
}

#[derive(Debug, Default)]
struct Loan {
    /// The connection the body goes to, once that is known to be one that
    /// can be lent.
    socket: Option<Arc<LaneSocket>>,
    polled: bool,
    wanted: bool,
    answer: Option<Option<OwnedFd>>,
    body: Option<Waker>,
}

/// One connection's side.
#[derive(Debug, Default)]
pub(crate) struct LaneSocket {
    /// Whether a socket is underneath at all; a test's or fuzzer's is not.
    socket: AtomicBool,
    wanted: AtomicBool,
    by: Mutex<Option<Arc<StreamLink>>>,
}

impl StreamLink {
    /// Says which connection the body is written to. Never called for one
    /// that may not be lent.
    pub(crate) fn attach(&self, socket: Arc<LaneSocket>) {
        lock(&self.state).socket = Some(socket);
    }

    /// The body has nothing for hyper now. When the worker's task waits for
    /// the connection, the flush that follows hands it over.
    pub(crate) fn body_waits(self: &Arc<Self>, waker: &Waker) {
        let mut state = lock(&self.state);
        state.polled = true;
        if !state
            .body
            .as_ref()
            .is_some_and(|known| known.will_wake(waker))
        {
            state.body = Some(waker.clone());
        }
        if !state.wanted || state.answer.is_some() {
            return;
        }
        match state.socket.clone() {
            Some(socket) => {
                drop(state);
                *lock(&socket.by) = Some(Arc::clone(self));
                socket.wanted.store(true, Ordering::Release);
            }
            None => {
                state.answer = Some(None);
                drop(state);
                self.answered.notify_one();
            }
        }
    }

    /// Asks for the connection and waits for the answer: the socket, or
    /// `None` when this response's connection cannot be lent.
    pub(crate) async fn request(&self) -> Option<OwnedFd> {
        {
            let mut state = lock(&self.state);
            if state.polled && state.socket.is_none() {
                return None;
            }
            state.wanted = true;
            state.answer = None;
            if let Some(body) = &state.body {
                body.wake_by_ref();
            }
        }
        loop {
            self.answered.notified().await;
            let mut state = lock(&self.state);
            if let Some(answer) = state.answer.take() {
                state.wanted = false;
                return answer;
            }
        }
    }

    fn answer(&self, socket: Option<OwnedFd>) {
        lock(&self.state).answer = Some(socket);
        self.answered.notify_one();
    }

    pub(crate) fn wrote(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
}

impl LaneSocket {
    pub(crate) fn set_socket(&self) {
        self.socket.store(true, Ordering::Release);
    }

    pub(crate) fn is_socket(&self) -> bool {
        self.socket.load(Ordering::Acquire)
    }

    /// Called when hyper has flushed: everything it had is written. Lends
    /// `socket` to the stream that asked for it.
    pub(crate) fn granted_at_flush(&self, socket: RawFd) {
        if self.wanted.load(Ordering::Acquire) {
            self.wanted.store(false, Ordering::Release);
            if let Some(link) = lock(&self.by).take() {
                link.answer(duplicate(socket));
            }
        }
    }
}

const F_DUPFD_CLOEXEC: i32 = 1030;
const LOWEST_FD: i32 = 10;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const MSG_DONTWAIT: i32 = 0x40;
const MSG_NOSIGNAL: i32 = 0x4000;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct MessageHeader {
    name: *mut std::ffi::c_void,
    name_length: u32,
    vectors: *const io::IoSlice<'static>,
    count: usize,
    control: *mut std::ffi::c_void,
    control_length: usize,
    flags: i32,
}

// Declared once more in sd_notify.rs, with its own type for the same C struct.
#[allow(clashing_extern_declarations)]
unsafe extern "C" {
    fn fcntl(fd: i32, command: i32, ...) -> i32;
    fn poll(fds: *mut PollFd, count: u64, timeout: i32) -> i32;
    fn read(fd: i32, buffer: *mut std::ffi::c_void, count: usize) -> isize;
    fn sendmsg(fd: i32, message: *const std::ffi::c_void, flags: i32) -> isize;
}

/// A descriptor of its own for the same file, closed on exec.
pub(crate) fn duplicate(fd: RawFd) -> Option<OwnedFd> {
    // SAFETY: duplicates a descriptor; the result is owned by nobody else.
    let copy = unsafe { fcntl(fd, F_DUPFD_CLOEXEC, LOWEST_FD) };
    // SAFETY: just returned by fcntl.
    (copy >= 0).then(|| unsafe { OwnedFd::from_raw_fd(copy) })
}

/// Waits until `fd` is ready for `events`; false when `wait` passes first.
fn ready(fd: RawFd, events: i16, wait: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut entry = PollFd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: one valid entry.
        let result = unsafe { poll(&mut entry, 1, left.as_micros().div_ceil(1000) as i32) };
        if result > 0 {
            return Ok(true);
        }
        if result == 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Reads what `fd` has, waiting up to `wait` for the first byte. `None` when
/// nothing came; 0 at end of file.
pub(crate) fn read_some(fd: RawFd, buffer: &mut [u8], wait: Duration) -> io::Result<Option<usize>> {
    let mut waited = false;
    loop {
        // SAFETY: writes at most the buffer's length into it.
        let count = unsafe { read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count >= 0 {
            return Ok(Some(count as usize));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                if waited || !ready(fd, POLLIN, wait)? {
                    return Ok(None);
                }
                waited = true;
            }
            _ => return Err(error),
        }
    }
}

/// `data` as one HTTP/1.1 chunk on its way out.
pub(crate) struct Chunk {
    head: Vec<u8>,
    data: bytes::Bytes,
    sent: usize,
}

impl Chunk {
    pub(crate) fn new(data: bytes::Bytes) -> Self {
        Self {
            head: format!("{:X}\r\n", data.len()).into_bytes(),
            data,
            sent: 0,
        }
    }

    pub(crate) fn data_len(&self) -> usize {
        self.data.len()
    }

    /// Writes until done (true) or the socket takes no more (false).
    pub(crate) fn write(&mut self, socket: RawFd) -> io::Result<bool> {
        let total = self.head.len() + self.data.len() + 2;
        while self.sent < total {
            let mut skip = self.sent;
            let mut parts = [io::IoSlice::new(&[]); 3];
            let mut count = 0;
            for part in [&self.head[..], &self.data[..], b"\r\n"] {
                if skip < part.len() {
                    parts[count] = io::IoSlice::new(&part[skip..]);
                    count += 1;
                    skip = 0;
                } else {
                    skip -= part.len();
                }
            }
            let message = MessageHeader {
                name: std::ptr::null_mut(),
                name_length: 0,
                vectors: parts.as_ptr().cast(),
                count,
                control: std::ptr::null_mut(),
                control_length: 0,
                flags: 0,
            };
            // SAFETY: `count` valid slices that outlive the call.
            let written = unsafe {
                sendmsg(
                    socket,
                    (&raw const message).cast(),
                    MSG_DONTWAIT | MSG_NOSIGNAL,
                )
            };
            if written < 0 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => return Ok(false),
                    _ => return Err(error),
                }
            }
            self.sent += written as usize;
        }
        Ok(true)
    }

    /// Writes all of it, letting the socket stand still for `wait` at most.
    pub(crate) fn write_within(&mut self, socket: RawFd, wait: Duration) -> io::Result<bool> {
        while !self.write(socket)? {
            if !ready(socket, POLLOUT, wait)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Writes the rest without holding a thread, giving up after `idle`
    /// without progress.
    pub(crate) async fn finish(&mut self, socket: OwnedFd, idle: Duration) -> io::Result<OwnedFd> {
        // SAFETY: an owned descriptor stays open until the registration that
        // holds it is dropped.
        let socket = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(socket, tokio::io::Interest::WRITABLE)
        }?;
        loop {
            let mut guard = tokio::time::timeout(idle, socket.writable())
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
            if self.write(socket.as_raw_fd())? {
                return Ok(socket.into_inner());
            }
            guard.clear_ready();
        }
    }
}

/// PROTOTYPE: one byte to a worker, with `socket` attached when it may have it.
pub(crate) fn send_descriptor(to: RawFd, socket: Option<&OwnedFd>) -> io::Result<()> {
    #[repr(C, align(8))]
    struct Control {
        length: usize,
        level: i32,
        kind: i32,
        fd: i32,
        pad: i32,
    }
    let control = Control {
        length: 20,
        level: 1,
        kind: 1,
        fd: socket.map_or(-1, AsRawFd::as_raw_fd),
        pad: 0,
    };
    let byte = [u8::from(socket.is_some())];
    let part = [io::IoSlice::new(&byte)];
    let message = MessageHeader {
        name: std::ptr::null_mut(),
        name_length: 0,
        vectors: part.as_ptr().cast(),
        count: 1,
        control: if socket.is_some() {
            (&raw const control).cast_mut().cast()
        } else {
            std::ptr::null_mut()
        },
        control_length: if socket.is_some() { 24 } else { 0 },
        flags: 0,
    };
    // SAFETY: every pointer outlives the call.
    let sent = unsafe { sendmsg(to, (&raw const message).cast(), MSG_DONTWAIT | MSG_NOSIGNAL) };
    if sent == 1 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
