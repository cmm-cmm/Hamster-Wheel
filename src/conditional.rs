//! Validators, conditional requests and byte ranges for file responses
//! (RFC 9110 sections 8.8, 13 and 14).
//!
//! A file's validators come from its length and modification time, read from
//! the handle that is served. The entity tag is strong: two different
//! contents with the same length and the same modification time down to the
//! nanosecond would share it, as they do in nginx and Caddy.

use std::time::{SystemTime, UNIX_EPOCH};

use hyper::{
    HeaderMap, Method,
    header::{IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE, RANGE},
};

/// The validators sent with, and compared against, one file response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Validators {
    /// Quoted strong entity tag, `"<seconds>-<nanoseconds>-<length>"` in hex.
    pub(crate) etag: String,
    /// Modification time in whole seconds since the epoch, when the platform
    /// reports one at or after the epoch.
    modified: Option<u64>,
}

impl Validators {
    /// `coding` names a content coding the representation carries (a
    /// precompressed sidecar), so its tag differs from the plain file's.
    pub(crate) fn new(length: u64, modified: Option<SystemTime>, coding: Option<&str>) -> Self {
        let since_epoch = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        let (seconds, nanos) = since_epoch.map_or((0, 0), |elapsed| {
            (elapsed.as_secs(), elapsed.subsec_nanos())
        });
        // Built by hand: this runs for every file response, and `format!`
        // costs several times as much (doc/BENCHMARKS.md, 2026-12-12).
        let mut etag = String::with_capacity(52);
        etag.push('"');
        push_hex(&mut etag, seconds);
        etag.push('-');
        push_hex(&mut etag, u64::from(nanos));
        etag.push('-');
        push_hex(&mut etag, length);
        if let Some(coding) = coding {
            etag.push('-');
            etag.push_str(coding);
        }
        etag.push('"');
        Self {
            etag,
            modified: since_epoch.map(|elapsed| elapsed.as_secs()),
        }
    }

    /// The `Last-Modified` value, an IMF-fixdate.
    pub(crate) fn last_modified(&self) -> Option<String> {
        self.modified.map(format_http_date)
    }
}

/// What the request's preconditions decided (RFC 9110 section 13.2.2).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Precondition {
    Proceed,
    NotModified,
    Failed,
}

/// Whether the request carries anything that this module may act on. A plain
/// GET can skip straight to the whole-file fast path.
pub(crate) fn has_conditions(headers: &HeaderMap) -> bool {
    [
        IF_MATCH,
        IF_NONE_MATCH,
        IF_MODIFIED_SINCE,
        IF_UNMODIFIED_SINCE,
        RANGE,
    ]
    .iter()
    .any(|name| headers.contains_key(name))
}

pub(crate) fn evaluate(
    method: &Method,
    headers: &HeaderMap,
    validators: &Validators,
) -> Precondition {
    let safe = method == Method::GET || method == Method::HEAD;
    if let Some(value) = header_text(headers, IF_MATCH) {
        if !matches_any(value, &validators.etag, true) {
            return Precondition::Failed;
        }
    } else if let Some(since) = header_text(headers, IF_UNMODIFIED_SINCE).and_then(parse_http_date)
        && validators.modified.is_none_or(|modified| modified > since)
    {
        return Precondition::Failed;
    }

    if let Some(value) = header_text(headers, IF_NONE_MATCH) {
        if matches_any(value, &validators.etag, false) {
            return if safe {
                Precondition::NotModified
            } else {
                Precondition::Failed
            };
        }
    } else if safe
        && let Some(since) = header_text(headers, IF_MODIFIED_SINCE).and_then(parse_http_date)
        && validators
            .modified
            .is_some_and(|modified| modified <= since)
    {
        return Precondition::NotModified;
    }
    Precondition::Proceed
}

/// The part of a file a GET asked for (RFC 9110 section 14).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangeDecision {
    /// Serve the whole file: no Range, a Range this server ignores (another
    /// unit, several ranges, a malformed set) or a failed If-Range.
    Full,
    /// Inclusive first and last byte positions.
    Partial {
        first: u64,
        last: u64,
    },
    Unsatisfiable,
}

pub(crate) fn range(
    method: &Method,
    headers: &HeaderMap,
    length: u64,
    validators: &Validators,
) -> RangeDecision {
    if method != Method::GET {
        return RangeDecision::Full;
    }
    let Some(value) = header_text(headers, RANGE) else {
        return RangeDecision::Full;
    };
    if let Some(condition) = header_text(headers, IF_RANGE)
        && !if_range_holds(condition, validators)
    {
        return RangeDecision::Full;
    }
    let Some((unit, set)) = value.split_once('=') else {
        return RangeDecision::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeDecision::Full;
    }
    let set = set.trim();
    // Several ranges would need multipart/byteranges; serving the whole
    // representation instead is allowed and is what most clients expect.
    if set.contains(',') {
        return RangeDecision::Full;
    }
    let Some((first, last)) = set.split_once('-') else {
        return RangeDecision::Full;
    };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        // Suffix: the last N bytes.
        let Some(suffix) = parse_digits(last) else {
            return RangeDecision::Full;
        };
        if suffix == 0 || length == 0 {
            return RangeDecision::Unsatisfiable;
        }
        return RangeDecision::Partial {
            first: length.saturating_sub(suffix),
            last: length - 1,
        };
    }
    let Some(first) = parse_digits(first) else {
        return RangeDecision::Full;
    };
    let last = if last.is_empty() {
        None
    } else {
        match parse_digits(last) {
            Some(last) if last >= first => Some(last),
            _ => return RangeDecision::Full,
        }
    };
    if first >= length {
        return RangeDecision::Unsatisfiable;
    }
    RangeDecision::Partial {
        first,
        last: last.map_or(length - 1, |last| last.min(length - 1)),
    }
}

/// If-Range holds only for a strong entity-tag match or for exactly the
/// `Last-Modified` date this response would carry.
fn if_range_holds(condition: &str, validators: &Validators) -> bool {
    let condition = condition.trim();
    if condition.starts_with('"') || condition.starts_with("W/") {
        return condition == validators.etag;
    }
    validators.last_modified().as_deref() == Some(condition)
}

fn header_text(headers: &HeaderMap, name: hyper::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn parse_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// `*` or a comma-separated list of entity tags. `strong` selects the strong
/// comparison (If-Match); otherwise weak tags compare by their opaque part.
fn matches_any(list: &str, etag: &str, strong: bool) -> bool {
    if list.trim() == "*" {
        return true;
    }
    list.split(',').map(str::trim).any(|candidate| {
        if strong {
            candidate == etag
        } else {
            candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        }
    })
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn push_hex(out: &mut String, value: u64) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut buffer = [0_u8; 16];
    let mut start = buffer.len();
    let mut rest = value;
    loop {
        start -= 1;
        buffer[start] = DIGITS[usize::try_from(rest & 0xf).expect("a nibble fits")];
        rest >>= 4;
        if rest == 0 {
            break;
        }
    }
    out.push_str(std::str::from_utf8(&buffer[start..]).expect("hex digits are ASCII"));
}

fn push_two_digits(out: &mut String, value: u64) {
    out.push(char::from(
        b'0' + u8::try_from(value / 10 % 10).expect("a digit fits"),
    ));
    out.push(char::from(
        b'0' + u8::try_from(value % 10).expect("a digit fits"),
    ));
}

/// IMF-fixdate, e.g. `Sun, 06 Nov 1994 08:49:37 GMT`.
pub(crate) fn format_http_date(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let mut out = String::with_capacity(29);
    out.push_str(DAYS[usize::try_from(days % 7).expect("a weekday index is below 7")]);
    out.push_str(", ");
    push_two_digits(&mut out, u64::from(day));
    out.push(' ');
    out.push_str(MONTHS[usize::from(month - 1)]);
    out.push(' ');
    push_two_digits(&mut out, year / 100);
    push_two_digits(&mut out, year % 100);
    out.push(' ');
    push_two_digits(&mut out, rest / 3_600);
    out.push(':');
    push_two_digits(&mut out, rest % 3_600 / 60);
    out.push(':');
    push_two_digits(&mut out, rest % 60);
    out.push_str(" GMT");
    out
}

/// Parses the three HTTP date forms a recipient must accept: IMF-fixdate,
/// RFC 850 and asctime. Returns seconds since the epoch.
pub(crate) fn parse_http_date(text: &str) -> Option<u64> {
    let text = text.trim();
    let fields: Vec<&str> = text.split_ascii_whitespace().collect();
    let (day, month, year, time) = match fields.as_slice() {
        // Sun, 06 Nov 1994 08:49:37 GMT
        [weekday, day, month, year, time, "GMT"] if weekday.ends_with(',') => {
            (*day, *month, parse_digits(year)?, *time)
        }
        // Sunday, 06-Nov-94 08:49:37 GMT
        [weekday, date, time, "GMT"] if weekday.ends_with(',') => {
            let mut parts = date.split('-');
            let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
            if parts.next().is_some() || year.len() != 2 {
                return None;
            }
            let year = parse_digits(year)?;
            (
                day,
                month,
                if year < 70 {
                    2_000 + year
                } else {
                    1_900 + year
                },
                *time,
            )
        }
        // Sun Nov  6 08:49:37 1994
        [_weekday, month, day, time, year] => (*day, *month, parse_digits(year)?, *time),
        _ => return None,
    };
    let day = parse_digits(day)?;
    let month = MONTHS.iter().position(|name| *name == month)? as u64 + 1;
    let mut clock = time.split(':');
    let (hour, minute, second) = (
        parse_digits(clock.next()?)?,
        parse_digits(clock.next()?)?,
        parse_digits(clock.next()?)?,
    );
    if clock.next().is_some()
        || !(1_970..=9_999).contains(&year)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second.min(59))
}

/// Days since 1970-01-01 to (year, month, day); Howard Hinnant's algorithm.
fn civil_from_days(days: u64) -> (u64, u8, u8) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (
        year,
        u8::try_from(month).expect("a month is below 13"),
        u8::try_from(day).expect("a day is below 32"),
    )
}

fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let yoe = year - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A modification time a test can set.
#[cfg(test)]
pub(crate) fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + std::time::Duration::from_secs(seconds)
}

#[cfg(test)]
mod tests {
    use hyper::header::HeaderValue;

    use super::*;

    const RFC_EXAMPLE: u64 = 784_111_777;

    fn headers(pairs: &[(hyper::header::HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn dates_format_and_parse_in_all_three_forms() {
        assert_eq!(
            format_http_date(RFC_EXAMPLE),
            "Sun, 06 Nov 1994 08:49:37 GMT"
        );
        assert_eq!(format_http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(
            format_http_date(951_782_400),
            "Tue, 29 Feb 2000 00:00:00 GMT"
        );
        for form in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(parse_http_date(form), Some(RFC_EXAMPLE), "{form}");
        }
        for seconds in [0, 951_782_400, 1_797_092_000, 4_102_444_799] {
            assert_eq!(parse_http_date(&format_http_date(seconds)), Some(seconds));
        }
        for bad in [
            "",
            "yesterday",
            "Sun, 06 Nov 1994 08:49 GMT",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37 PST",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn validators_come_from_length_and_modification_time() {
        let validators = Validators::new(10, Some(at(RFC_EXAMPLE)), None);
        assert_eq!(validators.etag, "\"2ebc98a1-0-a\"");
        assert_eq!(
            validators.last_modified().as_deref(),
            Some("Sun, 06 Nov 1994 08:49:37 GMT")
        );
        assert_eq!(
            Validators::new(10, Some(at(RFC_EXAMPLE)), Some("br")).etag,
            "\"2ebc98a1-0-a-br\""
        );
        let unknown = Validators::new(10, None, None);
        assert_eq!(unknown.last_modified(), None);
        assert_ne!(
            Validators::new(11, Some(at(RFC_EXAMPLE)), None).etag,
            validators.etag
        );
    }

    #[test]
    fn preconditions_follow_the_rfc_order() {
        let v = Validators::new(10, Some(at(RFC_EXAMPLE)), None);
        let etag = v.etag.clone();
        let weak = format!("W/{etag}");
        let listed = format!("\"other\", {etag}");
        let get = Method::GET;
        let cases: Vec<(Vec<(hyper::header::HeaderName, &str)>, Precondition)> = vec![
            (vec![], Precondition::Proceed),
            (vec![(IF_NONE_MATCH, &etag)], Precondition::NotModified),
            (vec![(IF_NONE_MATCH, &weak)], Precondition::NotModified),
            (
                vec![(IF_NONE_MATCH, listed.as_str())],
                Precondition::NotModified,
            ),
            (vec![(IF_NONE_MATCH, "*")], Precondition::NotModified),
            (vec![(IF_NONE_MATCH, "\"other\"")], Precondition::Proceed),
            (
                vec![(IF_MODIFIED_SINCE, "Sun, 06 Nov 1994 08:49:37 GMT")],
                Precondition::NotModified,
            ),
            (
                vec![(IF_MODIFIED_SINCE, "Sun, 06 Nov 1994 08:49:36 GMT")],
                Precondition::Proceed,
            ),
            (vec![(IF_MODIFIED_SINCE, "garbage")], Precondition::Proceed),
            // If-None-Match wins over If-Modified-Since.
            (
                vec![
                    (IF_NONE_MATCH, "\"other\""),
                    (IF_MODIFIED_SINCE, "Sun, 06 Nov 1994 08:49:37 GMT"),
                ],
                Precondition::Proceed,
            ),
            (vec![(IF_MATCH, &etag)], Precondition::Proceed),
            (vec![(IF_MATCH, &weak)], Precondition::Failed),
            (vec![(IF_MATCH, "*")], Precondition::Proceed),
            (
                vec![(IF_UNMODIFIED_SINCE, "Sun, 06 Nov 1994 08:49:36 GMT")],
                Precondition::Failed,
            ),
            (
                vec![(IF_UNMODIFIED_SINCE, "Sun, 06 Nov 1994 08:49:37 GMT")],
                Precondition::Proceed,
            ),
            // If-Match takes precedence over If-Unmodified-Since.
            (
                vec![
                    (IF_MATCH, &etag),
                    (IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT"),
                ],
                Precondition::Proceed,
            ),
        ];
        for (pairs, expected) in cases {
            assert_eq!(evaluate(&get, &headers(&pairs), &v), expected, "{pairs:?}");
        }
        assert_eq!(
            evaluate(&Method::POST, &headers(&[(IF_NONE_MATCH, &etag)]), &v),
            Precondition::Failed
        );
    }

    #[test]
    fn single_byte_ranges_and_their_edges() {
        let v = Validators::new(100, Some(at(RFC_EXAMPLE)), None);
        let decide = |value: &str| range(&Method::GET, &headers(&[(RANGE, value)]), 100, &v);
        assert_eq!(
            decide("bytes=0-9"),
            RangeDecision::Partial { first: 0, last: 9 }
        );
        assert_eq!(
            decide("bytes=90-"),
            RangeDecision::Partial {
                first: 90,
                last: 99
            }
        );
        assert_eq!(
            decide("bytes=90-500"),
            RangeDecision::Partial {
                first: 90,
                last: 99
            }
        );
        assert_eq!(
            decide("bytes=-10"),
            RangeDecision::Partial {
                first: 90,
                last: 99
            }
        );
        assert_eq!(
            decide("bytes=-500"),
            RangeDecision::Partial { first: 0, last: 99 }
        );
        assert_eq!(
            decide("BYTES = 5-5"),
            RangeDecision::Partial { first: 5, last: 5 }
        );
        assert_eq!(decide("bytes=100-"), RangeDecision::Unsatisfiable);
        assert_eq!(decide("bytes=-0"), RangeDecision::Unsatisfiable);
        for ignored in [
            "bytes=0-1,5-6",
            "items=0-1",
            "bytes=9-0",
            "bytes=a-b",
            "bytes",
            "bytes=-",
            "bytes=+1-2",
        ] {
            assert_eq!(decide(ignored), RangeDecision::Full, "{ignored}");
        }
        assert_eq!(
            range(&Method::HEAD, &headers(&[(RANGE, "bytes=0-9")]), 100, &v),
            RangeDecision::Full
        );
        assert_eq!(
            range(&Method::GET, &headers(&[(RANGE, "bytes=0-")]), 0, &v),
            RangeDecision::Unsatisfiable
        );
    }

    #[test]
    fn if_range_needs_a_strong_match() {
        let v = Validators::new(100, Some(at(RFC_EXAMPLE)), None);
        let with = |condition: &str| {
            range(
                &Method::GET,
                &headers(&[(RANGE, "bytes=0-9"), (IF_RANGE, condition)]),
                100,
                &v,
            )
        };
        let partial = RangeDecision::Partial { first: 0, last: 9 };
        assert_eq!(with(&v.etag), partial);
        assert_eq!(with(&format!("W/{}", v.etag)), RangeDecision::Full);
        assert_eq!(with("\"stale\""), RangeDecision::Full);
        assert_eq!(with("Sun, 06 Nov 1994 08:49:37 GMT"), partial);
        assert_eq!(with("Sun, 06 Nov 1994 08:49:38 GMT"), RangeDecision::Full);
    }

    #[test]
    fn plain_requests_have_no_conditions() {
        assert!(!has_conditions(&HeaderMap::new()));
        assert!(has_conditions(&headers(&[(RANGE, "bytes=0-1")])));
        assert!(has_conditions(&headers(&[(IF_NONE_MATCH, "*")])));
    }
}
