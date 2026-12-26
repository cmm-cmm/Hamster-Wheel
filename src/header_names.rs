//! Request header names that an application reads as another header.
//!
//! CGI, and so FastCGI, PHP and most application servers, turn a header into
//! a variable by writing `-` as `_`; some turn `.` or any other punctuation
//! into `_` as well. `X_Example` and `X-Example` then arrive as one variable.
//! A header that Hamster sets, replaces or removes is only decided by Hamster
//! if every spelling of it is, so the other spellings are dropped here, once,
//! before routing. The same goes for a second spelling of any header the
//! request also has under its usual name, and for two or more unusual
//! spellings that collapse to the same usual name.
//!
//! A `Proxy` request header is also removed here (CVE-2016-5385, httpoxy):
//! CGI and many HTTP client libraries read `HTTP_PROXY` as an outgoing proxy,
//! and no standard HTTP request header has that name.
//!
//! Every other unique name is left alone: an application that reads `api_key`
//! still gets it.

use std::collections::HashMap;

use hyper::{
    HeaderMap,
    header::{FORWARDED, HeaderName},
};

/// The non-standard `Proxy` request header (CVE-2016-5385, httpoxy).
pub(crate) static PROXY: HeaderName = HeaderName::from_static("proxy");

/// Headers whose other spellings never reach an application: those a handler
/// sets, replaces, removes or frames a message with. Names without a hyphen
/// have no other spelling. `[server.request_id]`'s header is configurable and
/// already in the request when this runs, which covers it.
const DECIDED_HERE: [&str; 13] = [
    "content-length",
    "content-type",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "transfer-encoding",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-proto",
    "x-real-ip",
    "x-sendfile-type",
];

/// Whether `byte`, in a header name, is neither a letter or digit nor `-`.
fn unusual(byte: u8) -> bool {
    !(byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Whether `name` contains punctuation other than `-`.
pub(crate) fn has_unusual_punctuation(name: &HeaderName) -> bool {
    name.as_str().bytes().any(unusual)
}

/// Whether `name` is one of the headers Hamster decides or drops at the edge.
pub(crate) fn is_decided_here(name: &HeaderName) -> bool {
    let text = name.as_str();
    text == PROXY.as_str() || DECIDED_HERE.contains(&text)
}

fn usual_spelling(name: &HeaderName) -> String {
    name.as_str()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Removes `Proxy` and every unusual-spelling header that collides with
/// [`DECIDED_HERE`], with its usual hyphenated spelling in `headers`, or with
/// another unusual spelling that collapses to the same usual name.
pub(crate) fn drop_other_spellings(headers: &mut HeaderMap) {
    // httpoxy (CVE-2016-5385): never pass a `Proxy` request header to any
    // backend (reverse proxy, FastCGI, or PHP worker). One hash lookup, zero
    // allocations.
    headers.remove(&PROXY);
    // Nearly every request stops here: it has no unusual header name at all.
    if !headers.keys().any(has_unusual_punctuation) {
        return;
    }
    let mut unusual_counts: HashMap<String, usize> = HashMap::new();
    let mut candidates: Vec<(HeaderName, String)> = Vec::new();
    for name in headers.keys() {
        if !has_unusual_punctuation(name) {
            continue;
        }
        let usual = usual_spelling(name);
        *unusual_counts.entry(usual.clone()).or_default() += 1;
        candidates.push((name.clone(), usual));
    }
    for (name, usual) in candidates {
        if DECIDED_HERE.contains(&usual.as_str())
            || headers.contains_key(usual.as_str())
            || unusual_counts.get(&usual).copied().unwrap_or(0) > 1
        {
            headers.remove(name);
        }
    }
}

/// Removes from request trailers every header [`drop_other_spellings`] or the
/// proxy keeps a client from deciding, in any spelling.
pub(crate) fn drop_from_trailers(trailers: &mut HeaderMap) {
    let dropped: Vec<HeaderName> = trailers
        .keys()
        .filter(|name| {
            let usual = usual_spelling(name);
            usual == PROXY.as_str()
                || usual == FORWARDED.as_str()
                || DECIDED_HERE.contains(&usual.as_str())
        })
        .cloned()
        .collect();
    for name in dropped {
        trailers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    fn left(names: &[&'static str]) -> Vec<String> {
        let mut headers = HeaderMap::new();
        for name in names {
            headers.append(
                HeaderName::from_static(name),
                HeaderValue::from_static("value"),
            );
        }
        drop_other_spellings(&mut headers);
        headers.keys().map(ToString::to_string).collect()
    }

    #[test]
    fn other_spellings_of_a_header_hamster_decides_are_dropped() {
        for name in DECIDED_HERE {
            for separator in ["_", ".", "~"] {
                let other: &'static str = name.replace('-', separator).leak();
                assert_eq!(left(&["host", other]), ["host"], "{other}");
            }
        }
        assert_eq!(left(&["x_forwarded-for", "x-forwarded_for"]), [""; 0]);
    }

    #[test]
    fn a_second_spelling_gives_way_to_the_usual_one() {
        assert_eq!(left(&["x-request-id", "x_request_id"]), ["x-request-id"]);
        assert_eq!(left(&["x_tenant.id", "x-tenant-id"]), ["x-tenant-id"]);
    }

    #[test]
    fn a_name_with_no_usual_spelling_present_is_kept() {
        assert_eq!(
            left(&["api_key", "x-forwarded-for", "accept"]),
            ["api_key", "x-forwarded-for", "accept"]
        );
    }

    #[test]
    fn proxy_header_is_always_dropped() {
        assert_eq!(left(&["host", "proxy", "accept"]), ["host", "accept"]);
        assert_eq!(left(&["host", "proxy", "api_key"]), ["host", "api_key"]);
    }

    #[test]
    fn two_unusual_spellings_of_one_header_are_both_dropped() {
        assert_eq!(left(&["host", "x_foo-bar", "x-foo_bar"]), ["host"]);
        assert_eq!(left(&["host", "x_tenant", "x.tenant"]), ["host"]);
    }

    #[test]
    fn repeated_values_of_one_unique_unusual_header_are_kept() {
        let mut headers = HeaderMap::new();
        headers.append(
            HeaderName::from_static("api_key"),
            HeaderValue::from_static("one"),
        );
        headers.append(
            HeaderName::from_static("api_key"),
            HeaderValue::from_static("two"),
        );
        drop_other_spellings(&mut headers);
        let values: Vec<&str> = headers
            .get_all("api_key")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(values, ["one", "two"]);
    }
}
