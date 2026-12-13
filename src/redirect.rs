//! The `redirect` handler: answers every request in its location with a
//! redirect, most often from `http://` to `https://` (doc/CONFIGURATION.md).
//!
//! The target is fixed when the configuration is compiled. Its one variable
//! part is `{host}`, the request's host name, which routing has already
//! matched against the configured names and aliases, so a client cannot
//! steer the redirect to a host the operator did not name.

use bytes::Bytes;
use hyper::{
    Request, Response, StatusCode,
    header::{CONTENT_TYPE, HOST, HeaderValue, LOCATION, SERVER},
};

use crate::{config::SERVER_NAME, handler::HandlerResponse, response_body::ResponseBody};

const HOST_TOKEN: &str = "{host}";

/// Status codes a `redirect` location may answer with.
pub const STATUSES: [u16; 5] = [301, 302, 303, 307, 308];
pub const DEFAULT_STATUS: u16 = 308;

#[derive(Debug)]
pub struct Redirect {
    /// The target before `{host}`, or the whole target without it.
    before: Box<str>,
    /// The target after `{host}`; `None` when the target has no `{host}`.
    after: Option<Box<str>>,
    status: StatusCode,
    keep_path: bool,
}

impl Redirect {
    /// Checks a configured target. The error says what is wrong, for a
    /// message that names the key.
    pub fn new(to: &str, status: Option<u16>, keep_path: bool) -> Result<Self, String> {
        let status = status.unwrap_or(DEFAULT_STATUS);
        if !STATUSES.contains(&status) {
            return Err(format!(
                "status {status} is not a redirect; expected 301, 302, 303, 307 or 308"
            ));
        }
        let status = StatusCode::from_u16(status).map_err(|error| error.to_string())?;
        if to.is_empty() || !to.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
            return Err(format!(
                "to {to:?} must be visible ASCII with no spaces; percent-encode anything else"
            ));
        }
        let authority_end = if let Some(rest) = to
            .strip_prefix("https://")
            .or_else(|| to.strip_prefix("http://"))
        {
            let scheme_length = to.len() - rest.len();
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            if end == 0 {
                return Err(format!("to {to:?} names no host"));
            }
            scheme_length + end
        } else if to.starts_with('/') && !to.starts_with("//") {
            0
        } else {
            return Err(format!(
                "to {to:?} must start with https://, http:// or a single /"
            ));
        };
        if keep_path && to.contains(['?', '#']) {
            return Err(format!(
                "to {to:?} has a query or fragment, but keep_path appends the request's \
                 path and query; set keep_path = false or remove it"
            ));
        }
        let (before, after) = match to.find(HOST_TOKEN) {
            None => (to, None),
            Some(index) => {
                if to[index + HOST_TOKEN.len()..].contains(HOST_TOKEN) {
                    return Err(format!("to {to:?} names {{host}} more than once"));
                }
                if index + HOST_TOKEN.len() > authority_end {
                    return Err(format!(
                        "to {to:?} may use {{host}} only as the host of an absolute target"
                    ));
                }
                (&to[..index], Some(&to[index + HOST_TOKEN.len()..]))
            }
        };
        if to.replace(HOST_TOKEN, "").contains(['{', '}']) {
            return Err(format!("to {to:?} has a brace other than {{host}}"));
        }
        // With keep_path the request path, which starts with '/', follows: a
        // trailing '/' would double it.
        let trim = |part: &str| -> Box<str> {
            if keep_path && part.len() > 1 {
                part.strip_suffix('/').unwrap_or(part).into()
            } else {
                part.into()
            }
        };
        let (before, after) = match after {
            None => (trim(before), None),
            Some(after) => (before.into(), Some(trim(after))),
        };
        Ok(Self {
            before,
            after,
            status,
            keep_path,
        })
    }

    /// The configured target, with `{host}` where it was written.
    pub fn target(&self) -> String {
        match &self.after {
            None => self.before.to_string(),
            Some(after) => format!("{}{HOST_TOKEN}{after}", self.before),
        }
    }

    /// What `--validate` and the startup log print.
    pub fn description(&self) -> String {
        format!(
            "{} {}{}",
            self.status.as_u16(),
            self.target(),
            if self.keep_path { " +path" } else { "" }
        )
    }

    /// True when this sends every request path, unchanged, to HTTPS on the
    /// same host and the HTTPS listener's port, so that served over HTTPS it
    /// would answer each request with a redirect to itself.
    pub fn repeats_every_path_over_https(&self, https_port: u16) -> bool {
        if !self.keep_path || &*self.before != "https://" {
            return false;
        }
        let Some(after) = self.after.as_deref() else {
            return false;
        };
        let after = after.strip_suffix('/').unwrap_or(after);
        match after.strip_prefix(':') {
            None => after.is_empty() && https_port == 443,
            Some(port) => port.parse::<u16>() == Ok(https_port),
        }
    }

    pub(crate) fn respond<B>(&self, request: &Request<B>) -> HandlerResponse {
        let mut location = String::with_capacity(self.before.len() + 64);
        location.push_str(&self.before);
        if let Some(after) = &self.after {
            // Routing replaced Host with the authority that selected this
            // virtual host, and refused the request if it was not valid.
            let host = request
                .headers()
                .get(HOST)
                .and_then(|value| value.to_str().ok())
                .and_then(|authority| crate::router::hostname_of(authority).ok())
                .unwrap_or_default();
            location.extend(host.chars().map(|c| c.to_ascii_lowercase()));
            location.push_str(after);
        }
        if self.keep_path {
            let path_and_query = request
                .uri()
                .path_and_query()
                .map_or("/", |value| value.as_str());
            if location.is_empty() || !path_and_query.starts_with('/') {
                location.push('/');
            }
            if location.ends_with('/') && path_and_query.starts_with('/') {
                location.push_str(&path_and_query[1..]);
            } else {
                location.push_str(path_and_query);
            }
        }
        // A relative target is resolved by the client against this origin,
        // and a Location that starts with two slashes, or a slash and a
        // backslash, which browsers treat alike, names another host: `to =
        // "/"` with a request for `//evil.example/` must not send the client
        // there. Collapsing the leading run keeps the redirect on this host.
        if self.after.is_none()
            && location.starts_with('/')
            && location[1..].starts_with(['/', '\\'])
        {
            let rest = location.trim_start_matches(['/', '\\']).to_owned();
            location.clear();
            location.push('/');
            location.push_str(&rest);
        }
        let mut response = Response::new(ResponseBody::buffered(Bytes::from_static(b"Redirect")));
        *response.status_mut() = self.status;
        match HeaderValue::from_str(&location) {
            Ok(value) => {
                response.headers_mut().insert(LOCATION, value);
            }
            // The target and the routed host are visible ASCII and hyper only
            // accepts a request target it can parse, so this is not reached.
            Err(_) => *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(redirect: &Redirect, uri: &str, host: &str) -> String {
        let request = Request::builder()
            .uri(uri)
            .header(HOST, host)
            .body(())
            .unwrap();
        let response = redirect.respond(&request);
        response
            .headers()
            .get(LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn https_upgrade_keeps_the_host_path_and_query() {
        let redirect = Redirect::new("https://{host}", None, true).unwrap();
        assert_eq!(
            location(&redirect, "/a/b?x=1", "Example.COM:8080"),
            "https://example.com/a/b?x=1"
        );
        assert_eq!(
            location(&redirect, "/", "example.com"),
            "https://example.com/"
        );
        assert_eq!(redirect.description(), "308 https://{host} +path");
        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(())
            .unwrap();
        assert_eq!(
            redirect.respond(&request).status(),
            StatusCode::PERMANENT_REDIRECT
        );
    }

    #[test]
    fn a_port_and_a_fixed_host_are_kept_as_written() {
        let with_port = Redirect::new("https://{host}:8443/", Some(301), true).unwrap();
        assert_eq!(
            location(&with_port, "/p", "example.com"),
            "https://example.com:8443/p"
        );
        let fixed = Redirect::new("https://www.example.com/new/", Some(302), true).unwrap();
        assert_eq!(
            location(&fixed, "/old?q", "example.com"),
            "https://www.example.com/new/old?q"
        );
        let whole = Redirect::new("https://example.com/moved?from=old", Some(303), false).unwrap();
        assert_eq!(
            location(&whole, "/anything", "example.com"),
            "https://example.com/moved?from=old"
        );
        let relative = Redirect::new("/new", None, true).unwrap();
        assert_eq!(location(&relative, "/x", "example.com"), "/new/x");
    }

    #[test]
    fn unusable_targets_are_refused() {
        for (to, status, keep_path, needle) in [
            ("https://{host}", Some(200), true, "not a redirect"),
            ("ftp://example.com", None, true, "must start with"),
            ("//evil.example", None, true, "must start with"),
            ("example.com", None, true, "must start with"),
            ("https://", None, true, "names no host"),
            ("https://a b", None, true, "visible ASCII"),
            ("https://x/?q", None, true, "query or fragment"),
            ("https://{host}/{host}", None, true, "more than once"),
            ("https://x/{host}", None, true, "only as the host"),
            ("/{host}", None, true, "only as the host"),
            ("https://{hots}", None, true, "brace"),
        ] {
            let error = Redirect::new(to, status, keep_path).unwrap_err();
            assert!(error.contains(needle), "{to}: {error}");
        }
    }

    #[test]
    fn a_same_host_https_target_that_keeps_the_path_repeats_over_https() {
        let repeats = |to: &str, keep_path: bool, port: u16| {
            Redirect::new(to, None, keep_path)
                .unwrap()
                .repeats_every_path_over_https(port)
        };
        assert!(repeats("https://{host}", true, 443));
        assert!(repeats("https://{host}/", true, 443));
        assert!(repeats("https://{host}:8443", true, 8443));
        assert!(repeats("https://{host}:443/", true, 443));
        assert!(!repeats("https://{host}", true, 8443));
        assert!(!repeats("https://{host}:8443", true, 443));
        assert!(!repeats("https://{host}", false, 443));
        assert!(!repeats("https://{host}/new", true, 443));
        assert!(!repeats("http://{host}", true, 443));
        assert!(!repeats("https://www.{host}", true, 443));
        assert!(!repeats("https://example.com", true, 443));
    }
}
