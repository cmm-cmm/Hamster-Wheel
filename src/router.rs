use std::{
    cmp::Reverse,
    fmt,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use hyper::{
    HeaderMap, Request, StatusCode, Version,
    header::{HOST, HeaderValue},
};

pub use crate::handler::{Handler, HandlerKind};
use crate::{
    access::AccessPolicy,
    handler::{HandlerResponse, simple_response},
    request_body::RequestBody,
    static_files::{PathError, decode_segments},
    tls::CertificateScope,
    transport::{ConnectionInfo, Scheme},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteError {
    MissingHost,
    InvalidHost,
    UnknownHost,
    InvalidPath,
    PathTraversal,
    /// The effective authority is not covered by the certificate this TLS
    /// connection presented (RFC 9110 sections 4.3.3 and 15.5.20).
    Misdirected,
    Denied,
}

impl RouteError {
    const fn status(self) -> StatusCode {
        match self {
            Self::MissingHost | Self::InvalidHost | Self::InvalidPath => StatusCode::BAD_REQUEST,
            Self::PathTraversal => StatusCode::FORBIDDEN,
            Self::UnknownHost | Self::Denied => StatusCode::NOT_FOUND,
            Self::Misdirected => StatusCode::MISDIRECTED_REQUEST,
        }
    }

    const fn message(self) -> &'static str {
        match self {
            Self::MissingHost => "Missing Host",
            Self::InvalidHost => "Invalid Host",
            Self::UnknownHost => "Unknown Host",
            Self::InvalidPath => "Invalid Path",
            Self::PathTraversal => "Forbidden",
            Self::Misdirected => "Misdirected Request",
            Self::Denied => "Not Found",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouterBuildError {
    InvalidHostname(String),
    DuplicateHostname(String),
    InvalidLocation(String),
    DuplicateLocation(String),
}

impl fmt::Display for RouterBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHostname(hostname) => write!(formatter, "invalid hostname: {hostname}"),
            Self::DuplicateHostname(hostname) => {
                write!(formatter, "duplicate hostname: {hostname}")
            }
            Self::InvalidLocation(prefix) => write!(formatter, "invalid location: {prefix}"),
            Self::DuplicateLocation(prefix) => write!(formatter, "duplicate location: {prefix}"),
        }
    }
}

impl std::error::Error for RouterBuildError {}

#[derive(Clone)]
pub struct LocationRouter {
    locations: Vec<Location>,
    fallback: Handler,
    access: Arc<AccessPolicy>,
}

#[derive(Clone)]
struct Location {
    prefix: Box<str>,
    handler: Handler,
}

impl LocationRouter {
    pub fn new(
        locations: Vec<(&str, Handler)>,
        fallback: Handler,
    ) -> Result<Self, RouterBuildError> {
        Self::with_access(locations, fallback, Arc::new(AccessPolicy::default()))
    }

    pub(crate) fn with_access(
        locations: Vec<(&str, Handler)>,
        fallback: Handler,
        access: Arc<AccessPolicy>,
    ) -> Result<Self, RouterBuildError> {
        let mut compiled = Vec::<Location>::with_capacity(locations.len());
        for (prefix, handler) in locations {
            let prefix = normalize_location(prefix)?;
            if compiled
                .iter()
                .any(|location| location.prefix.as_ref() == prefix)
            {
                return Err(RouterBuildError::DuplicateLocation(prefix));
            }
            compiled.push(Location {
                prefix: prefix.into_boxed_str(),
                handler,
            });
        }
        compiled.sort_unstable_by_key(|location| Reverse(location.prefix.len()));
        Ok(Self {
            locations: compiled,
            fallback,
            access,
        })
    }

    pub fn route(&self, path: &str) -> Result<&Handler, RouteError> {
        if !path.starts_with('/') {
            return Err(RouteError::InvalidPath);
        }
        let handler = self
            .locations
            .iter()
            .find(|location| location_matches(&location.prefix, path))
            .map_or(&self.fallback, |location| &location.handler);
        if self.access.has_rules() || handler.is_filesystem() {
            let segments = decode_segments(path).map_err(|error| match error {
                PathError::InvalidEncoding => RouteError::InvalidPath,
                PathError::Traversal => RouteError::PathTraversal,
            })?;
            if self.access.denies_uri(&segments)
                || (handler.is_filesystem() && self.access.denies_filesystem_uri(&segments))
            {
                return Err(RouteError::Denied);
            }
        }
        Ok(handler)
    }
}

#[derive(Clone)]
pub struct VirtualHost {
    hostname: Box<str>,
    locations: Arc<LocationRouter>,
}

impl VirtualHost {
    pub fn new(hostname: &str, locations: Arc<LocationRouter>) -> Result<Self, RouterBuildError> {
        if !valid_hostname(hostname) {
            return Err(RouterBuildError::InvalidHostname(hostname.to_owned()));
        }
        Ok(Self {
            hostname: hostname.to_ascii_lowercase().into_boxed_str(),
            locations,
        })
    }
}

pub struct HostRouter {
    hosts: Vec<VirtualHost>,
    /// Serves a hostname no entry of `hosts` has (`hosts.default`); an index
    /// into `hosts`.
    default_host: Option<usize>,
    /// Whether an unknown host has been reported in the log yet.
    unknown_host_reported: AtomicBool,
    /// Answers every cleartext request to a configured host with a redirect
    /// to HTTPS instead of routing it (`server.tls.redirect_cleartext`).
    cleartext_redirect: Option<Arc<crate::redirect::Redirect>>,
}

impl HostRouter {
    pub fn new(hosts: Vec<VirtualHost>) -> Result<Self, RouterBuildError> {
        for (index, host) in hosts.iter().enumerate() {
            if hosts[..index]
                .iter()
                .any(|existing| existing.hostname == host.hostname)
            {
                return Err(RouterBuildError::DuplicateHostname(
                    host.hostname.to_string(),
                ));
            }
        }
        Ok(Self {
            hosts,
            default_host: None,
            unknown_host_reported: AtomicBool::new(false),
            cleartext_redirect: None,
        })
    }

    pub fn default_static(document_root: Arc<PathBuf>) -> Result<Self, RouterBuildError> {
        let locations = Arc::new(LocationRouter::new(
            vec![
                ("/api", Handler::not_found()),
                ("/", Handler::static_files(document_root)),
            ],
            Handler::not_found(),
        )?);
        Self::new(vec![
            VirtualHost::new("localhost", Arc::clone(&locations))?,
            VirtualHost::new("127.0.0.1", locations)?,
        ])
    }

    /// Has the host named `hostname` serve every name not configured.
    pub(crate) fn with_default_host(mut self, hostname: Option<&str>) -> Self {
        self.default_host = hostname.and_then(|hostname| {
            self.hosts
                .iter()
                .position(|host| host.hostname.eq_ignore_ascii_case(hostname))
        });
        self
    }

    /// Reports the first request for a host nobody configured. The usual case
    /// is a new deployment opened by its IP address or its real domain while
    /// the file still says `localhost`, where the 404 alone reads as a missing
    /// page. Once, because scanners send any number of these.
    fn note_unknown_host(&self, request: &Request<RequestBody>) {
        if self.unknown_host_reported.swap(true, Ordering::Relaxed) {
            return;
        }
        let hostname = request_hostname(request.headers()).unwrap_or("?");
        log_warn!(
            "A request for host {hostname:?} was answered 404 Unknown Host: no [[hosts]] entry has that name. \
             Add it to aliases, or set default = true on the host that should serve any name (reported once)"
        );
    }

    pub(crate) fn with_cleartext_redirect(
        mut self,
        redirect: Option<Arc<crate::redirect::Redirect>>,
    ) -> Self {
        self.cleartext_redirect = redirect;
        self
    }

    pub(crate) fn cleartext_redirect(&self) -> Option<&crate::redirect::Redirect> {
        self.cleartext_redirect.as_deref()
    }

    pub fn find_host(&self, headers: &HeaderMap) -> Result<&LocationRouter, RouteError> {
        let hostname = request_hostname(headers)?;
        self.find_hostname(hostname)
    }

    fn find_hostname(&self, hostname: &str) -> Result<&LocationRouter, RouteError> {
        self.find_named(hostname)
            .or_else(|| self.hosts.get(self.default_host?))
            .map(|host| host.locations.as_ref())
            .ok_or(RouteError::UnknownHost)
    }

    fn find_named(&self, hostname: &str) -> Option<&VirtualHost> {
        self.hosts
            .iter()
            .find(|host| host.hostname.eq_ignore_ascii_case(hostname))
    }

    pub fn route(&self, headers: &HeaderMap, path: &str) -> Result<&Handler, RouteError> {
        self.find_host(headers)?.route(path)
    }

    pub(crate) async fn serve(
        &self,
        mut request: Request<RequestBody>,
        connection: ConnectionInfo,
        body_read_timeout: Duration,
        scope: Option<&CertificateScope>,
    ) -> Result<HandlerResponse, std::convert::Infallible> {
        let routed = self.route_request(&mut request, scope);
        if connection.scheme() == Scheme::Http
            && let Some(redirect) = &self.cleartext_redirect
        {
            // Only after routing accepted the host, so an unknown or malformed
            // host is refused exactly as it would be over HTTPS, and the
            // Location never names a host this server does not serve. A
            // location that denies the path still redirects: HTTPS denies it.
            // The default host does not count here: it takes any name, and a
            // redirect to a name the client made up is not worth sending.
            let named = request_hostname(request.headers())
                .is_ok_and(|hostname| self.find_named(hostname).is_some());
            let routed = if !named && matches!(routed, Ok(_) | Err(RouteError::Denied)) {
                Err(RouteError::UnknownHost)
            } else {
                routed
            };
            if matches!(routed, Err(RouteError::UnknownHost)) {
                self.note_unknown_host(&request);
            }
            return Ok(match routed {
                Ok(_) | Err(RouteError::Denied) => redirect.respond(&request),
                Err(error) => simple_response(error.status(), error.message()),
            });
        }
        let handler = match routed {
            Ok(handler) => handler,
            Err(error) => {
                if error == RouteError::UnknownHost {
                    self.note_unknown_host(&request);
                }
                return Ok(simple_response(error.status(), error.message()));
            }
        };
        handler.serve(request, connection, body_read_timeout).await
    }

    /// `scope` is the presented certificate's scope on a TLS connection and
    /// `None` on cleartext. It is checked after the authority is validated
    /// (malformed stays 400) and before virtual-host lookup, so a 421 says
    /// nothing about which hosts exist.
    fn route_request<B>(
        &self,
        request: &mut Request<B>,
        scope: Option<&CertificateScope>,
    ) -> Result<&Handler, RouteError> {
        let authorize = |hostname: &str| match scope {
            Some(scope) if !scope.covers(hostname) => Err(RouteError::Misdirected),
            _ => Ok(()),
        };
        // HTTP/2 and HTTP/3 carry the authority in `:authority`, which hyper
        // and h3 place in the URI, and a client need not send Host at all.
        // When both are present they must name the same thing (RFC 9113
        // section 8.3.1, RFC 9114 section 4.3.1); treating a mismatch as
        // malformed means a handler never sees a Host other than the
        // authority that selected its virtual host.
        if matches!(request.version(), Version::HTTP_2 | Version::HTTP_3)
            && let Some(authority) = request.uri().authority().cloned()
        {
            let hostname = parse_authority(authority.as_str())?;
            let mut values = request.headers().get_all(HOST).iter();
            if let Some(host) = values.next()
                && (values.next().is_some()
                    || !host
                        .as_bytes()
                        .eq_ignore_ascii_case(authority.as_str().as_bytes()))
            {
                return Err(RouteError::InvalidHost);
            }
            let host =
                HeaderValue::from_str(authority.as_str()).map_err(|_| RouteError::InvalidHost)?;
            authorize(hostname)?;
            request.headers_mut().insert(HOST, host);
            let locations = self.find_hostname(hostname)?;
            return locations.route(request.uri().path());
        }
        // HTTP/1.1 still requires exactly one valid Host field for every
        // request. For absolute-form, however, RFC 9112 requires an origin
        // server to ignore that field's identity and use the request-target
        // authority. Replace Host before routing so handlers cannot observe a
        // different authority from the one that selected their virtual host.
        let target_authority = if request.uri().scheme().is_some() {
            Some(
                request
                    .uri()
                    .authority()
                    .cloned()
                    .ok_or(RouteError::InvalidHost)?,
            )
        } else {
            None
        };
        let received_hostname = request_hostname(request.headers())?;
        let locations = if let Some(authority) = target_authority {
            let hostname = parse_authority(authority.as_str())?;
            let host =
                HeaderValue::from_str(authority.as_str()).map_err(|_| RouteError::InvalidHost)?;
            authorize(hostname)?;
            request.headers_mut().insert(HOST, host);
            self.find_hostname(hostname)?
        } else {
            authorize(received_hostname)?;
            self.find_hostname(received_hostname)?
        };
        locations.route(request.uri().path())
    }

    #[cfg(feature = "profiling")]
    pub fn profiling_handler_kind(
        &self,
        headers: &HeaderMap,
        path: &str,
    ) -> Result<HandlerKind, RouteError> {
        self.route(headers, path).map(Handler::kind)
    }

    #[cfg(feature = "profiling")]
    pub(crate) fn profiling_response(
        &self,
        headers: &HeaderMap,
        path: &str,
    ) -> Result<HandlerResponse, RouteError> {
        self.route(headers, path).map(Handler::profiling_response)
    }
}

fn request_hostname(headers: &HeaderMap) -> Result<&str, RouteError> {
    let mut values = headers.get_all(HOST).iter();
    let value = values.next().ok_or(RouteError::MissingHost)?;
    if values.next().is_some() {
        return Err(RouteError::InvalidHost);
    }
    parse_host(value)
}

fn parse_host(value: &HeaderValue) -> Result<&str, RouteError> {
    let authority = value.to_str().map_err(|_| RouteError::InvalidHost)?;
    parse_authority(authority)
}

/// The host name of an authority that routing has accepted, without its port.
pub(crate) fn hostname_of(authority: &str) -> Result<&str, RouteError> {
    parse_authority(authority)
}

fn parse_authority(authority: &str) -> Result<&str, RouteError> {
    let (hostname, port) = match authority.rsplit_once(':') {
        Some((hostname, port)) => (hostname, Some(port)),
        None => (authority, None),
    };
    if !valid_hostname(hostname) {
        return Err(RouteError::InvalidHost);
    }
    if let Some(port) = port
        && (port.is_empty()
            || !port.bytes().all(|byte| byte.is_ascii_digit())
            || port.parse::<u16>().is_err())
    {
        return Err(RouteError::InvalidHost);
    }
    Ok(hostname)
}

/// One pass over the bytes: non-empty labels of at most 63 ASCII letters,
/// digits and hyphens, not starting or ending with a hyphen, at most 253 bytes
/// in all. It runs for the `Host` of every request.
pub(crate) fn valid_hostname(hostname: &str) -> bool {
    let bytes = hostname.as_bytes();
    if bytes.is_empty() || bytes.len() > 253 {
        return false;
    }
    let mut label_length = 0usize;
    let mut previous = b'.';
    for &byte in bytes {
        if byte == b'.' {
            if label_length == 0 || previous == b'-' {
                return false;
            }
            label_length = 0;
        } else {
            if !(byte.is_ascii_alphanumeric() || byte == b'-')
                || (label_length == 0 && byte == b'-')
            {
                return false;
            }
            label_length += 1;
            if label_length > 63 {
                return false;
            }
        }
        previous = byte;
    }
    label_length != 0 && previous != b'-'
}

pub(crate) fn normalize_location(prefix: &str) -> Result<String, RouterBuildError> {
    if !prefix.starts_with('/') || prefix.contains(['?', '#', '\0', '\\']) {
        return Err(RouterBuildError::InvalidLocation(prefix.to_owned()));
    }
    let normalized = prefix.trim_end_matches('/');
    Ok(if normalized.is_empty() {
        "/".to_owned()
    } else {
        normalized.to_owned()
    })
}

fn location_matches(prefix: &str, path: &str) -> bool {
    prefix == "/"
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|remainder| remainder.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_router() -> HostRouter {
        let locations = Arc::new(
            LocationRouter::new(
                vec![
                    ("/", Handler::simple(StatusCode::OK, "root")),
                    ("/api", Handler::simple(StatusCode::OK, "api")),
                    ("/api/admin", Handler::simple(StatusCode::OK, "admin")),
                ],
                Handler::not_found(),
            )
            .unwrap(),
        );
        HostRouter::new(vec![VirtualHost::new("example.test", locations).unwrap()]).unwrap()
    }

    fn headers(host: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert(HOST, HeaderValue::from_str(host).unwrap());
        }
        headers
    }

    #[test]
    fn matches_known_host_case_insensitively_and_ignores_port() {
        let router = test_router();
        for host in ["example.test", "EXAMPLE.TEST", "Example.Test:8080"] {
            assert!(router.find_host(&headers(Some(host))).is_ok(), "{host}");
        }
    }

    #[test]
    fn distinguishes_missing_invalid_and_unknown_hosts() {
        let router = test_router();
        assert!(matches!(
            router.find_host(&headers(None)),
            Err(RouteError::MissingHost)
        ));
        assert!(matches!(
            router.find_host(&headers(Some("example.test:99999"))),
            Err(RouteError::InvalidHost)
        ));
        assert!(matches!(
            router.find_host(&headers(Some("unknown.test"))),
            Err(RouteError::UnknownHost)
        ));

        let mut duplicate = headers(Some("example.test"));
        duplicate.append(HOST, HeaderValue::from_static("example.test"));
        assert!(matches!(
            router.find_host(&duplicate),
            Err(RouteError::InvalidHost)
        ));
    }

    #[test]
    fn uses_longest_segment_prefix() {
        let router = test_router();
        let headers = headers(Some("example.test"));
        assert_eq!(
            router.route(&headers, "/").unwrap().kind(),
            HandlerKind::Simple
        );
        let admin = router.route(&headers, "/api/admin/users").unwrap();
        let api = router.route(&headers, "/api/users").unwrap();
        assert!(matches!(admin, Handler::Simple { body: "admin", .. }));
        assert!(matches!(api, Handler::Simple { body: "api", .. }));
        assert!(matches!(
            router.route(&headers, "/apix").unwrap(),
            Handler::Simple { body: "root", .. }
        ));
    }

    #[test]
    fn rejects_invalid_request_and_configuration_paths() {
        let router = test_router();
        assert!(matches!(
            router.route(&headers(Some("example.test")), "api"),
            Err(RouteError::InvalidPath)
        ));
        assert!(
            LocationRouter::new(vec![("api", Handler::not_found())], Handler::not_found()).is_err()
        );
    }

    #[test]
    fn rejects_duplicate_hosts_and_locations() {
        let locations = Arc::new(LocationRouter::new(Vec::new(), Handler::not_found()).unwrap());
        let first = VirtualHost::new("example.test", Arc::clone(&locations)).unwrap();
        let duplicate = VirtualHost::new("EXAMPLE.TEST", locations).unwrap();
        assert!(HostRouter::new(vec![first, duplicate]).is_err());
        assert!(
            LocationRouter::new(
                vec![
                    ("/api", Handler::not_found()),
                    ("/api/", Handler::not_found())
                ],
                Handler::not_found()
            )
            .is_err()
        );
    }

    #[test]
    fn absolute_form_replaces_host_before_routing_and_downstream_dispatch() {
        let router = test_router();
        let mut request = Request::builder()
            .uri("http://EXAMPLE.TEST:8443/api?value=1")
            .header(HOST, "other.test:9000")
            .body(())
            .unwrap();

        let handler = router.route_request(&mut request, None).unwrap();

        assert!(matches!(handler, Handler::Simple { body: "api", .. }));
        assert_eq!(request.headers().get_all(HOST).iter().count(), 1);
        assert_eq!(request.headers()[HOST], "EXAMPLE.TEST:8443");
        assert_eq!(request.uri().authority().unwrap(), "EXAMPLE.TEST:8443");
    }

    #[test]
    fn origin_form_keeps_the_validated_host_as_effective_authority() {
        let router = test_router();
        let mut request = Request::builder()
            .uri("/api")
            .header(HOST, "Example.Test:8080")
            .body(())
            .unwrap();

        let handler = router.route_request(&mut request, None).unwrap();

        assert!(matches!(handler, Handler::Simple { body: "api", .. }));
        assert_eq!(request.headers()[HOST], "Example.Test:8080");
        assert!(request.uri().authority().is_none());
    }

    #[test]
    fn absolute_form_still_requires_one_valid_host_field() {
        let router = test_router();
        let mut missing = Request::builder()
            .uri("http://example.test/api")
            .body(())
            .unwrap();
        assert!(matches!(
            router.route_request(&mut missing, None),
            Err(RouteError::MissingHost)
        ));

        let mut invalid = Request::builder()
            .uri("http://example.test/api")
            .header(HOST, "bad_host")
            .body(())
            .unwrap();
        assert!(matches!(
            router.route_request(&mut invalid, None),
            Err(RouteError::InvalidHost)
        ));

        let mut duplicate = Request::builder()
            .uri("http://example.test/api")
            .header(HOST, "example.test")
            .body(())
            .unwrap();
        duplicate
            .headers_mut()
            .append(HOST, HeaderValue::from_static("example.test"));
        assert!(matches!(
            router.route_request(&mut duplicate, None),
            Err(RouteError::InvalidHost)
        ));
    }

    #[test]
    fn absolute_form_rejects_invalid_and_unknown_target_authority() {
        let router = test_router();
        let mut invalid = Request::builder()
            .uri("http://example.test:99999/api")
            .header(HOST, "example.test")
            .body(())
            .unwrap();
        assert!(matches!(
            router.route_request(&mut invalid, None),
            Err(RouteError::InvalidHost)
        ));

        let mut unknown = Request::builder()
            .uri("http://unknown.test/api")
            .header(HOST, "example.test")
            .body(())
            .unwrap();
        assert!(matches!(
            router.route_request(&mut unknown, None),
            Err(RouteError::UnknownHost)
        ));
    }

    #[test]
    fn a_tls_connection_serves_only_hosts_its_certificate_covers() {
        let router = test_router();
        let scope = CertificateScope::for_names(&["example.test"]);
        let request = |uri: &str, host: &str| {
            Request::builder()
                .uri(uri)
                .header(HOST, host)
                .body(())
                .unwrap()
        };

        let mut covered = request("/api", "EXAMPLE.test:8443");
        assert!(matches!(
            router.route_request(&mut covered, Some(&scope)),
            Ok(Handler::Simple { body: "api", .. })
        ));

        // Not covered: refused before lookup, whether or not the host exists.
        let narrow = CertificateScope::for_names(&["other.test"]);
        let mut configured = request("/api", "example.test");
        assert!(matches!(
            router.route_request(&mut configured, Some(&narrow)),
            Err(RouteError::Misdirected)
        ));
        let mut unknown = request("/api", "unknown.test");
        assert!(matches!(
            router.route_request(&mut unknown, Some(&scope)),
            Err(RouteError::Misdirected)
        ));
        // Cleartext has no scope and keeps the existing answers.
        let mut cleartext = request("/api", "unknown.test");
        assert!(matches!(
            router.route_request(&mut cleartext, None),
            Err(RouteError::UnknownHost)
        ));
        // A malformed authority is still 400, not 421.
        let mut malformed = request("/api", "bad_host");
        assert!(matches!(
            router.route_request(&mut malformed, Some(&scope)),
            Err(RouteError::InvalidHost)
        ));

        // Absolute-form is judged by its target authority, not Host, and a
        // refused request keeps its original Host.
        let mut absolute = request("https://unknown.test/api", "example.test");
        assert!(matches!(
            router.route_request(&mut absolute, Some(&scope)),
            Err(RouteError::Misdirected)
        ));
        assert_eq!(absolute.headers()[HOST], "example.test");
        let mut absolute_covered = request("https://example.test/api", "other.test");
        assert!(
            router
                .route_request(&mut absolute_covered, Some(&scope))
                .is_ok()
        );
        assert_eq!(
            RouteError::Misdirected.status(),
            StatusCode::MISDIRECTED_REQUEST
        );
    }

    /// The label-splitting form the one-pass check replaced.
    fn split_valid_hostname(hostname: &str) -> bool {
        !hostname.is_empty()
            && hostname.len() <= 253
            && hostname.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
    }

    #[test]
    fn the_one_pass_hostname_check_agrees_with_the_label_split() {
        let long_label = "a".repeat(63);
        let too_long_label = "a".repeat(64);
        let long_name = format!("{long_label}.{long_label}.{long_label}.{}", "b".repeat(61));
        let too_long_name = format!("{long_name}c");
        let mut cases: Vec<String> = [
            "",
            ".",
            "..",
            "a",
            "-",
            "a-",
            "-a",
            "a-b",
            "a.b",
            "a..b",
            ".a",
            "a.",
            "a.-b",
            "a-.b",
            "localhost",
            "127.0.0.1",
            "xn--bcher-kva.example",
            "exa_mple.com",
            "ex ample",
            "example.com:80",
            "[::1]",
            "caf\u{e9}.example",
            "A.B-C.d9",
        ]
        .iter()
        .map(|case| (*case).to_owned())
        .collect();
        cases.extend([long_label, too_long_label, long_name, too_long_name]);
        // Every short string over a small alphabet that includes each edge.
        let alphabet = ['a', '0', '-', '.', '_'];
        let mut frontier = vec![String::new()];
        for _ in 0..4 {
            let mut next = Vec::new();
            for prefix in &frontier {
                for letter in alphabet {
                    let mut grown = prefix.clone();
                    grown.push(letter);
                    next.push(grown);
                }
            }
            cases.extend(next.iter().cloned());
            frontier = next;
        }
        for case in &cases {
            assert_eq!(valid_hostname(case), split_valid_hostname(case), "{case:?}");
        }
    }
}
