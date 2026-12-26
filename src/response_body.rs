use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::{Body, Frame, SizeHint};
use tokio::{
    fs::File,
    io::{AsyncRead, ReadBuf},
    sync::mpsc,
};

use crate::{compression::CompressBody, fastcgi::FastCgiBody, proxy::ProxyBody};

/// Maximum application buffer produced for one static-file body frame.
///
/// Tokio's file implementation also has an internal buffer. The same limit is
/// applied to it when constructing `FileBody`, so a nominally small Hamster
/// frame cannot conceal Tokio's 2 MiB default buffer per open file.
pub(crate) const STATIC_FILE_CHUNK_SIZE: usize = 128 * 1_024;

/// The concrete response shapes Hamster serves today.
///
/// Keeping this as an enum makes the existing buffered PHP and small-response
/// path explicit while allowing static files to stream. This is not a backend
/// extension point; new variants require the same ownership and resource
/// review as this file variant.
///
/// `Proxy` is boxed so the reverse proxy's lease and deadline do not widen the
/// enum that every static and PHP response is moved through.
#[derive(Debug)]
pub(crate) enum ResponseBody {
    Buffered(Full<Bytes>),
    File(FileBody),
    Proxy(Box<ProxyBody>),
    FastCgi(Box<FastCgiBody>),
    /// A PHP worker response too large for one frame, passed on part by part
    /// as the worker writes it (doc/PHP_WORKER.md).
    Worker(WorkerBody),
    /// Any of the streaming shapes above, compressed (doc/COMPRESSION.md).
    Compressed(Box<CompressBody>),
    /// Frames handed out one per poll, for tests of the streaming wrappers.
    #[cfg(test)]
    Frames(std::collections::VecDeque<Result<Frame<Bytes>, io::Error>>),
}

impl ResponseBody {
    pub(crate) fn buffered(bytes: Bytes) -> Self {
        Self::Buffered(Full::new(bytes))
    }

    pub(crate) fn proxy(body: ProxyBody) -> Self {
        Self::Proxy(Box::new(body))
    }

    pub(crate) fn fastcgi(body: FastCgiBody) -> Self {
        Self::FastCgi(Box::new(body))
    }

    pub(crate) fn worker(body: WorkerBody) -> Self {
        Self::Worker(body)
    }

    pub(crate) fn compressed(body: CompressBody) -> Self {
        Self::Compressed(Box::new(body))
    }

    #[cfg(test)]
    pub(crate) fn test_frames(frames: Vec<Result<Frame<Bytes>, io::Error>>) -> Self {
        Self::Frames(frames.into())
    }

    pub(crate) fn file(mut file: File, length: u64) -> Self {
        file.set_max_buf_size(STATIC_FILE_CHUNK_SIZE);
        Self::File(FileBody {
            source: FileSource::BlockingPool(file),
            remaining: length,
            buffer: Vec::new(),
            finished: length == 0,
        })
    }

    /// A file body read on the connection's own runtime thread, for a
    /// location whose [`StaticIo`](crate::static_files::StaticIo) runs inline.
    /// Each frame is one read of at most [`STATIC_FILE_CHUNK_SIZE`] into a
    /// fresh buffer: no blocking-pool hand-off, no zero fill and no copy out
    /// of Tokio's own file buffer.
    pub(crate) fn file_inline(file: std::fs::File, length: u64) -> Self {
        Self::File(FileBody {
            source: FileSource::Inline(file),
            remaining: length,
            buffer: Vec::new(),
            finished: length == 0,
        })
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Buffered(body) => match Pin::new(body).poll_frame(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
                Poll::Ready(Some(Err(error))) => match error {},
                Poll::Ready(None) => Poll::Ready(None),
            },
            Self::File(body) => Pin::new(body).poll_frame(cx),
            Self::Proxy(body) => Pin::new(body.as_mut()).poll_frame(cx),
            Self::FastCgi(body) => Pin::new(body.as_mut()).poll_frame(cx),
            Self::Worker(body) => Pin::new(body).poll_frame(cx),
            Self::Compressed(body) => Pin::new(body.as_mut()).poll_frame(cx),
            #[cfg(test)]
            Self::Frames(frames) => Poll::Ready(frames.pop_front()),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Buffered(body) => body.is_end_stream(),
            Self::File(body) => body.is_end_stream(),
            Self::Proxy(body) => body.is_end_stream(),
            Self::FastCgi(body) => body.is_end_stream(),
            Self::Worker(body) => body.is_end_stream(),
            Self::Compressed(body) => body.is_end_stream(),
            #[cfg(test)]
            Self::Frames(frames) => frames.is_empty(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Buffered(body) => body.size_hint(),
            Self::File(body) => body.size_hint(),
            Self::Proxy(body) => body.size_hint(),
            Self::FastCgi(body) => body.size_hint(),
            Self::Worker(body) => body.size_hint(),
            Self::Compressed(body) => body.size_hint(),
            #[cfg(test)]
            Self::Frames(_) => SizeHint::default(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct FileBody {
    source: FileSource,
    remaining: u64,
    /// Storage for the read currently being polled. It must survive a Pending
    /// result even though Tokio's file implementation performs the OS read on
    /// its blocking pool on Windows.
    buffer: Vec<u8>,
    finished: bool,
}

#[derive(Debug)]
enum FileSource {
    /// Read through Tokio's file, which runs each read on the blocking pool.
    BlockingPool(File),
    /// Read in `poll_frame` itself, on the thread polling the body.
    Inline(std::fs::File),
}

impl FileBody {
    fn fail(&mut self, error: io::Error) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        self.buffer.clear();
        self.remaining = 0;
        self.finished = true;
        Poll::Ready(Some(Err(error)))
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.finished {
            return Poll::Ready(None);
        }

        let read_length = usize::try_from(self.remaining.min(STATIC_FILE_CHUNK_SIZE as u64))
            .expect("a chunk length always fits usize");

        if let FileSource::Inline(file) = &mut self.source {
            use std::io::Read;
            let mut buffer = Vec::with_capacity(read_length);
            // `read_to_end` fills spare capacity without initialising it
            // first and retries interrupted reads; `take` stops it at the
            // chunk, so a file that grew is still cut at its length.
            let read = file.take(read_length as u64).read_to_end(&mut buffer);
            return match read {
                Err(error) => self.fail(error),
                Ok(0) => {
                    let missing = self.remaining;
                    self.fail(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("static file ended with {missing} response bytes remaining"),
                    ))
                }
                Ok(read) => {
                    self.remaining -= read as u64;
                    self.finished = self.remaining == 0;
                    Poll::Ready(Some(Ok(Frame::data(Bytes::from(buffer)))))
                }
            };
        }
        self.buffer.resize(read_length, 0);

        let mut buffer = std::mem::take(&mut self.buffer);
        let mut read_buffer = ReadBuf::new(&mut buffer);
        let FileSource::BlockingPool(file) = &mut self.source else {
            unreachable!("inline reads returned above");
        };
        match Pin::new(file).poll_read(cx, &mut read_buffer) {
            Poll::Pending => {
                self.buffer = buffer;
                Poll::Pending
            }
            Poll::Ready(Err(error)) => {
                self.buffer = buffer;
                self.fail(error)
            }
            Poll::Ready(Ok(())) => {
                let read = read_buffer.filled().len();
                if read == 0 {
                    self.buffer = buffer;
                    let missing = self.remaining;
                    return self.fail(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("static file ended with {missing} response bytes remaining"),
                    ));
                }

                buffer.truncate(read);
                self.remaining -= read as u64;
                self.finished = self.remaining == 0;
                Poll::Ready(Some(Ok(Frame::data(Bytes::from(buffer)))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.finished
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// The sending half of a [`WorkerBody`]: the PHP worker task pushes each
/// piece of the body as it reads it from the pipe.
pub(crate) type WorkerBodySender = mpsc::UnboundedSender<Result<Bytes, io::Error>>;

/// A PHP response body that is still arriving from its worker.
///
/// The channel is unbounded on purpose. The worker task never waits for the
/// client, so a slow client costs memory, as a buffered response always did,
/// and never holds a PHP worker; a client that keeps up holds only the pieces
/// in flight. A client that leaves drops the receiver, and the worker task
/// reads the rest of the response and throws it away.
#[derive(Debug)]
pub(crate) struct WorkerBody {
    pieces: Pieces,
    /// Bytes still to come; `None` for a streamed body of unknown length.
    remaining: Option<u64>,
    finished: bool,
    /// What a streamed body received after the pieces it joined into one
    /// frame: its end, or an error, returned on the next poll.
    after_joined: Option<Option<io::Error>>,
    /// Lets the worker's task write large chunks itself (Linux).
    #[cfg(target_os = "linux")]
    link: Option<std::sync::Arc<crate::stream_lane::StreamLink>>,
}

/// A streamed body joins the chunks that are already waiting into one frame
/// of at most this size, so they reach the client in one write. Only chunks
/// already received are joined: a frame is never held back for the next.
const JOIN_BYTES: usize = 256 * 1024;

/// The sending half of a streamed [`WorkerBody`] (STREAM_HEAD). Bounded, so
/// a worker that produces faster than its client reads waits for it, and a
/// stream that lasts for hours holds a few chunks, not all of them. An empty
/// piece is the end; the worker task never sends an empty chunk otherwise.
pub(crate) type WorkerStreamSender = mpsc::Sender<Result<Bytes, io::Error>>;

/// Chunks a streamed body may hold before its worker waits for the client.
pub(crate) const STREAM_CHUNKS_IN_FLIGHT: usize = 8;

#[derive(Debug)]
enum Pieces {
    Sized(mpsc::UnboundedReceiver<Result<Bytes, io::Error>>),
    Stream(mpsc::Receiver<Result<Bytes, io::Error>>),
}

impl Pieces {
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, io::Error>>> {
        match self {
            Self::Sized(pieces) => pieces.poll_recv(cx),
            Self::Stream(pieces) => pieces.poll_recv(cx),
        }
    }

    fn close(&mut self) {
        match self {
            Self::Sized(pieces) => pieces.close(),
            Self::Stream(pieces) => pieces.close(),
        }
    }
}

impl WorkerBody {
    /// A body of exactly `length` bytes and the sender that delivers them.
    pub(crate) fn channel(length: u64) -> (WorkerBodySender, Self) {
        let (sender, pieces) = mpsc::unbounded_channel();
        (
            sender,
            Self {
                pieces: Pieces::Sized(pieces),
                remaining: Some(length),
                finished: length == 0,
                after_joined: None,
                #[cfg(target_os = "linux")]
                link: None,
            },
        )
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_link(
        mut self,
        link: std::sync::Arc<crate::stream_lane::StreamLink>,
    ) -> Self {
        self.link = Some(link);
        self
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn link(&self) -> Option<&std::sync::Arc<crate::stream_lane::StreamLink>> {
        self.link.as_ref()
    }

    /// A body of unknown length, ended by an empty piece, and its sender.
    pub(crate) fn stream() -> (WorkerStreamSender, Self) {
        let (sender, pieces) = mpsc::channel(STREAM_CHUNKS_IN_FLIGHT);
        (
            sender,
            Self {
                pieces: Pieces::Stream(pieces),
                remaining: None,
                finished: false,
                after_joined: None,
                #[cfg(target_os = "linux")]
                link: None,
            },
        )
    }

    /// `piece` followed by the streamed chunks already waiting, up to
    /// [`JOIN_BYTES`]; an end or error found among them is kept for the next
    /// poll.
    fn join_waiting(&mut self, piece: Bytes) -> Bytes {
        let Pieces::Stream(pieces) = &mut self.pieces else {
            return piece;
        };
        let mut joined: Option<bytes::BytesMut> = None;
        let mut length = piece.len();
        while length < JOIN_BYTES {
            let next = match pieces.try_recv() {
                Ok(Ok(next)) if next.is_empty() => {
                    self.after_joined = Some(None);
                    break;
                }
                Ok(Ok(next)) => next,
                Ok(Err(error)) => {
                    self.after_joined = Some(Some(error));
                    break;
                }
                Err(_) => break,
            };
            length += next.len();
            joined
                .get_or_insert_with(|| {
                    let mut buffer = bytes::BytesMut::with_capacity(JOIN_BYTES.max(length));
                    buffer.extend_from_slice(&piece);
                    buffer
                })
                .extend_from_slice(&next);
        }
        joined.map_or(piece, bytes::BytesMut::freeze)
    }

    fn fail(&mut self, error: io::Error) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        self.remaining = Some(0);
        self.finished = true;
        self.pieces.close();
        Poll::Ready(Some(Err(error)))
    }
}

impl Body for WorkerBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.finished {
            return Poll::Ready(None);
        }
        match self.after_joined.take() {
            Some(None) => {
                self.finished = true;
                self.pieces.close();
                return Poll::Ready(None);
            }
            Some(Some(error)) => return self.fail(error),
            None => {}
        }
        match self.pieces.poll_recv(cx) {
            Poll::Pending => {
                #[cfg(target_os = "linux")]
                if let Some(link) = &self.link {
                    link.body_waits(cx.waker());
                }
                Poll::Pending
            }
            Poll::Ready(Some(Ok(piece))) => {
                let Some(remaining) = self.remaining else {
                    // A streamed body: an empty piece is its end.
                    if piece.is_empty() {
                        self.finished = true;
                        self.pieces.close();
                        return Poll::Ready(None);
                    }
                    let piece = self.join_waiting(piece);
                    return Poll::Ready(Some(Ok(Frame::data(piece))));
                };
                let length = piece.len() as u64;
                if length > remaining {
                    return self.fail(io::Error::other(
                        "PHP worker sent more body than it declared",
                    ));
                }
                self.remaining = Some(remaining - length);
                self.finished = remaining == length;
                Poll::Ready(Some(Ok(Frame::data(piece))))
            }
            Poll::Ready(Some(Err(error))) => self.fail(error),
            Poll::Ready(None) => match self.remaining {
                // The worker task went away without ending the stream; a
                // chunked response must not end as if it were complete.
                None => self.fail(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PHP worker stream ended without STREAM_END",
                )),
                Some(missing) => self.fail(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("PHP worker response ended with {missing} body bytes remaining"),
                )),
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.finished
    }

    fn size_hint(&self) -> SizeHint {
        match self.remaining {
            Some(remaining) => SizeHint::with_exact(remaining),
            None if self.finished => SizeHint::with_exact(0),
            None => SizeHint::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;

    use super::*;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        async fn with_bytes(bytes: &[u8]) -> Self {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hamster-wheel-response-body-{}-{id}",
                std::process::id()
            ));
            let mut file = File::create(&path).await.expect("create body fixture");
            file.write_all(bytes).await.expect("write body fixture");
            file.flush().await.expect("flush body fixture");
            drop(file);
            Self { path }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            std::fs::remove_file(&self.path).expect("remove body fixture");
        }
    }

    #[tokio::test]
    async fn file_body_streams_exact_bounded_frames() {
        let expected = vec![b'x'; STATIC_FILE_CHUNK_SIZE * 2 + 17];
        let fixture = TempFile::with_bytes(&expected).await;
        let file = File::open(&fixture.path).await.expect("open body fixture");
        let mut body = ResponseBody::file(file, expected.len() as u64);
        let mut actual = Vec::new();
        let mut frame_lengths = Vec::new();

        assert_eq!(body.size_hint().exact(), Some(expected.len() as u64));
        while let Some(frame) = body.frame().await {
            let data = frame
                .expect("file read should succeed")
                .into_data()
                .expect("file bodies only contain data");
            frame_lengths.push(data.len());
            actual.extend_from_slice(&data);
        }

        assert_eq!(actual, expected);
        assert_eq!(
            frame_lengths,
            [STATIC_FILE_CHUNK_SIZE, STATIC_FILE_CHUNK_SIZE, 17]
        );
        assert!(body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(0));
    }

    #[tokio::test]
    async fn a_worker_stream_has_no_length_and_ends_at_its_empty_piece() {
        let (sender, mut body) = WorkerBody::stream();
        assert_eq!(body.size_hint().exact(), None);
        sender.send(Ok(Bytes::from_static(b"one"))).await.unwrap();
        sender.send(Ok(Bytes::new())).await.unwrap();
        let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(data, Bytes::from_static(b"one"));
        assert!(body.frame().await.is_none());
        assert!(body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(0));
    }

    #[tokio::test]
    async fn a_worker_stream_dropped_without_its_end_is_an_error() {
        let (sender, mut body) = WorkerBody::stream();
        sender.send(Ok(Bytes::from_static(b"one"))).await.unwrap();
        drop(sender);
        assert!(body.frame().await.unwrap().is_ok());
        let error = body.frame().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(body.frame().await.is_none());
    }

    #[tokio::test]
    async fn a_worker_stream_holds_only_a_few_chunks_before_its_sender_waits() {
        let (sender, _body) = WorkerBody::stream();
        for _ in 0..STREAM_CHUNKS_IN_FLIGHT {
            sender.try_send(Ok(Bytes::from_static(b"x"))).unwrap();
        }
        assert!(sender.try_send(Ok(Bytes::from_static(b"x"))).is_err());
    }

    #[tokio::test]
    async fn early_eof_fails_once_and_then_ends() {
        let fixture = TempFile::with_bytes(b"short").await;
        let file = File::open(&fixture.path).await.expect("open body fixture");
        let mut body = ResponseBody::file(file, 10);

        let first = body
            .frame()
            .await
            .expect("first frame")
            .expect("first read succeeds")
            .into_data()
            .expect("data frame");
        assert_eq!(first, Bytes::from_static(b"short"));

        let error = body
            .frame()
            .await
            .expect("error frame")
            .expect_err("short file must not become a valid short response");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());
    }

    #[tokio::test]
    async fn inline_file_body_streams_the_same_bounded_frames() {
        let expected: Vec<u8> = (0..STATIC_FILE_CHUNK_SIZE * 2 + 17)
            .map(|i| (i % 251) as u8)
            .collect();
        let fixture = TempFile::with_bytes(&expected).await;
        let file = std::fs::File::open(&fixture.path).expect("open body fixture");
        let mut body = ResponseBody::file_inline(file, expected.len() as u64);
        let mut actual = Vec::new();
        let mut frame_lengths = Vec::new();

        assert_eq!(body.size_hint().exact(), Some(expected.len() as u64));
        while let Some(frame) = body.frame().await {
            let data = frame
                .expect("file read should succeed")
                .into_data()
                .expect("file bodies only contain data");
            frame_lengths.push(data.len());
            actual.extend_from_slice(&data);
        }

        assert_eq!(actual, expected);
        assert_eq!(
            frame_lengths,
            [STATIC_FILE_CHUNK_SIZE, STATIC_FILE_CHUNK_SIZE, 17]
        );
        assert!(body.is_end_stream());
    }

    #[tokio::test]
    async fn inline_file_body_fails_on_early_eof_and_cuts_a_grown_file() {
        let fixture = TempFile::with_bytes(b"short").await;
        let file = std::fs::File::open(&fixture.path).expect("open body fixture");
        let mut body = ResponseBody::file_inline(file, 10);
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first, Bytes::from_static(b"short"));
        let error = body.frame().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());

        // A file longer than the length it was validated at is served only
        // up to that length.
        let file = std::fs::File::open(&fixture.path).expect("open body fixture");
        let mut body = ResponseBody::file_inline(file, 3);
        let only = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(only, Bytes::from_static(b"sho"));
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());
    }

    #[tokio::test]
    async fn worker_body_passes_pieces_on_and_knows_its_length() {
        let (sender, mut body) = WorkerBody::channel(7);
        sender.send(Ok(Bytes::from_static(b"abc"))).unwrap();
        sender.send(Ok(Bytes::from_static(b"defg"))).unwrap();
        assert_eq!(body.size_hint().exact(), Some(7));
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first, Bytes::from_static(b"abc"));
        assert_eq!(body.size_hint().exact(), Some(4));
        let second = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(second, Bytes::from_static(b"defg"));
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());
    }

    #[tokio::test]
    async fn a_worker_body_cut_short_is_an_error_not_a_short_response() {
        let (sender, mut body) = WorkerBody::channel(10);
        sender.send(Ok(Bytes::from_static(b"short"))).unwrap();
        drop(sender);
        body.frame().await.unwrap().unwrap();
        let error = body.frame().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());

        let (sender, mut body) = WorkerBody::channel(10);
        sender.send(Err(io::Error::other("worker failed"))).unwrap();
        assert!(body.frame().await.unwrap().is_err());
        assert!(body.frame().await.is_none());

        let (sender, mut body) = WorkerBody::channel(2);
        sender.send(Ok(Bytes::from_static(b"too long"))).unwrap();
        assert!(body.frame().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_stream_joins_only_the_chunks_already_waiting() {
        let (sender, mut body) = WorkerBody::stream();
        sender.send(Ok(Bytes::from_static(b"one"))).await.unwrap();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first, "one");
        // Three waiting chunks and the end come out as one frame, then the end.
        for piece in [&b"a"[..], b"b", b"c", b""] {
            sender.send(Ok(Bytes::from_static(piece))).await.unwrap();
        }
        let joined = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(joined, "abc");
        assert!(body.frame().await.is_none());
        assert!(body.is_end_stream());

        // An error behind waiting chunks follows the chunks.
        let (sender, mut body) = WorkerBody::stream();
        sender.send(Ok(Bytes::from_static(b"x"))).await.unwrap();
        sender.send(Ok(Bytes::from_static(b"y"))).await.unwrap();
        sender
            .send(Err(io::Error::other("worker died")))
            .await
            .unwrap();
        let joined = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(joined, "xy");
        assert!(body.frame().await.unwrap().is_err());
        assert!(body.frame().await.is_none());

        // Frames stop growing at JOIN_BYTES.
        let (sender, mut body) = WorkerBody::stream();
        let large = Bytes::from(vec![7_u8; JOIN_BYTES / 2]);
        for _ in 0..STREAM_CHUNKS_IN_FLIGHT {
            sender.send(Ok(large.clone())).await.unwrap();
        }
        drop(sender);
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(frame.len(), JOIN_BYTES);
    }

    #[tokio::test]
    async fn dropping_a_worker_body_tells_its_sender() {
        let (sender, body) = WorkerBody::channel(3);
        drop(body);
        assert!(sender.is_closed());
        assert!(sender.send(Ok(Bytes::from_static(b"abc"))).is_err());
    }

    #[tokio::test]
    async fn dropping_body_releases_the_open_file() {
        let fixture = TempFile::with_bytes(b"owned").await;
        let file = File::open(&fixture.path).await.expect("open body fixture");
        let body = ResponseBody::file(file, 5);
        drop(body);

        // This assertion is strongest on Windows, where a leaked or retained
        // handle commonly prevents replacement. It is still a useful ownership
        // check on Unix and mirrors what disconnect does by dropping the body.
        let replacement = fixture.path.with_extension("replacement");
        std::fs::rename(&fixture.path, &replacement).expect("body drop releases file ownership");
        std::fs::rename(&replacement, &fixture.path).expect("restore fixture name");
    }
}
