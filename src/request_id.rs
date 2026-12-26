//! Request identifiers (`[server.request_id]`).
//!
//! One identifier per request, made before routing, so the access log, the
//! response and the application all see the same value: it reaches a PHP
//! worker and a FastCGI script as a request header (`HTTP_X_REQUEST_ID`
//! under the default name) and a proxied upstream as the header itself. A
//! support ticket that quotes the response header leads straight to the
//! access record and to the application's own log line.
//!
//! An identifier the client sent is replaced unless `trust_incoming` is set,
//! because a client could otherwise choose the identifier of someone else's
//! request and confuse whoever correlates them. A server behind a proxy that
//! sets the header can trust it; even then a value that is empty, longer than
//! [`MAX_INCOMING_LEN`] bytes or not made of visible ASCII is replaced.
//!
//! Made identifiers are 32 lowercase hex digits: 64 random bits chosen once
//! per process, then a 64-bit counter. They are unique across restarts and
//! across servers without a coordination step, and cost one atomic add.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use hyper::{
    HeaderMap,
    header::{HeaderName, HeaderValue},
};

/// The header used when the configuration names none.
pub const DEFAULT_HEADER: &str = "x-request-id";
/// Headers the server sets or interprets itself, so an identifier must not
/// overwrite them.
pub const RESERVED: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "transfer-encoding",
    "connection",
    "te",
    "upgrade",
    "trailer",
    "content-encoding",
    "vary",
    "cookie",
    "set-cookie",
    "authorization",
];
/// Longest client-sent identifier kept with `trust_incoming`.
pub const MAX_INCOMING_LEN: usize = 128;

/// The identifier Hamster assigned to a request before routing, carried on
/// `request.extensions()` so hop-by-hop stripping in the reverse proxy cannot
/// let a client nominate it for removal via `Connection: <header>`.
#[derive(Clone, Debug)]
pub(crate) struct Assigned {
    pub header: HeaderName,
    pub value: HeaderValue,
}

/// `[server.request_id]`, validated.
#[derive(Debug, PartialEq, Eq)]
pub struct Settings {
    header: HeaderName,
    /// `header` is one Hamster sets or removes itself, in some spelling.
    decided_here: bool,
    trust_incoming: bool,
    response_header: bool,
}

impl Settings {
    pub(crate) fn new(header: HeaderName, trust_incoming: bool, response_header: bool) -> Self {
        Self {
            decided_here: crate::header_names::is_decided_here(&header),
            header,
            trust_incoming,
            response_header,
        }
    }

    pub fn header(&self) -> &HeaderName {
        &self.header
    }

    pub fn trust_incoming(&self) -> bool {
        self.trust_incoming
    }

    pub fn response_header(&self) -> bool {
        self.response_header
    }

    /// The identifier as the proxy keeps it for the upstream. `None` when the
    /// header is one Hamster decides, which the proxy treats as such.
    pub(crate) fn assigned(&self, value: &HeaderValue) -> Option<Assigned> {
        (!self.decided_here).then(|| Assigned {
            header: self.header.clone(),
            value: value.clone(),
        })
    }

    /// What the configured name costs, for startup, reload and `--validate`.
    /// Such names were accepted in 1.0, so they are not refused in 1.x.
    pub fn warning(&self) -> Option<String> {
        let header = &self.header;
        if self.decided_here {
            return Some(format!(
                "header {header} is one the server sets or removes itself: an application may not receive the identifier, or may read it as that header; use a name of its own, such as {DEFAULT_HEADER}"
            ));
        }
        crate::header_names::has_unusual_punctuation(header).then(|| {
            let usual = crate::header_names::usual_spelling(header);
            format!(
                "header {header} has punctuation other than '-': when a client also sends another spelling of it, such as {usual}, the application does not receive the identifier; use {usual}"
            )
        })
    }

    /// Sets the request's identifier, keeping a trusted one, and returns it.
    pub(crate) fn assign(&self, headers: &mut HeaderMap) -> HeaderValue {
        if self.trust_incoming {
            let mut sent = headers.get_all(&self.header).iter();
            if let (Some(value), None) = (sent.next(), sent.next())
                && acceptable(value)
            {
                return value.clone();
            }
        }
        let value = next();
        // `insert` replaces every value the client sent under this name.
        headers.insert(self.header.clone(), value.clone());
        value
    }

    /// One line for startup and `--validate`.
    pub fn description(&self) -> String {
        format!(
            "header {}, {}, {}",
            self.header,
            if self.trust_incoming {
                "client value kept when valid"
            } else {
                "client value replaced"
            },
            if self.response_header {
                "sent on responses"
            } else {
                "not sent on responses"
            }
        )
    }
}

fn acceptable(value: &HeaderValue) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_INCOMING_LEN
        && bytes.iter().all(|byte| byte.is_ascii_graphic())
}

/// A fresh identifier.
pub(crate) fn next() -> HeaderValue {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let text = format!("{:016x}{count:016x}", process_nonce());
    HeaderValue::from_str(&text).expect("hex digits are a valid header value")
}

/// 64 bits chosen once per process. `RandomState` is seeded from the
/// operating system's random source; mixing in the PID and the start time
/// keeps two processes apart even if that seed were weak.
fn process_nonce() -> u64 {
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        hasher.write_u64(crate::access_log::unix_millis());
        hasher.finish()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(trust: bool) -> Settings {
        Settings::new(HeaderName::from_static(DEFAULT_HEADER), trust, true)
    }

    #[test]
    fn identifiers_are_unique_hex_with_one_prefix_per_process() {
        let first = next();
        let second = next();
        assert_ne!(first, second);
        for value in [&first, &second] {
            let text = value.to_str().unwrap();
            assert_eq!(text.len(), 32);
            assert!(text.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(text.to_ascii_lowercase(), text);
        }
        assert_eq!(first.as_bytes()[..16], second.as_bytes()[..16]);
    }

    #[test]
    fn a_client_identifier_is_replaced_unless_trusted() {
        let mut headers = HeaderMap::new();
        headers.insert(DEFAULT_HEADER, HeaderValue::from_static("chosen-by-client"));
        let made = settings(false).assign(&mut headers);
        assert_ne!(made, "chosen-by-client");
        assert_eq!(headers.get(DEFAULT_HEADER), Some(&made));

        let mut headers = HeaderMap::new();
        headers.insert(DEFAULT_HEADER, HeaderValue::from_static("lb-7f3a"));
        assert_eq!(settings(true).assign(&mut headers), "lb-7f3a");
    }

    #[test]
    fn a_trusted_identifier_must_be_one_short_visible_value() {
        for bad in ["", "has space", &"x".repeat(MAX_INCOMING_LEN + 1)] {
            let mut headers = HeaderMap::new();
            headers.insert(DEFAULT_HEADER, HeaderValue::from_str(bad).unwrap());
            let made = settings(true).assign(&mut headers);
            assert_ne!(made, bad);
            assert_eq!(made.len(), 32);
        }
        let mut headers = HeaderMap::new();
        headers.append(DEFAULT_HEADER, HeaderValue::from_static("one"));
        headers.append(DEFAULT_HEADER, HeaderValue::from_static("two"));
        let made = settings(true).assign(&mut headers);
        assert_eq!(made.len(), 32);
        assert_eq!(headers.get_all(DEFAULT_HEADER).iter().count(), 1);
    }
}
