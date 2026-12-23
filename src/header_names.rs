//! Request header names that an application reads as another header.
//!
//! CGI, and so FastCGI, PHP and most application servers, turn a header into
//! a variable by writing `-` as `_`; some turn `.` or any other punctuation
//! into `_` as well. `X_Example` and `X-Example` then arrive as one variable.
//! A header that Hamster sets, replaces or removes is only decided by Hamster
//! if every spelling of it is, so the other spellings are dropped here, once,
//! before routing. The same goes for a second spelling of any header the
//! request also has under its usual name.
//!
//! Every other name is left alone: an application that reads `api_key` still
//! gets it.

use hyper::{HeaderMap, header::HeaderName};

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

/// Removes every header that is another spelling of one in [`DECIDED_HERE`]
/// or of one that is also in `headers`.
pub(crate) fn drop_other_spellings(headers: &mut HeaderMap) {
    // Nearly every request stops here: it has no such name at all.
    if !headers
        .keys()
        .any(|name| name.as_str().bytes().any(unusual))
    {
        return;
    }
    let dropped: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            if !name.as_str().bytes().any(unusual) {
                return false;
            }
            let usual: String = name
                .as_str()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            DECIDED_HERE.contains(&usual.as_str()) || headers.contains_key(usual.as_str())
        })
        .cloned()
        .collect();
    for name in dropped {
        headers.remove(name);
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
}
