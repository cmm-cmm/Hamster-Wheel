//! Whether PHP's OPcache and JIT run in a pool's workers, and what to tell
//! an operator who runs without OPcache.
//!
//! A worker is a command-line PHP process, and there PHP leaves OPcache off
//! unless `opcache.enable_cli` is set, also where the extension is loaded and
//! on for a web server. Nothing else shows it: the application works, only
//! slower. So the server asks PHP at start and warns. It changes nothing
//! itself, and running without OPcache stays supported
//! (`doc/PHP_SIZING.md`, *OPcache and JIT*).

use std::{collections::BTreeMap, fmt::Write as _};

/// Where the guide on this is, for the end of a warning.
const GUIDE: &str = "(doc/PHP_SIZING.md, OPcache and JIT)";

/// The part of the probe (`php_sizing::PROBE`) that reports OPcache. It
/// prints what PHP says and leaves the conclusions to [`Opcache::read`].
///
/// `running` stays empty when PHP will not say, because
/// `opcache.restrict_api` or `disable_functions` keeps the status from it.
pub(crate) const PROBE: &str = r#"
$say('php', PHP_VERSION);
$say('php_id', PHP_VERSION_ID);
$loaded = extension_loaded('Zend OPcache');
$say('opcache', (int) $loaded);
if ($loaded) {
    foreach (['opcache.enable', 'opcache.enable_cli'] as $name) {
        $say($name, (int) filter_var(ini_get($name), FILTER_VALIDATE_BOOLEAN));
        $say($name . '.file', $from[$name] ?? '');
    }
    foreach (['opcache.jit', 'opcache.jit_buffer_size'] as $name) {
        $say($name, (string) ini_get($name));
    }
    $status = function_exists('opcache_get_status') ? @opcache_get_status(false) : null;
    if (is_array($status)) {
        $say('running', (int) (!empty($status['opcache_enabled']) || !empty($status['file_cache_only'])));
        $say('jit_running', (int) !empty($status['jit']['on']));
    } elseif ($status === false && (string) ini_get('opcache.restrict_api') === '') {
        $say('running', 0);
    }
}
$directory = '';
$directories = getenv('PHP_INI_SCAN_DIR');
if ($directories === false) {
    $directory = PHP_CONFIG_FILE_SCAN_DIR;
} elseif ($directories !== '') {
    foreach (explode(PATH_SEPARATOR, $directories) as $entry) {
        $directory = $entry === '' ? PHP_CONFIG_FILE_SCAN_DIR : $entry;
    }
}
if ($directory !== '' && is_dir($directory)) {
    $place = rtrim($directory, '/\\') . DIRECTORY_SEPARATOR . 'hamster.ini';
} else {
    $place = php_ini_loaded_file()
        ?: (PHP_OS_FAMILY === 'Windows' ? dirname(PHP_BINARY) : PHP_CONFIG_FILE_PATH) . DIRECTORY_SEPARATOR . 'php.ini';
}
$say('place', $place);
"#;

/// Which machine the advice is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// A container, where a setting belongs in the image.
    Container,
    Unix,
    Windows,
}

impl Host {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if crate::host_limits::in_container() {
            Self::Container
        } else {
            Self::Unix
        }
    }
}

/// A setting that keeps OPcache off, and the file that says so, if one does.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Off {
    name: &'static str,
    file: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// PHP does not have the extension, or does not load it.
    Missing,
    /// Switched off by these settings.
    Off(Vec<Off>),
    /// Switched on, and yet PHP runs without it.
    NotStarted,
    On(Jit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Jit {
    /// The value of `opcache.jit`.
    On(String),
    /// The reason, for the log.
    Off(String),
}

/// OPcache as one pool's PHP reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opcache {
    state: State,
    /// `PHP_VERSION`, such as `8.5.14`.
    version: String,
    /// `PHP_VERSION_ID`, such as 80514.
    version_id: u32,
    /// The file a setting can be added to, read after PHP's own.
    place: String,
}

impl Opcache {
    /// From the lines of [`PROBE`]. `None` when they are not all there.
    pub(crate) fn read(answer: &BTreeMap<&str, &str>) -> Option<Self> {
        let is_on = |name: &str| answer.get(name).map(|value| *value == "1");
        let state = if !is_on("opcache")? {
            State::Missing
        } else {
            let mut off = Vec::new();
            for (name, file) in [
                ("opcache.enable", "opcache.enable.file"),
                ("opcache.enable_cli", "opcache.enable_cli.file"),
            ] {
                if !is_on(name)? {
                    off.push(Off {
                        name,
                        file: answer
                            .get(file)
                            .filter(|file| !file.is_empty())
                            .map(|file| (*file).to_owned()),
                    });
                }
            }
            match is_on("running") {
                // Both settings can be on and OPcache still not start.
                Some(false) if off.is_empty() => State::NotStarted,
                Some(false) => State::Off(off),
                Some(true) => State::On(Self::jit(answer, is_on("jit_running"))),
                None if off.is_empty() => State::On(Self::jit(answer, None)),
                None => State::Off(off),
            }
        };
        Some(Self {
            state,
            version: (*answer.get("php")?).to_owned(),
            version_id: answer.get("php_id")?.parse().ok()?,
            place: (*answer.get("place")?).to_owned(),
        })
    }

    fn jit(answer: &BTreeMap<&str, &str>, running: Option<bool>) -> Jit {
        let get = |name| answer.get(name).copied().unwrap_or_default();
        let asked = get("opcache.jit").to_ascii_lowercase();
        let buffer = get("opcache.jit_buffer_size");
        if matches!(
            asked.as_str(),
            "" | "0" | "off" | "no" | "false" | "disable"
        ) {
            let value = if asked.is_empty() { "off" } else { &asked };
            Jit::Off(format!("opcache.jit={value}"))
        } else if buffer.trim_end_matches(|unit: char| unit.is_ascii_alphabetic()) == "0" {
            Jit::Off("opcache.jit_buffer_size=0".to_owned())
        } else if running == Some(false) {
            Jit::Off(format!(
                "opcache.jit={asked}, but this PHP build or an extension such as Xdebug rules it out"
            ))
        } else {
            Jit::On(asked)
        }
    }

    /// For the log: `PHP 8.5.14, OPcache on, JIT off (opcache.jit=disable)`.
    pub fn summary(&self) -> String {
        let state = match &self.state {
            State::Missing => "without the OPcache extension".to_owned(),
            State::Off(_) | State::NotStarted => "OPcache off, JIT off".to_owned(),
            State::On(Jit::On(mode)) => format!("OPcache on, JIT on ({mode})"),
            State::On(Jit::Off(reason)) => format!("OPcache on, JIT off ({reason})"),
        };
        format!("PHP {}, {state}", self.version)
    }

    /// For `--validate`: `php=8.5.14 opcache=on jit=off`.
    pub fn fields(&self) -> String {
        let (opcache, jit) = match &self.state {
            State::Missing => ("missing", "off"),
            State::Off(_) | State::NotStarted => ("off", "off"),
            State::On(Jit::Off(_)) => ("on", "off"),
            State::On(Jit::On(mode)) => ("on", mode.as_str()),
        };
        format!("php={} opcache={opcache} jit={jit}", self.version)
    }

    /// What the operator of a pool should hear about unasked, if anything.
    /// `prefork` is the pool's own setting.
    ///
    /// JIT off is how PHP ships, so it is in [`Self::summary`] and not here.
    pub fn warning(&self, host: Host, prefork: bool) -> Option<String> {
        match &self.state {
            State::Missing => Some(self.missing(host)),
            State::Off(off) => Some(self.off(off, host)),
            State::NotStarted => Some(format!(
                "runs PHP without OPcache: it is turned on, but this PHP did not start it {GUIDE}"
            )),
            State::On(Jit::On(_)) if prefork || host == Host::Windows => self.shared_jit(),
            State::On(_) => None,
        }
    }

    fn missing(&self, host: Host) -> String {
        let place = &self.place;
        let how = match host {
            Host::Windows => {
                format!(
                    "Put zend_extension=opcache and opcache.enable_cli=1 in {place} and restart"
                )
            }
            Host::Container | Host::Unix => format!(
                "Install the OPcache package for PHP {}.{}, put opcache.enable_cli=1 in {place} and {}",
                self.version_id / 10_000,
                self.version_id / 100 % 100,
                if host == Host::Container {
                    "rebuild the image"
                } else {
                    "restart"
                }
            ),
        };
        format!(
            "runs PHP without OPcache, so it is slower than it can be: this PHP does not load the extension. {how} {GUIDE}"
        )
    }

    fn off(&self, off: &[Off], host: Host) -> String {
        let mut why = Vec::new();
        // Changed in the file that says no, else set in one read after it.
        let mut steps = Vec::new();
        let mut unset = Vec::new();
        for Off { name, file } in off {
            if let Some(file) = file {
                why.push(format!("{name} is 0 in {file}"));
                steps.push(format!("set {name}=1 in {file}"));
            } else {
                why.push(format!("{name} is 0, PHP's default for the command line"));
                unset.push(format!("{name}=1"));
            }
        }
        let place = &self.place;
        let done = if host == Host::Container {
            "rebuild the image"
        } else {
            "restart"
        };
        if !unset.is_empty() && host != Host::Container {
            steps.push(format!("put {} in {place}", unset.join(" and ")));
        }
        steps.push(done.to_owned());
        let mut how = steps.join(" and ");
        if !unset.is_empty() && host == Host::Container {
            // Last, so that the line can be copied to its end.
            let _ = write!(
                how,
                " with this line in the Dockerfile: RUN printf '{}\\n' >> {place}",
                unset.join("\\n")
            );
        }
        format!(
            "runs PHP without OPcache, so it is slower than it can be: {}. To turn it on, {how} {GUIDE}",
            why.join(" and ")
        )
    }

    /// CVE-2026-150691 (GHSA-72xx-jh52-448m): the JIT keeps pointers to the
    /// compiling process's memory in the shared cache. A process killed in the
    /// middle leaves them there, and every other process on that cache may
    /// follow them. The server kills a worker at `request_timeout`, so this
    /// matters wherever workers share a cache: forked from one parent, or any
    /// PHP processes of one user on Windows. A spawned worker on Linux has a
    /// cache of its own, which ends with it.
    fn shared_jit(&self) -> Option<String> {
        let fixed = match self.version_id / 100 {
            802 => 80_237,
            803 => 80_338,
            804 => 80_429,
            805 => 80_514,
            806 => 80_601,
            branch if branch > 806 => return None,
            // No longer maintained: move to a branch that is.
            _ => 80_514,
        };
        if self.version_id >= fixed {
            return None;
        }
        Some(format!(
            "runs OPcache's JIT on PHP {} with a cache its workers share: a worker killed while it \
             compiles, as at request_timeout, can corrupt the others (CVE-2026-150691). \
             Use PHP {}.{}.{} or later, or a distribution's build with that fix, or set opcache.jit=disable {GUIDE}",
            self.version,
            fixed / 10_000,
            fixed / 100 % 100,
            fixed % 100
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PHP 8.5.14 in the official image, with `changes` on top.
    fn opcache(changes: &[(&'static str, &'static str)]) -> Opcache {
        let mut answer = BTreeMap::from([
            ("php", "8.5.14"),
            ("php_id", "80514"),
            ("opcache", "1"),
            ("opcache.enable", "1"),
            ("opcache.enable.file", ""),
            ("opcache.enable_cli", "0"),
            ("opcache.enable_cli.file", ""),
            ("opcache.jit", "disable"),
            ("opcache.jit_buffer_size", "64M"),
            ("running", "0"),
            ("place", "/usr/local/etc/php/conf.d/hamster.ini"),
        ]);
        answer.extend(changes.iter().copied());
        answer.retain(|_, value| *value != "(absent)");
        Opcache::read(&answer).expect("the answer is complete")
    }

    const ON: [(&str, &str); 3] = [
        ("opcache.enable_cli", "1"),
        ("running", "1"),
        ("jit_running", "0"),
    ];
    const JIT: [(&str, &str); 4] = [
        ("opcache.enable_cli", "1"),
        ("running", "1"),
        ("jit_running", "1"),
        ("opcache.jit", "tracing"),
    ];

    fn with(
        base: &[(&'static str, &'static str)],
        more: &[(&'static str, &'static str)],
    ) -> Opcache {
        opcache(&[base, more].concat())
    }

    #[test]
    fn php_as_it_ships_is_warned_about_with_the_line_that_changes_it() {
        let shipped = opcache(&[]);
        assert_eq!(shipped.summary(), "PHP 8.5.14, OPcache off, JIT off");
        assert_eq!(shipped.fields(), "php=8.5.14 opcache=off jit=off");
        assert_eq!(
            shipped.warning(Host::Container, false).unwrap(),
            "runs PHP without OPcache, so it is slower than it can be: opcache.enable_cli is 0, \
             PHP's default for the command line. To turn it on, rebuild the image with this line in the \
             Dockerfile: RUN printf 'opcache.enable_cli=1\\n' >> /usr/local/etc/php/conf.d/hamster.ini \
             (doc/PHP_SIZING.md, OPcache and JIT)"
        );
        let linux = shipped.warning(Host::Unix, false).unwrap();
        assert!(
            linux.contains(
                "put opcache.enable_cli=1 in /usr/local/etc/php/conf.d/hamster.ini and restart ("
            ),
            "{linux}"
        );
    }

    #[test]
    fn a_file_that_turns_it_off_is_the_one_to_change() {
        let file = [("opcache.enable_cli.file", "C:\\php\\php.ini")];
        let warning = opcache(&file).warning(Host::Windows, false).unwrap();
        assert!(
            warning.contains(
                "opcache.enable_cli is 0 in C:\\php\\php.ini. \
                 To turn it on, set opcache.enable_cli=1 in C:\\php\\php.ini and restart ("
            ),
            "{warning}"
        );
        let both = [
            ("opcache.enable", "0"),
            ("opcache.enable.file", "/etc/php.ini"),
        ];
        let warning = opcache(&both).warning(Host::Unix, false).unwrap();
        assert!(
            warning.contains(
                "set opcache.enable=1 in /etc/php.ini and put opcache.enable_cli=1 in \
                 /usr/local/etc/php/conf.d/hamster.ini and restart"
            ),
            "{warning}"
        );
    }

    #[test]
    fn a_missing_extension_and_one_that_does_not_start_are_told_apart() {
        let missing = opcache(&[("opcache", "0"), ("php", "8.3.38"), ("php_id", "80338")]);
        assert_eq!(
            missing.summary(),
            "PHP 8.3.38, without the OPcache extension"
        );
        assert_eq!(missing.fields(), "php=8.3.38 opcache=missing jit=off");
        let warning = missing.warning(Host::Unix, false).unwrap();
        assert!(
            warning.contains("Install the OPcache package for PHP 8.3"),
            "{warning}"
        );
        let warning = missing.warning(Host::Windows, false).unwrap();
        assert!(warning.contains("zend_extension=opcache"), "{warning}");

        let failed = opcache(&[("opcache.enable_cli", "1")]);
        assert_eq!(failed.fields(), "php=8.5.14 opcache=off jit=off");
        let warning = failed.warning(Host::Unix, false).unwrap();
        assert!(warning.contains("did not start it"), "{warning}");
    }

    #[test]
    fn opcache_without_jit_is_no_reason_to_warn() {
        for (changes, reason) in [
            (&[][..], "opcache.jit=disable"),
            (&[("opcache.jit", "")][..], "opcache.jit=off"),
            // PHP 8.3 and older as they ship.
            (
                &[("opcache.jit", "tracing"), ("opcache.jit_buffer_size", "0")][..],
                "opcache.jit_buffer_size=0",
            ),
            (
                &[("opcache.jit", "tracing")][..],
                "opcache.jit=tracing, but this PHP build or an extension such as Xdebug rules it out",
            ),
        ] {
            let on = with(&ON, changes);
            assert_eq!(
                on.summary(),
                format!("PHP 8.5.14, OPcache on, JIT off ({reason})")
            );
            assert_eq!(on.fields(), "php=8.5.14 opcache=on jit=off");
            assert_eq!(on.warning(Host::Windows, true), None);
        }
    }

    #[test]
    fn a_php_that_keeps_its_status_to_itself_is_taken_at_its_settings() {
        let silent = [("running", "(absent)"), ("jit_running", "(absent)")];
        assert_eq!(opcache(&silent).fields(), "php=8.5.14 opcache=off jit=off");
        assert_eq!(
            with(&JIT, &silent).fields(),
            "php=8.5.14 opcache=on jit=tracing"
        );
    }

    #[test]
    fn jit_is_warned_about_only_where_a_killed_worker_can_reach_others() {
        let old = [("php", "8.5.13"), ("php_id", "80513")];
        assert_eq!(with(&JIT, &old).warning(Host::Unix, false), None);
        for (host, prefork) in [
            (Host::Unix, true),
            (Host::Container, true),
            (Host::Windows, false),
        ] {
            let warning = with(&JIT, &old).warning(host, prefork).unwrap();
            assert!(warning.contains("CVE-2026-150691"), "{warning}");
            assert!(warning.contains("Use PHP 8.5.14 or later"), "{warning}");
            assert_eq!(with(&JIT, &[]).warning(host, prefork), None);
            assert_eq!(with(&ON, &old).warning(host, prefork), None);
        }
        for (id, use_instead) in [
            ("80100", Some("8.5.14")),
            ("80236", Some("8.2.37")),
            ("80337", Some("8.3.38")),
            ("80338", None),
            ("80428", Some("8.4.29")),
            ("80429", None),
            ("80600", Some("8.6.1")),
            ("80601", None),
            ("80700", None),
        ] {
            let warning = with(&JIT, &[("php_id", id)]).warning(Host::Unix, true);
            match use_instead {
                Some(version) => {
                    let warning = warning.unwrap();
                    assert!(
                        warning.contains(&format!("Use PHP {version} or later")),
                        "{id}: {warning}"
                    );
                }
                None => assert_eq!(warning, None, "{id}"),
            }
        }
    }

    #[test]
    fn an_incomplete_answer_is_no_answer() {
        assert_eq!(Opcache::read(&BTreeMap::new()), None);
        let cut_short = BTreeMap::from([("php", "8.5.14"), ("php_id", "80514"), ("opcache", "1")]);
        assert_eq!(Opcache::read(&cut_short), None);
    }
}
