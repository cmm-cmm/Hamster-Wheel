use std::{convert::Infallible, path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use hyper::{
    Request, Response, StatusCode,
    header::{CONTENT_TYPE, HeaderName, HeaderValue, SERVER},
};

#[cfg(test)]
use crate::body_budget::BodyBudget;
use crate::{
    access::AccessPolicy,
    compression::{CompressCache, Compression},
    config::SERVER_NAME,
    content_coding::Precompressed,
    fastcgi::FastCgiBackend,
    php_worker::PhpWorkerPool,
    proxy::{Upstream, UpstreamGroup},
    redirect::Redirect,
    request_body::RequestBody,
    response_body::ResponseBody,
    sendfile::Sendfile,
    static_files,
    static_files::StaticIo,
    transport::ConnectionInfo,
};

/// Response headers a location sets (`headers` in its configuration).
pub(crate) type LocationHeaders = Arc<[(HeaderName, HeaderValue)]>;

pub(crate) type HandlerResponse = Response<ResponseBody>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandlerKind {
    Static,
    Simple,
    PhpWorker,
    Proxy,
    FastCgi,
    Redirect,
    #[cfg(test)]
    TransportEcho,
    #[cfg(test)]
    BodyEcho,
    #[cfg(test)]
    ShortFile,
}

#[derive(Clone)]
pub enum Handler {
    Static {
        document_root: Arc<PathBuf>,
        access: Arc<AccessPolicy>,
        /// Decided once per generation by [`StaticIo::runs_inline`].
        inline: bool,
        precompressed: Precompressed,
        /// Whole-file responses carry their file's version, for a
        /// compression cache wrapped around this handler.
        versioned: bool,
        /// Small files read whole, for this generation of the location.
        cache: Option<Arc<static_files::SmallFileCache>>,
    },
    Simple {
        status: StatusCode,
        body: &'static str,
    },
    PhpWorker {
        pool: Arc<PhpWorkerPool>,
        /// `php.sendfile_root`: responses naming a file with `X-Sendfile`
        /// are answered from it (doc/PHP_WORKER.md, "X-Sendfile").
        sendfile: Option<Arc<Sendfile>>,
    },
    Proxy {
        upstreams: Arc<UpstreamGroup>,
    },
    FastCgi {
        backend: Arc<FastCgiBackend>,
        access: Arc<AccessPolicy>,
    },
    Redirect(Arc<Redirect>),
    /// Any handler above, with runtime compression (doc/COMPRESSION.md).
    Compressed {
        inner: Box<Handler>,
        compression: Compression,
        /// Compressed copies of a static location's files (`compress_cache`).
        cache: Option<Arc<CompressCache>>,
    },
    /// Any handler above, with the location's own response headers set on
    /// every response it gives.
    WithHeaders {
        inner: Box<Handler>,
        headers: LocationHeaders,
    },
    #[cfg(test)]
    TransportEcho,
    /// Reconstructs a request body through the production PHP body path and
    /// echoes it, without needing a PHP distribution. `hold` keeps the body
    /// budget reservation alive after the response, so a test can observe the
    /// aggregate ceiling over real sockets.
    #[cfg(test)]
    BodyEcho {
        budget: Arc<BodyBudget>,
        hold: Option<Duration>,
    },
    /// Emits a response whose declared length exceeds the open file. This is a
    /// transport fault seam: the file body must error mid-stream and Hyper must
    /// close the connection instead of accepting a subsequent request on it.
    #[cfg(test)]
    ShortFile {
        path: Arc<PathBuf>,
        declared_length: u64,
    },
}

impl Handler {
    pub fn static_files(document_root: Arc<PathBuf>) -> Self {
        Self::static_files_with_access(document_root, Arc::new(AccessPolicy::default()))
    }

    pub(crate) fn static_files_with_access(
        document_root: Arc<PathBuf>,
        access: Arc<AccessPolicy>,
    ) -> Self {
        Self::static_files_with_io(document_root, access, StaticIo::Auto)
    }

    pub(crate) fn static_files_with_io(
        document_root: Arc<PathBuf>,
        access: Arc<AccessPolicy>,
        io: StaticIo,
    ) -> Self {
        Self::static_files_with_options(document_root, access, io, Precompressed::default())
    }

    pub(crate) fn static_files_with_options(
        document_root: Arc<PathBuf>,
        access: Arc<AccessPolicy>,
        io: StaticIo,
        precompressed: Precompressed,
    ) -> Self {
        let inline = io.runs_inline(&document_root);
        let cache = static_files::SmallFileCache::for_location(io, inline, &document_root);
        Self::Static {
            document_root,
            access,
            inline,
            precompressed,
            versioned: false,
            cache: cache.map(Arc::new),
        }
    }

    pub const fn simple(status: StatusCode, body: &'static str) -> Self {
        Self::Simple { status, body }
    }

    pub const fn not_found() -> Self {
        Self::simple(StatusCode::NOT_FOUND, "Not Found")
    }

    pub fn php_worker(pool: Arc<PhpWorkerPool>) -> Self {
        Self::PhpWorker {
            pool,
            sendfile: None,
        }
    }

    pub(crate) fn php_worker_with_sendfile(
        pool: Arc<PhpWorkerPool>,
        sendfile: Option<Arc<Sendfile>>,
    ) -> Self {
        Self::PhpWorker { pool, sendfile }
    }

    pub fn proxy(upstream: Arc<Upstream>) -> Self {
        Self::proxy_group(UpstreamGroup::single(upstream))
    }

    pub const fn proxy_group(upstreams: Arc<UpstreamGroup>) -> Self {
        Self::Proxy { upstreams }
    }

    pub fn fastcgi(backend: Arc<FastCgiBackend>) -> Self {
        Self::fastcgi_with_access(backend, Arc::new(AccessPolicy::default()))
    }

    pub(crate) fn fastcgi_with_access(
        backend: Arc<FastCgiBackend>,
        access: Arc<AccessPolicy>,
    ) -> Self {
        Self::FastCgi { backend, access }
    }

    pub(crate) fn is_filesystem(&self) -> bool {
        match self {
            Self::Compressed { inner, .. } | Self::WithHeaders { inner, .. } => {
                inner.is_filesystem()
            }
            handler => matches!(handler, Self::Static { .. } | Self::FastCgi { .. }),
        }
    }

    /// Wraps `inner` so its responses are compressed when the request allows.
    pub fn compressed(inner: Self, compression: Compression) -> Self {
        Self::Compressed {
            inner: Box::new(inner),
            compression,
            cache: None,
        }
    }

    /// [`Self::compressed`] keeping up to `cache_bytes` of compressed copies
    /// when `inner` serves static files; any other handler, or zero bytes,
    /// keeps none.
    pub fn compressed_with_cache(inner: Self, compression: Compression, cache_bytes: u64) -> Self {
        let mut inner = inner;
        let cache = match &mut inner {
            Self::Static { versioned, .. } if cache_bytes > 0 => {
                *versioned = true;
                Some(Arc::new(CompressCache::new(cache_bytes)))
            }
            _ => None,
        };
        Self::Compressed {
            inner: Box::new(inner),
            compression,
            cache,
        }
    }

    /// Wraps `inner` so every response carries `headers`, replacing any
    /// value the handler or application set.
    pub fn with_headers(inner: Self, headers: LocationHeaders) -> Self {
        Self::WithHeaders {
            inner: Box::new(inner),
            headers,
        }
    }

    pub fn redirect(redirect: Redirect) -> Self {
        Self::Redirect(Arc::new(redirect))
    }

    #[cfg(test)]
    pub(crate) const fn transport_echo() -> Self {
        Self::TransportEcho
    }

    #[cfg(test)]
    pub(crate) fn body_echo(budget: Arc<BodyBudget>, hold: Option<Duration>) -> Self {
        Self::BodyEcho { budget, hold }
    }

    #[cfg(test)]
    pub(crate) fn short_file(path: Arc<PathBuf>, declared_length: u64) -> Self {
        Self::ShortFile {
            path,
            declared_length,
        }
    }

    pub fn kind(&self) -> HandlerKind {
        match self {
            Self::Compressed { inner, .. } | Self::WithHeaders { inner, .. } => inner.kind(),
            Self::Redirect(_) => HandlerKind::Redirect,
            Self::Static { .. } => HandlerKind::Static,
            Self::Simple { .. } => HandlerKind::Simple,
            Self::PhpWorker { .. } => HandlerKind::PhpWorker,
            Self::Proxy { .. } => HandlerKind::Proxy,
            Self::FastCgi { .. } => HandlerKind::FastCgi,
            #[cfg(test)]
            Self::TransportEcho => HandlerKind::TransportEcho,
            #[cfg(test)]
            Self::BodyEcho { .. } => HandlerKind::BodyEcho,
            #[cfg(test)]
            Self::ShortFile { .. } => HandlerKind::ShortFile,
        }
    }

    pub(crate) async fn serve(
        &self,
        request: Request<RequestBody>,
        connection: ConnectionInfo,
        body_read_timeout: Duration,
    ) -> Result<HandlerResponse, Infallible> {
        match self {
            Self::Static {
                document_root,
                access,
                inline,
                precompressed,
                versioned,
                cache,
            } => {
                static_files::serve(
                    request,
                    Arc::clone(document_root),
                    access,
                    *inline,
                    *precompressed,
                    *versioned,
                    cache.as_deref(),
                )
                .await
            }
            Self::Simple { status, body } => Ok(simple_response(*status, body)),
            Self::Redirect(redirect) => Ok(redirect.respond(&request)),
            Self::WithHeaders { inner, headers } => {
                let mut response =
                    Box::pin(inner.serve(request, connection, body_read_timeout)).await?;
                let target = response.headers_mut();
                for (name, value) in headers.iter() {
                    target.insert(name.clone(), value.clone());
                }
                Ok(response)
            }
            Self::Compressed {
                inner,
                compression,
                cache,
            } => {
                let negotiated = compression.negotiate(request.method(), request.headers());
                let response =
                    Box::pin(inner.serve(request, connection, body_read_timeout)).await?;
                Ok(negotiated.apply(response, cache.as_deref()).await)
            }
            Self::PhpWorker {
                pool,
                sendfile: None,
            } => Ok(pool
                .serve_http(request, connection, body_read_timeout)
                .await),
            // Boxed so the common case above keeps its future size.
            Self::PhpWorker {
                pool,
                sendfile: Some(sendfile),
            } => Ok(Box::pin(sendfile.serve(pool, request, connection, body_read_timeout)).await),
            // Boxed: these two futures are several times the size of the PHP
            // worker's, and every request's future is as large as the largest
            // branch, so leaving them inline makes each PHP or static request
            // copy kilobytes it never uses as hyper moves the future.
            Self::Proxy { upstreams } => {
                Ok(Box::pin(crate::proxy::serve(upstreams, request, connection)).await)
            }
            Self::FastCgi { backend, access } => Ok(Box::pin(crate::fastcgi::serve(
                backend,
                access,
                request,
                connection,
                body_read_timeout,
            ))
            .await),
            #[cfg(test)]
            Self::TransportEcho => Ok(transport_response(connection)),
            #[cfg(test)]
            Self::BodyEcho { budget, hold } => {
                Ok(crate::php_worker::PhpWorkerPool::test_body_echo(
                    request,
                    connection,
                    body_read_timeout,
                    budget,
                    *hold,
                )
                .await)
            }
            #[cfg(test)]
            Self::ShortFile {
                path,
                declared_length,
            } => {
                let file = tokio::fs::File::open(path.as_ref())
                    .await
                    .expect("open short-file test fixture");
                Ok(static_files::file_response(
                    path.as_ref(),
                    ResponseBody::file(file, *declared_length),
                    *declared_length,
                ))
            }
        }
    }

    #[cfg(feature = "profiling")]
    pub(crate) fn profiling_response(&self) -> HandlerResponse {
        match self {
            Self::Simple { status, body } => simple_response(*status, body),
            Self::Static { .. } => simple_response(StatusCode::OK, "Static"),
            Self::PhpWorker { .. } => simple_response(StatusCode::OK, "PHP Worker"),
            Self::Proxy { .. } => simple_response(StatusCode::OK, "Proxy"),
            Self::FastCgi { .. } => simple_response(StatusCode::OK, "FastCGI"),
            Self::Compressed { inner, .. } | Self::WithHeaders { inner, .. } => {
                inner.profiling_response()
            }
            Self::Redirect(_) => simple_response(StatusCode::PERMANENT_REDIRECT, "Redirect"),
            #[cfg(test)]
            Self::TransportEcho => simple_response(StatusCode::OK, "Transport Echo"),
            #[cfg(test)]
            Self::BodyEcho { .. } => simple_response(StatusCode::OK, "Body Echo"),
            #[cfg(test)]
            Self::ShortFile { .. } => simple_response(StatusCode::OK, "Short File"),
        }
    }
}

#[cfg(test)]
fn transport_response(connection: ConnectionInfo) -> HandlerResponse {
    let transport = connection.transport();
    let body = Bytes::from(format!(
        "peer={};local={};scheme={}",
        transport.peer_addr(),
        transport.local_addr(),
        connection.scheme().as_str()
    ));
    let mut response = Response::new(ResponseBody::buffered(body));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(SERVER, HeaderValue::from_static(SERVER_NAME));
    response
}

pub(crate) fn simple_response(status: StatusCode, body: &'static str) -> HandlerResponse {
    let mut response = Response::new(ResponseBody::buffered(Bytes::from_static(body.as_bytes())));
    *response.status_mut() = status;
    if status.is_client_error() || status.is_server_error() {
        // The body text is already the precise reason this status was chosen,
        // and every error status in the crate is built here, so carrying it on
        // the response is what lets the access log name the cause without
        // threading an argument through routing, static files, FastCGI, the
        // worker pool and the proxy. Taken off again by the logger.
        response
            .extensions_mut()
            .insert(crate::access_log::ErrorReason(body));
    }
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(SERVER, HeaderValue::from_static(SERVER_NAME));
    response
}
