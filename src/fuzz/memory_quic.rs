//! An in-memory QUIC transport for the `http3_connection` fuzz target.
//!
//! It implements h3's QUIC traits over byte buffers: the client's control
//! stream and request streams arrive whole from the fuzz input, and every
//! byte the server writes on a request stream is collected for the checks.
//! No packets, no crypto and no clock: under paused time the connection ends
//! through the server's own idle rule as soon as every stream is waiting.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use bytes::{Buf, Bytes};
use h3::{
    error::Code,
    quic::{self, ConnectionErrorIncoming, StreamErrorIncoming, StreamId, WriteBuf},
};

/// The bytes the server wrote on request streams, in the order written.
pub(super) type Output = Arc<Mutex<Vec<u8>>>;

pub(super) struct Connection {
    control: Option<Recv>,
    requests: VecDeque<Bidi>,
    opener: Opener,
}

impl Connection {
    /// `control` is the client's control stream after its type byte;
    /// `requests` are request streams, each ended by the client.
    pub(super) fn new(control: &[u8], requests: Vec<Bytes>, output: &Output) -> Self {
        // A control stream starts with its type, 0x00 (RFC 9114 section
        // 6.2.1), and a well-behaved client never finishes it.
        let mut stream = Vec::with_capacity(control.len() + 1);
        stream.push(0x00);
        stream.extend_from_slice(control);
        Self {
            control: Some(Recv::new(2, Bytes::from(stream), false)),
            requests: requests
                .into_iter()
                .enumerate()
                .map(|(index, data)| Bidi {
                    recv: Recv::new(index as u64 * 4, data, true),
                    send: Send {
                        id: id(index as u64 * 4),
                        output: Some(Arc::clone(output)),
                    },
                })
                .collect(),
            opener: Opener { next: 3 },
        }
    }
}

fn id(value: u64) -> StreamId {
    StreamId::try_from(value).expect("a stream id below 2^62")
}

pub(super) struct Recv {
    id: StreamId,
    data: Option<Bytes>,
    finished: bool,
}

impl Recv {
    fn new(stream: u64, data: Bytes, finished: bool) -> Self {
        Self {
            id: id(stream),
            data: (!data.is_empty()).then_some(data),
            finished,
        }
    }
}

impl quic::RecvStream for Recv {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        match self.data.take() {
            Some(data) => Poll::Ready(Ok(Some(data))),
            None if self.finished => Poll::Ready(Ok(None)),
            // Nothing will ever arrive; the server's deadlines end it.
            None => Poll::Pending,
        }
    }

    fn stop_sending(&mut self, _error_code: u64) {
        self.data = None;
        self.finished = true;
    }

    fn recv_id(&self) -> StreamId {
        self.id
    }
}

pub(super) struct Send {
    id: StreamId,
    /// Request streams record what the server sends; its own control and
    /// QPACK streams do not.
    output: Option<Output>,
}

impl quic::SendStream<Bytes> for Send {
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        Poll::Ready(Ok(()))
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(&mut self, data: T) -> Result<(), StreamErrorIncoming> {
        let mut data = data.into();
        if let Some(output) = &self.output {
            let mut output = output.lock().expect("fuzz output");
            while data.has_remaining() {
                let chunk = data.chunk();
                output.extend_from_slice(chunk);
                let length = chunk.len();
                data.advance(length);
            }
        }
        Ok(())
    }

    fn poll_finish(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        Poll::Ready(Ok(()))
    }

    fn reset(&mut self, _reset_code: u64) {}

    fn send_id(&self) -> StreamId {
        self.id
    }
}

pub(super) struct Bidi {
    send: Send,
    recv: Recv,
}

impl quic::SendStream<Bytes> for Bidi {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_ready(cx)
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(&mut self, data: T) -> Result<(), StreamErrorIncoming> {
        self.send.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.send.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.send.send_id()
    }
}

impl quic::RecvStream for Bidi {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        self.recv.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.recv.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.recv.recv_id()
    }
}

impl quic::BidiStream<Bytes> for Bidi {
    type SendStream = Send;
    type RecvStream = Recv;

    fn split(self) -> (Self::SendStream, Self::RecvStream) {
        (self.send, self.recv)
    }
}

/// Opens the server's own unidirectional streams (control, QPACK), whose
/// bytes are discarded. The server never opens a bidirectional stream.
#[derive(Clone)]
pub(super) struct Opener {
    next: u64,
}

impl quic::OpenStreams<Bytes> for Opener {
    type BidiStream = Bidi;
    type SendStream = Send;

    fn poll_open_bidi(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        Poll::Pending
    }

    fn poll_open_send(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        let stream = Send {
            id: id(self.next),
            output: None,
        };
        self.next += 4;
        Poll::Ready(Ok(stream))
    }

    fn close(&mut self, _code: Code, _reason: &[u8]) {}
}

impl quic::OpenStreams<Bytes> for Connection {
    type BidiStream = Bidi;
    type SendStream = Send;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        self.opener.poll_open_bidi(cx)
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        self.opener.poll_open_send(cx)
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        self.opener.close(code, reason);
    }
}

impl quic::Connection<Bytes> for Connection {
    type RecvStream = Recv;
    type OpenStreams = Opener;

    fn poll_accept_recv(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        match self.control.take() {
            Some(stream) => Poll::Ready(Ok(stream)),
            None => Poll::Pending,
        }
    }

    fn poll_accept_bidi(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        match self.requests.pop_front() {
            Some(stream) => Poll::Ready(Ok(stream)),
            None => Poll::Pending,
        }
    }

    fn opener(&self) -> Self::OpenStreams {
        self.opener.clone()
    }
}
