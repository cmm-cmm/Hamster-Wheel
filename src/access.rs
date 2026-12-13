//! Explicit virtual-host file access rules shared by routing, static files,
//! and FastCGI's static and script resolution.

use std::path::Path;

#[derive(Debug, Default)]
pub struct AccessPolicy {
    paths: Vec<Vec<String>>,
    names: Vec<String>,
}

impl AccessPolicy {
    pub(crate) fn has_rules(&self) -> bool {
        !self.paths.is_empty() || !self.names.is_empty()
    }

    pub(crate) fn compile(paths: Vec<String>, names: Vec<String>) -> Result<Self, String> {
        let mut compiled_paths = Vec::with_capacity(paths.len());
        for path in paths {
            if !path.starts_with('/') || path == "/" || path.ends_with('/') {
                return Err(format!(
                    "deny_paths entry {path:?} must be an absolute non-root path without a trailing slash"
                ));
            }
            let mut segments = Vec::new();
            for segment in path[1..].split('/') {
                validate_segment(segment)?;
                segments.push(segment.to_ascii_lowercase());
            }
            if compiled_paths.contains(&segments) {
                return Err(format!("duplicate deny_paths entry {path:?}"));
            }
            compiled_paths.push(segments);
        }
        let mut compiled_names = Vec::with_capacity(names.len());
        for name in names {
            validate_segment(&name)?;
            let lower = name.to_ascii_lowercase();
            if compiled_names.contains(&lower) {
                return Err(format!("duplicate deny_names entry {name:?}"));
            }
            compiled_names.push(lower);
        }
        Ok(Self {
            paths: compiled_paths,
            names: compiled_names,
        })
    }

    /// Explicit rules apply to every handler on the host. A private URL must
    /// not reach a front controller or an overlapping, more-specific location.
    pub(crate) fn denies_uri<S: AsRef<str>>(&self, segments: &[S]) -> bool {
        self.denies_segments(segments.iter().map(AsRef::as_ref))
    }

    fn denies_segments<'a, I>(&self, segments: I) -> bool
    where
        I: Iterator<Item = &'a str> + Clone,
    {
        self.paths.iter().any(|prefix| {
            let mut actual = segments.clone();
            prefix.iter().all(|expected| {
                actual
                    .next()
                    .is_some_and(|segment| segment_matches(expected, segment))
            })
        }) || segments.clone().any(|segment| {
            self.names
                .iter()
                .any(|expected| segment_matches(expected, segment))
        })
    }

    /// Filesystem handlers also refuse dotfile components by default. The
    /// first `.well-known` component remains usable for public well-known
    /// resources, while a nested dotfile under it stays private.
    pub(crate) fn denies_filesystem_uri<S: AsRef<str>>(&self, segments: &[S]) -> bool {
        self.denies_filesystem_segments(segments.iter().map(AsRef::as_ref))
    }

    fn denies_filesystem_segments<'a, I>(&self, segments: I) -> bool
    where
        I: Iterator<Item = &'a str> + Clone,
    {
        self.denies_segments(segments.clone()) || has_private_dot_segment(segments)
    }

    /// The caller must first establish that `final_path` is within `root`.
    /// This check catches an allowed URL that resolves through a junction or
    /// symlink to a private object elsewhere within that same root.
    pub(crate) fn denies_final_path(&self, root: &Path, final_path: &Path) -> bool {
        // Per-request fast path: a UTF-8 remainder with no `.` or `..`
        // segment splits on `/` into exactly the components walked below.
        if let Some(rest) = relative_utf8(root, final_path)
            && rest
                .split('/')
                .all(|segment| !matches!(segment, "." | ".."))
        {
            return self
                .denies_filesystem_segments(rest.split('/').filter(|segment| !segment.is_empty()));
        }
        let Ok(relative) = final_path.strip_prefix(root) else {
            return true;
        };
        let segments: Vec<String> = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        self.denies_filesystem_uri(&segments)
    }
}

/// `path.starts_with(root)`, component-wise, deciding the common case on the
/// bytes: the final location the kernel reports is canonical, and so is the
/// configured root, so walking both component by component on every request
/// only repeats what a byte prefix followed by a separator already shows.
/// When the bytes do not settle it, the component walk does. Only the Unix
/// static file paths call it; the tests run it everywhere.
#[cfg(any(unix, test))]
pub(crate) fn within(root: &Path, path: &Path) -> bool {
    byte_relative(root, path).is_some() || path.starts_with(root)
}

/// The bytes of `path` after `root` and its separator, when `path` is
/// `root` itself or `root` followed by `/`. A match here implies
/// `path.starts_with(root)`: the shared prefix parses into the same
/// components and the separator ends the last one. No match decides nothing.
#[cfg(unix)]
fn byte_relative<'a>(root: &Path, path: &'a Path) -> Option<&'a [u8]> {
    use std::os::unix::ffi::OsStrExt;
    let root = root.as_os_str().as_bytes();
    if root.is_empty() {
        return None;
    }
    let rest = path.as_os_str().as_bytes().strip_prefix(root)?;
    match rest.split_first() {
        None => Some(rest),
        Some((b'/', rest)) => Some(rest),
        Some(_) => None,
    }
}

#[cfg(not(unix))]
fn byte_relative<'a>(_root: &Path, _path: &'a Path) -> Option<&'a [u8]> {
    None
}

fn relative_utf8<'a>(root: &Path, path: &'a Path) -> Option<&'a str> {
    std::str::from_utf8(byte_relative(root, path)?).ok()
}

fn validate_segment(segment: &str) -> Result<(), String> {
    if segment.is_empty()
        || matches!(segment, "." | "..")
        || !segment.is_ascii()
        || segment.contains(['/', '\\', ':', '%', '?', '#', '\0'])
        || segment.ends_with(['.', ' '])
    {
        return Err(format!(
            "invalid deny rule segment {segment:?}; use plain ASCII path segments"
        ));
    }
    Ok(())
}

fn segment_matches(expected: &str, actual: &str) -> bool {
    #[cfg(windows)]
    let actual = actual.trim_end_matches(['.', ' ']);
    expected.eq_ignore_ascii_case(actual)
}

fn has_private_dot_segment<'a>(segments: impl Iterator<Item = &'a str>) -> bool {
    segments.enumerate().any(|(index, segment)| {
        segment.starts_with('.') && !(index == 0 && segment.eq_ignore_ascii_case(".well-known"))
    })
}

/// Source-bearing PHP extensions must never fall through to byte serving.
/// `.php` is executable by FastCGI; the other extensions are not executable
/// in its v1 mapping and are therefore unavailable to either file handler.
pub(crate) fn is_php_source(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            [
                "php", "php3", "php4", "php5", "php7", "php8", "phtml", "phar", "phps",
            ]
            .iter()
            .any(|blocked| extension.eq_ignore_ascii_case(blocked))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_paths_use_component_boundaries_and_names_match_anywhere() {
        let policy = AccessPolicy::compile(
            vec!["/data".into(), "/conf/private".into()],
            vec!["composer.json".into()],
        )
        .unwrap();
        for path in [
            vec!["DATA", "pages"],
            vec!["conf", "private"],
            vec!["assets", "composer.json"],
        ] {
            assert!(policy.denies_uri(&path), "{path:?}");
        }
        assert!(!policy.denies_uri(&["database"]));
        assert!(!policy.denies_uri(&["conf", "public"]));
    }

    #[test]
    fn hidden_files_are_private_but_well_known_is_public() {
        let policy = AccessPolicy::default();
        assert!(policy.denies_filesystem_uri(&[".env"]));
        assert!(policy.denies_filesystem_uri(&["assets", ".htaccess"]));
        assert!(!policy.denies_filesystem_uri(&[".well-known", "x"]));
        assert!(policy.denies_filesystem_uri(&[".well-known", ".env"]));
    }

    fn slow_denies(policy: &AccessPolicy, root: &Path, final_path: &Path) -> bool {
        let Ok(relative) = final_path.strip_prefix(root) else {
            return true;
        };
        let segments: Vec<String> = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        policy.denies_filesystem_uri(&segments)
    }

    #[test]
    fn the_byte_fast_paths_agree_with_the_component_walk() {
        let policy = AccessPolicy::compile(
            vec!["/data".into(), "/conf/private".into()],
            vec!["secret.txt".into()],
        )
        .unwrap();
        let empty = AccessPolicy::default();
        let roots = ["/srv/www", "/srv/www/", "/", "/srv/./www", "srv/www"];
        let paths = [
            "/srv/www",
            "/srv/www/",
            "/srv/www/index.html",
            "/srv/www-other/index.html",
            "/srv/wwwx",
            "/srv/www//a//b",
            "/srv/www/./a",
            "/srv/www/../etc/passwd",
            "/srv/www/data/x",
            "/srv/www/DATA/x",
            "/srv/www/conf/private",
            "/srv/www/conf/public/x",
            "/srv/www/conf",
            "/srv/www/a/Secret.TXT",
            "/srv/www/.env",
            "/srv/www/.well-known/acme",
            "/srv/www/.well-known/.env",
            "/srv/www/a/.git/config",
            "/srv/www/a/b.c/d",
            "/srv/www/file (deleted)",
            "/srv/./www/a",
            "/srv",
            "/",
            "srv/www/a",
            "/srv/www/caf\u{e9}.txt",
        ];
        for root in roots {
            for path in paths {
                let (root_path, path_path) = (Path::new(root), Path::new(path));
                assert_eq!(
                    within(root_path, path_path),
                    path_path.starts_with(root_path),
                    "within({root:?}, {path:?})"
                );
                for policy in [&policy, &empty] {
                    assert_eq!(
                        policy.denies_final_path(root_path, path_path),
                        slow_denies(policy, root_path, path_path),
                        "denies_final_path({root:?}, {path:?})"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_final_path_that_is_not_utf8_takes_the_component_walk() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let policy = AccessPolicy::default();
        let root = Path::new("/srv/www");
        let odd = Path::new(OsStr::from_bytes(b"/srv/www/\xff.txt"));
        let hidden = Path::new(OsStr::from_bytes(b"/srv/www/.\xff"));
        assert!(within(root, odd));
        assert!(!policy.denies_final_path(root, odd));
        assert!(policy.denies_final_path(root, hidden));
    }
}
