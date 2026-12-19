//! The body of a request from a client, whichever protocol carried it.
//!
//! HTTP/1.1 and HTTP/2 bodies are hyper's `Incoming`; HTTP/3 bodies come from
//! an h3 request stream (`src/http3.rs`). Every handler reads one type, so the
//! routing, admission and backend code is shared by all three protocols.

use std::{
    error::Error as StdError,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};

/// A failure while reading a request body. Handlers only report it, so its
/// source is kept for logging and nothing else.
pub type RequestBodyError = Box<dyn StdError + Send + Sync>;

pub enum RequestBody {
    Hyper(Incoming),
    /// Boxed so that the far more common HTTP/1.1 and HTTP/2 requests are
    /// not sized for an h3 stream's state.
    Http3(Box<crate::http3::RecvBody>),
}

impl From<Incoming> for RequestBody {
    fn from(body: Incoming) -> Self {
        Self::Hyper(body)
    }
}

impl std::fmt::Debug for RequestBody {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hyper(body) => body.fmt(formatter),
            Self::Http3(_) => formatter.write_str("RequestBody::Http3"),
        }
    }
}

impl Body for RequestBody {
    type Data = Bytes;
    type Error = RequestBodyError;

    #[inline]
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Hyper(body) => match Pin::new(body).poll_frame(cx) {
                Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(Box::new(error)))),
                Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
            Self::Http3(body) => body.poll_frame(cx),
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        match self {
            Self::Hyper(body) => body.is_end_stream(),
            Self::Http3(body) => body.is_end_stream(),
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Hyper(body) => body.size_hint(),
            Self::Http3(body) => body.size_hint(),
        }
    }
}
