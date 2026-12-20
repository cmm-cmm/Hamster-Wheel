//! Precompressed static files: which sidecar (`style.css.br`, `.zst`, `.gz`)
//! a request may be served instead of the file it named (RFC 9110 sections
//! 8.4 and 12.5.3).
//!
//! Sidecars are never compressed at request time (that is `compress`, in
//! `compression.rs`). A location lists the encodings it has sidecars for; a request whose `Accept-Encoding` allows one of them gets
//! the sidecar, if it exists, with `Content-Encoding`. The sidecar goes through
//! the same opened-handle containment and access checks as any file.

use hyper::{HeaderMap, header::ACCEPT_ENCODING};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    Brotli,
    Zstd,
    Gzip,
}

impl Encoding {
    /// The `Content-Encoding` token.
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
        }
    }

    /// The sidecar's suffix, appended to the file's own name.
    pub(crate) const fn extension(self) -> &'static str {
        match self {
            Self::Brotli => ".br",
            Self::Zstd => ".zst",
            Self::Gzip => ".gz",
        }
    }

    /// The configuration value: the same as the token.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "br" => Some(Self::Brotli),
            "zstd" => Some(Self::Zstd),
            "gzip" => Some(Self::Gzip),
            _ => None,
        }
    }
}

/// The encodings a location has sidecars for, in the server's order of
/// preference. Empty means the location serves only the files it names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Precompressed {
    encodings: [Option<Encoding>; 3],
}

impl Precompressed {
    /// `None` for a duplicate or for more than the three known encodings.
    pub fn new(encodings: &[Encoding]) -> Option<Self> {
        let mut list = [None; 3];
        for (index, encoding) in encodings.iter().enumerate() {
            if index >= list.len() || encodings[..index].contains(encoding) {
                return None;
            }
            list[index] = Some(*encoding);
        }
        Some(Self { encodings: list })
    }

    pub(crate) fn is_empty(self) -> bool {
        self.encodings[0].is_none()
    }

    /// The sidecars to try for this request, best first: the client's
    /// highest quality value wins, and the server's order breaks ties.
    pub(crate) fn candidates(self, headers: &HeaderMap) -> Candidates {
        let mut ranked: [(u16, Option<Encoding>); 3] = [(0, None); 3];
        if self.is_empty() {
            return Candidates { ranked, next: 0 };
        }
        let Some(accept) = headers
            .get(ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
        else {
            return Candidates { ranked, next: 0 };
        };
        let mut count = 0;
        for encoding in self.encodings.into_iter().flatten() {
            let quality = quality_of(accept, encoding.token());
            if quality > 0 {
                ranked[count] = (quality, Some(encoding));
                count += 1;
            }
        }
        // Stable: equal qualities keep the server's order.
        ranked[..count].sort_by_key(|entry| std::cmp::Reverse(entry.0));
        Candidates { ranked, next: 0 }
    }
}

/// An iterator over the encodings a request accepts, best first.
pub(crate) struct Candidates {
    ranked: [(u16, Option<Encoding>); 3],
    next: usize,
}

impl Candidates {
    pub(crate) fn is_empty(&self) -> bool {
        self.ranked[0].1.is_none()
    }
}

impl Iterator for Candidates {
    type Item = Encoding;

    fn next(&mut self) -> Option<Encoding> {
        let encoding = self.ranked.get(self.next)?.1?;
        self.next += 1;
        Some(encoding)
    }
}

/// The quality, in thousandths, that `Accept-Encoding` gives `token`: its own
/// entry if listed, else `*`'s, else 0. A malformed weight counts as 0.
fn quality_of(accept: &str, token: &str) -> u16 {
    let mut wildcard = None;
    for member in accept.split(',') {
        let mut parts = member.split(';');
        let name = parts.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let mut quality = 1_000;
        for parameter in parts {
            let Some((key, value)) = parameter.split_once('=') else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("q") {
                quality = parse_quality(value.trim()).unwrap_or(0);
            }
        }
        if name.eq_ignore_ascii_case(token) {
            return quality;
        }
        if name == "*" {
            wildcard = Some(quality);
        }
    }
    wildcard.unwrap_or(0)
}

/// `qvalue = ( "0" [ "." 0*3DIGIT ] ) / ( "1" [ "." 0*3("0") ] )`.
fn parse_quality(text: &str) -> Option<u16> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut thousandths = 0_u16;
    for (index, digit) in fraction.bytes().enumerate() {
        thousandths += u16::from(digit - b'0') * [100, 10, 1][index];
    }
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1_000),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use hyper::header::HeaderValue;

    use super::*;

    fn accept(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn order(precompressed: Precompressed, value: &str) -> Vec<&'static str> {
        precompressed
            .candidates(&accept(value))
            .map(Encoding::token)
            .collect()
    }

    #[test]
    fn configuration_rejects_duplicates_and_keeps_order() {
        use Encoding::{Brotli, Gzip, Zstd};
        assert!(Precompressed::new(&[]).unwrap().is_empty());
        assert!(Precompressed::new(&[Brotli, Brotli]).is_none());
        assert!(Precompressed::new(&[Brotli, Gzip, Zstd, Gzip]).is_none());
        assert_eq!(Encoding::parse("br"), Some(Brotli));
        assert_eq!(Encoding::parse("deflate"), None);
        let all = Precompressed::new(&[Zstd, Brotli, Gzip]).unwrap();
        assert_eq!(order(all, "gzip, br, zstd"), ["zstd", "br", "gzip"]);
    }

    #[test]
    fn the_client_quality_wins_and_the_server_order_breaks_ties() {
        use Encoding::{Brotli, Gzip};
        let both = Precompressed::new(&[Brotli, Gzip]).unwrap();
        assert_eq!(order(both, "gzip, deflate, br"), ["br", "gzip"]);
        assert_eq!(order(both, "br;q=0.5, gzip"), ["gzip", "br"]);
        assert_eq!(order(both, "gzip"), ["gzip"]);
        assert_eq!(order(both, "br;q=0, gzip;q=0.001"), ["gzip"]);
        assert_eq!(order(both, "*"), ["br", "gzip"]);
        assert_eq!(order(both, "*;q=0.2, br;q=0"), ["gzip"]);
        assert_eq!(order(both, "identity"), Vec::<&str>::new());
        assert_eq!(order(both, "BR;Q=1.000"), ["br"]);
        assert_eq!(order(both, "br;q=1.5, gzip;q=abc"), Vec::<&str>::new());
        assert!(both.candidates(&HeaderMap::new()).is_empty());
        assert!(
            Precompressed::default()
                .candidates(&accept("br"))
                .is_empty()
        );
    }

    #[test]
    fn quality_values_follow_the_grammar() {
        assert_eq!(parse_quality("1"), Some(1_000));
        assert_eq!(parse_quality("1.000"), Some(1_000));
        assert_eq!(parse_quality("0.5"), Some(500));
        assert_eq!(parse_quality("0.125"), Some(125));
        assert_eq!(parse_quality("0"), Some(0));
        for bad in ["1.001", "0.1234", "2", "", ".5", "0.x"] {
            assert_eq!(parse_quality(bad), None, "{bad}");
        }
    }
}
