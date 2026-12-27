//! PHP's OPcache and JIT in a pool's workers: the `opcache` setting, what PHP
//! really runs with, and what to tell an operator about it.
//!
//! A worker is a command-line PHP process, and there PHP leaves OPcache off
//! unless `opcache.enable_cli` is set, also where the extension is loaded and
//! on for a web server. Nothing else shows it: the application works, only
//! slower. So the server asks PHP at start and recommends it. Without `opcache` or
//! `HAMSTER_PHP_OPCACHE` it changes nothing itself, and running without
//! OPcache stays supported (`doc/PHP_SIZING.md`, *OPcache and JIT*).

use std::{
    collections::BTreeMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::php_sizing::{OPCACHE_ENV, Origin, PROBE_TIMEOUT};

/// Where the guide on this is, for the end of a warning.
const GUIDE: &str = "(doc/PHP_SIZING.md, OPcache and JIT)";

/// Both are the project's recommendation and never a requirement (owner
/// decision of 2026-12-23), so this is worded as advice and not as a fault.
const RECOMMENDED: &str = "runs without OPcache, which is recommended but optional";

/// `opcache`: how PHP's OPcache runs in the workers of a pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpcacheSetting {
    Off,
    /// OPcache without the JIT.
    On,
    /// OPcache with the tracing JIT. Not the function JIT, which made Laravel
    /// slower and its workers slow to start.
    Jit,
}

impl OpcacheSetting {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "on" => Ok(Self::On),
            "jit" => Ok(Self::Jit),
            _ => Err(format!("must be \"on\", \"jit\" or \"off\", not {value:?}")),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Jit => "jit",
        }
    }

    /// PHP's own settings for it. As `-d` they win over every `php.ini`.
    const fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Off => &["-d", "opcache.enable_cli=0"],
            Self::On => &[
                "-d",
                "opcache.enable=1",
                "-d",
                "opcache.enable_cli=1",
                "-d",
                "opcache.jit=disable",
            ],
            // 64M is PHP's own buffer since 8.4. It was 0, so no JIT, before.
            Self::Jit => &[
                "-d",
                "opcache.enable=1",
                "-d",
                "opcache.enable_cli=1",
                "-d",
                "opcache.jit=tracing",
                "-d",
                "opcache.jit_buffer_size=64M",
                // PHP stops compiling after 1,024 traces and 8,192 exits,
                // which a framework reaches in one page; the rest of the
                // application would then stay interpreted. The buffer is
                // still the limit on memory.
                "-d",
                "opcache.jit_max_root_traces=16384",
                "-d",
                "opcache.jit_max_side_traces=16384",
                "-d",
                "opcache.jit_max_exit_counters=65536",
                "-d",
                "opcache.jit_max_polymorphic_calls=8",
            ],
        }
    }
}

/// The setting as a pool's workers are started with it.
#[derive(Clone, Debug, Default)]
pub struct PoolOpcache {
    /// `None` leaves OPcache to PHP and its `php.ini`.
    setting: Option<OpcacheSetting>,
    /// Set when `"jit"` runs without the JIT here; see [`Self::check_jit`].
    /// Shared by every copy of the pool's worker configuration.
    jit_refused: Arc<AtomicBool>,
}

impl PoolOpcache {
    pub fn new(setting: Option<OpcacheSetting>) -> Self {
        Self {
            setting,
            jit_refused: Arc::default(),
        }
    }

    /// What to start PHP with, before the script.
    pub(crate) fn arguments(&self) -> &'static [&'static str] {
        match self.setting {
            None => &[],
            Some(OpcacheSetting::Jit) if self.jit_refused.load(Ordering::Acquire) => {
                OpcacheSetting::On.arguments()
            }
            Some(setting) => setting.arguments(),
        }
    }

    /// Whether `"on"` or `"jit"` turns OPcache on, rather than a `php.ini`.
    ///
    /// Only then does each worker on Windows get a cache of its own, by an
    /// `opcache.cache_id` (`php_worker::php_command`). There all PHP processes
    /// of one user with the same settings otherwise share one, and PHP is not
    /// safe at that: one that attaches while another still sets the memory up
    /// ends with 0xc0000005, which kept 4-11% of the starts of a four-worker
    /// pool from succeeding (doc/PHP_SIZING.md, *Windows*).
    pub(crate) fn is_ours(&self) -> bool {
        matches!(self.setting, Some(OpcacheSetting::On | OpcacheSetting::Jit))
    }

    /// Whether PHP's own settings alone decide if OPcache runs.
    pub(crate) fn is_left_to_php(&self) -> bool {
        self.setting.is_none()
    }

    /// Decides whether `"jit"` may run the JIT, before workers are started
    /// with it: not where they share a cache on a PHP without the fix for
    /// CVE-2026-150691 (see [`fix_for`]). Only for Hamster's own setting. A JIT
    /// that a `php.ini` turns on is the operator's, and is warned about.
    ///
    /// Asked again at every reload of the workers, which may be there to pick
    /// up a new PHP.
    pub(crate) async fn check_jit(&self, executable: &Path, shared_cache: bool) {
        if self.setting == Some(OpcacheSetting::Jit) && shared_cache {
            let safe = version_id(executable)
                .await
                .is_some_and(|version| fix_for(version).is_none());
            self.jit_refused.store(!safe, Ordering::Release);
        }
    }
}

/// `PHP_VERSION_ID`, without any `php.ini` and so without its extensions.
async fn version_id(executable: &Path) -> Option<u32> {
    let mut command = tokio::process::Command::new(executable);
    command
        .args(["-n", "-r", "echo PHP_VERSION_ID;"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::php_worker::CREATE_NO_WINDOW);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// When work on PHP's security release of December 17, 2026 can have reached
/// a build: a few days earlier, as distributions prepare theirs before the
/// announcement. 2026-12-10 00:00 UTC.
const SECURITY_RELEASE: u64 = 1_796_860_800;

/// The first version with the fixes of PHP's security release of December 17,
/// 2026 that this one should move to, or `None` when it has them.
///
/// One of them, CVE-2026-150691 (GHSA-72xx-jh52-448m), is about the JIT.
/// Without it the JIT keeps pointers to the compiling process's memory in the
/// shared cache. A process killed in the middle leaves them there, and every
/// other process on that cache may follow them. The server kills a worker at
/// `request_timeout`, so this matters wherever workers share a cache: forked
/// from one parent, or on Windows when a `php.ini` turns OPcache on. Any other
/// worker has a cache of its own, which ends with it.
fn fix_for(version_id: u32) -> Option<&'static str> {
    let (fixed, name) = match version_id / 100 {
        802 => (80_237, "8.2.37"),
        803 => (80_338, "8.3.38"),
        804 => (80_429, "8.4.29"),
        806 => (80_601, "8.6.1"),
        branch if branch > 806 => return None,
        // 8.0 and 8.1 are no longer maintained: move to a branch that is.
        _ => (80_514, "8.5.14"),
    };
    (version_id < fixed).then_some(name)
}

/// The part of the probe (`php_sizing::PROBE`) that reports OPcache. It
/// prints what PHP says and leaves the conclusions to [`Opcache::read`].
///
/// `running` stays empty when PHP will not say, because
/// `opcache.restrict_api` or `disable_functions` keeps the status from it.
pub(crate) const PROBE: &str = r#"
$say('php', PHP_VERSION);
$say('php_id', PHP_VERSION_ID);
ob_start();
@phpinfo(INFO_GENERAL);
if (preg_match('/^Build Date => (.+)$/m', (string) ob_get_clean(), $built)) {
    $say('built', (int) strtotime($built[1] . ' UTC'));
}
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
"#;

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
    /// When this PHP was compiled, in seconds since 1970, if it says so.
    built: Option<u64>,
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
            built: answer
                .get("built")
                .and_then(|built| built.parse().ok())
                .filter(|built| *built > 0),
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

    /// What to say about a PHP that lacks the security fixes of
    /// December 17, 2026.
    ///
    /// A distribution puts the fixes into its older version and leaves the
    /// number as it was, so the number alone proves nothing. A build from
    /// before the fixes existed cannot have them.
    pub fn security_warning(&self) -> Option<String> {
        let fixed = fix_for(self.version_id)?;
        (self.built? < SECURITY_RELEASE).then(|| {
            format!(
                "runs PHP {}, built before PHP's security release of December 17, 2026, which \
                 fixes 15 vulnerabilities, some of them critical. Use PHP {fixed} or later, or \
                 your distribution's update",
                self.version
            )
        })
    }

    /// What the operator of a pool should hear about unasked, if anything.
    /// `setting` is the pool's own `opcache`; `shared_cache` whether its
    /// workers share one.
    ///
    /// JIT off is how PHP ships, so without a setting that asks for it, it is
    /// in [`Self::summary`] and not here.
    pub fn warning(&self, setting: Option<OpcacheSetting>, shared_cache: bool) -> Option<String> {
        let unfixed = fix_for(self.version_id).filter(|_| shared_cache);
        let version = &self.version;
        let warning = match (setting, &self.state) {
            (Some(OpcacheSetting::Off), _) => return None,
            (_, State::Missing) => {
                format!(
                    "{RECOMMENDED}: this PHP does not load the extension. For faster PHP install \
                     its OPcache package, or add zend_extension=opcache to its php.ini; \
                     {OPCACHE_ENV}=off ends this message"
                )
            }
            (None, State::Off(off)) => format!(
                "{RECOMMENDED}: {}. For faster PHP set {OPCACHE_ENV}=jit (OPcache and JIT) or on \
                 (OPcache alone), or opcache = \"jit\" in the file; off ends this message",
                off.iter()
                    .map(|Off { name, file }| match file {
                        Some(file) => format!("{name} is 0 in {file}"),
                        None => format!("{name} is 0, PHP's default for the command line"),
                    })
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
            (_, State::Off(_) | State::NotStarted) => {
                "runs without OPcache: it is turned on, but this PHP did not start it".to_owned()
            }
            (Some(OpcacheSetting::Jit), State::On(Jit::Off(reason))) => match unfixed {
                Some(fixed) => format!(
                    "runs OPcache without the JIT it was set to: on PHP {version} a worker killed \
                     while the JIT compiles, as at request_timeout, can corrupt the others that \
                     share its cache (CVE-2026-150691). Use PHP {fixed} or later"
                ),
                None => format!("runs OPcache without the JIT it was set to: {reason}"),
            },
            (None, State::On(Jit::On(_))) => format!(
                "runs OPcache's JIT on PHP {version}, where a worker killed while it compiles, as \
                 at request_timeout, can corrupt the others that share its cache \
                 (CVE-2026-150691). Use PHP {} or later, or a distribution's build with that fix, \
                 or set opcache.jit=disable",
                unfixed?
            ),
            (_, State::On(_)) => return None,
        };
        Some(format!("{warning} {GUIDE}"))
    }
}

/// Where the setting was taken from, for the end of the log line.
pub fn describe_setting(
    setting: Option<OpcacheSetting>,
    origin: Origin,
    replaced: Option<OpcacheSetting>,
) -> String {
    match (setting, origin) {
        (Some(setting), Origin::Environment) => format!(
            "from {OPCACHE_ENV}={}{}",
            setting.name(),
            replaced.map_or_else(String::new, |replaced| format!(
                ", replacing {} in the file",
                replaced.name()
            ))
        ),
        (Some(setting), _) => format!(
            "from opcache = \"{}\" in the configuration file",
            setting.name()
        ),
        (None, _) => "PHP's own settings".to_owned(),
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
    fn php_as_it_ships_is_warned_about_until_opcache_is_set() {
        let shipped = opcache(&[]);
        assert_eq!(shipped.summary(), "PHP 8.5.14, OPcache off, JIT off");
        assert_eq!(shipped.fields(), "php=8.5.14 opcache=off jit=off");
        assert_eq!(
            shipped.warning(None, false).unwrap(),
            "runs without OPcache, which is recommended but optional: opcache.enable_cli is 0, \
             PHP's default for the command line. For faster PHP set HAMSTER_PHP_OPCACHE=jit \
             (OPcache and JIT) or on (OPcache alone), or opcache = \"jit\" in the file; off ends \
             this message (doc/PHP_SIZING.md, OPcache and JIT)"
        );
        assert_eq!(shipped.warning(Some(OpcacheSetting::Off), false), None);

        let file = opcache(&[
            ("opcache.enable_cli.file", "C:\\php\\php.ini"),
            ("opcache.enable", "0"),
            ("opcache.enable.file", "C:\\php\\php.ini"),
        ]);
        let warning = file.warning(None, true).unwrap();
        assert!(
            warning.contains(
                "opcache.enable is 0 in C:\\php\\php.ini and opcache.enable_cli is 0 in C:\\php\\php.ini."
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
        let failed = opcache(&[("opcache.enable_cli", "1")]);
        assert_eq!(failed.fields(), "php=8.5.14 opcache=off jit=off");
        for setting in [None, Some(OpcacheSetting::On), Some(OpcacheSetting::Jit)] {
            let warning = missing.warning(setting, false).unwrap();
            assert!(warning.contains("does not load the extension"), "{warning}");
            let warning = failed.warning(setting, false).unwrap();
            assert!(warning.contains("did not start it"), "{warning}");
        }
        assert_eq!(missing.warning(Some(OpcacheSetting::Off), false), None);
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
            assert_eq!(on.warning(None, true), None);
            assert_eq!(on.warning(Some(OpcacheSetting::On), true), None);
            let asked = on.warning(Some(OpcacheSetting::Jit), false).unwrap();
            assert!(
                asked.contains(&format!("the JIT it was set to: {reason}")),
                "{asked}"
            );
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
        assert_eq!(with(&JIT, &old).warning(None, false), None);
        assert_eq!(with(&JIT, &[]).warning(None, true), None);
        assert_eq!(with(&ON, &old).warning(None, true), None);
        // Turned on in php.ini: left on, with a warning.
        let warning = with(&JIT, &old).warning(None, true).unwrap();
        assert!(
            warning.starts_with("runs OPcache's JIT on PHP 8.5.13,"),
            "{warning}"
        );
        assert!(warning.contains("Use PHP 8.5.14 or later"), "{warning}");
        // Asked of Hamster: refused, and said so.
        let refused = with(&ON, &old).warning(Some(OpcacheSetting::Jit), true);
        let refused = refused.unwrap();
        assert!(
            refused.starts_with("runs OPcache without the JIT"),
            "{refused}"
        );
        assert!(refused.contains("Use PHP 8.5.14 or later"), "{refused}");

        for (id, fixed) in [
            (80_100, Some("8.5.14")),
            (80_236, Some("8.2.37")),
            (80_337, Some("8.3.38")),
            (80_338, None),
            (80_428, Some("8.4.29")),
            (80_429, None),
            (80_513, Some("8.5.14")),
            (80_514, None),
            (80_600, Some("8.6.1")),
            (80_601, None),
            (80_700, None),
        ] {
            assert_eq!(fix_for(id), fixed, "{id}");
        }
    }

    #[test]
    fn a_php_built_before_the_security_release_is_named() {
        let warning =
            |changes: &[(&'static str, &'static str)]| opcache(changes).security_warning();
        let old = [
            ("php", "8.3.6"),
            ("php_id", "80306"),
            ("built", "1795045327"),
        ];
        let text = warning(&old).expect("an old PHP");
        assert!(text.starts_with("runs PHP 8.3.6, built before"), "{text}");
        assert!(text.contains("Use PHP 8.3.38 or later"), "{text}");
        // The same version from a distribution that has put the fixes in.
        assert_eq!(
            warning(&[
                ("php", "8.3.6"),
                ("php_id", "80306"),
                ("built", "1797700000")
            ]),
            None
        );
        // It has the fixes, or does not say when it was built.
        assert_eq!(warning(&[("built", "1795045327")]), None);
        assert_eq!(warning(&[("php_id", "80306")]), None);
        assert_eq!(warning(&[("php_id", "80306"), ("built", "0")]), None);
    }

    #[test]
    fn the_setting_is_one_of_three_words() {
        for (text, setting) in [
            ("on", OpcacheSetting::On),
            ("JIT", OpcacheSetting::Jit),
            (" off ", OpcacheSetting::Off),
        ] {
            assert_eq!(OpcacheSetting::parse(text), Ok(setting));
        }
        for text in ["", "1", "true", "yes", "tracing", "function"] {
            let error = OpcacheSetting::parse(text).unwrap_err();
            assert!(error.contains("\"on\", \"jit\" or \"off\""), "{error}");
        }
    }

    /// A PHP that does not say its version is not trusted with a shared cache.
    #[tokio::test]
    async fn the_jit_is_refused_when_the_version_is_unknown() {
        let jit = PoolOpcache::new(Some(OpcacheSetting::Jit));
        let nowhere = Path::new("no-such-php");
        assert!(jit.arguments().contains(&"opcache.jit=tracing"));
        jit.check_jit(nowhere, false).await;
        assert!(jit.arguments().contains(&"opcache.jit=tracing"));
        let workers = jit.clone();
        jit.check_jit(nowhere, true).await;
        assert_eq!(workers.arguments(), OpcacheSetting::On.arguments());

        let off = PoolOpcache::new(Some(OpcacheSetting::Off));
        off.check_jit(nowhere, true).await;
        assert_eq!(off.arguments(), ["-d", "opcache.enable_cli=0"]);
        assert!(PoolOpcache::default().arguments().is_empty());
    }

    #[test]
    fn the_log_says_where_the_setting_came_from() {
        let (on, jit) = (Some(OpcacheSetting::On), Some(OpcacheSetting::Jit));
        assert_eq!(
            describe_setting(jit, Origin::Environment, on),
            "from HAMSTER_PHP_OPCACHE=jit, replacing on in the file"
        );
        assert_eq!(
            describe_setting(on, Origin::File, None),
            "from opcache = \"on\" in the configuration file"
        );
        assert_eq!(
            describe_setting(None, Origin::Default, None),
            "PHP's own settings"
        );
    }

    #[test]
    fn an_incomplete_answer_is_no_answer() {
        assert_eq!(Opcache::read(&BTreeMap::new()), None);
        let cut_short = BTreeMap::from([("php", "8.5.14"), ("php_id", "80514"), ("opcache", "1")]);
        assert_eq!(Opcache::read(&cut_short), None);
    }
}
