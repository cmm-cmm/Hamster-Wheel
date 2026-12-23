//! How many PHP workers a pool runs, how much memory each may use, and where
//! those two numbers came from.
//!
//! They are the settings a deployment most often gets wrong without noticing:
//! `php.workers` is 1 unless set, and PHP's own `memory_limit` is 128M when no
//! `php.ini` says otherwise, which is how the official PHP images ship. So
//! both can be set from the environment (`docker run -e`), `"auto"` picks the
//! worker count from the CPUs and memory this process may use, and the server
//! says at start what each pool runs with and why (`doc/PHP_SIZING.md`).
//!
//! Precedence, highest first: the environment, the configuration file, the
//! default. The default stays 1 worker for all of 1.x
//! (`doc/PACKAGING_UPGRADE_ROLLBACK.md`, *Compatibility*).

use std::{fmt, process::Stdio, time::Duration};

use serde::{Deserialize, Deserializer, de};

use crate::{
    host_limits::{HostLimits, MemoryLimit},
    php_worker::MAX_WORKERS,
};

/// Overrides `workers` of every `php_worker` location.
pub const WORKERS_ENV: &str = "HAMSTER_PHP_WORKERS";
/// Overrides `memory_limit` of every `php_worker` location.
pub const MEMORY_LIMIT_ENV: &str = "HAMSTER_PHP_MEMORY_LIMIT";

/// Overrides `opcache` of every `php_worker` location.
pub const OPCACHE_ENV: &str = "HAMSTER_PHP_OPCACHE";

/// `php.workers` when neither the file nor the environment sets it.
pub const DEFAULT_WORKERS: usize = 1;

const MIB: u64 = 1024 * 1024;
/// PHP's built-in `memory_limit`, which holds when no `php.ini` is loaded.
const PHP_DEFAULT_MEMORY_LIMIT: u64 = 128 * MIB;
/// What `"auto"` sets aside for a worker whose `memory_limit` is `-1`.
const UNLIMITED_WORKER_ALLOWANCE: u64 = 256 * MIB;
/// Below this PHP cannot boot a framework, and a worker at rest is already
/// tens of MiB. The same floor as `php.max_worker_memory`.
const MIN_MEMORY_LIMIT: u64 = 16 * MIB;
const MAX_MEMORY_LIMIT: u64 = 1024 * 1024 * MIB;
/// How long the PHP probe at start may take before its answer is given up.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// `workers`: a number, or `"auto"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkersSetting {
    Count(usize),
    Auto,
}

impl WorkersSetting {
    fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("auto") {
            return Some(Self::Auto);
        }
        value
            .parse()
            .ok()
            .filter(|count| (1..=MAX_WORKERS).contains(count))
            .map(Self::Count)
    }
}

impl fmt::Display for WorkersSetting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count(count) => write!(formatter, "{count}"),
            Self::Auto => formatter.write_str("auto"),
        }
    }
}

impl<'de> Deserialize<'de> for WorkersSetting {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = WorkersSetting;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number of workers or \"auto\"")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                // The range is checked where the location's name is known.
                usize::try_from(value)
                    .map(WorkersSetting::Count)
                    .map_err(|_| E::invalid_value(de::Unexpected::Signed(value), &self))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                usize::try_from(value)
                    .map(WorkersSetting::Count)
                    .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(value), &self))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.eq_ignore_ascii_case("auto") {
                    Ok(WorkersSetting::Auto)
                } else {
                    Err(E::invalid_value(de::Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// A PHP `memory_limit` as PHP reads it: bytes with an optional `K`, `M` or
/// `G`, or `-1` for none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryLimitSetting {
    text: String,
    /// `None` for `-1`.
    bytes: Option<u64>,
}

impl MemoryLimitSetting {
    /// Accepts only what PHP reads the way it looks. PHP itself takes `256MB`
    /// as 256 bytes with a warning nobody sees, and the worker then dies.
    pub fn parse(value: &str) -> Result<Self, String> {
        let text = value.trim().to_ascii_uppercase();
        if text == "-1" {
            return Ok(Self { text, bytes: None });
        }
        let bytes = php_bytes(&text).ok_or_else(|| {
            format!(
                "must be a size such as \"256M\" or \"1G\", or \"-1\" for no limit, not {value:?}"
            )
        })?;
        if !(MIN_MEMORY_LIMIT..=MAX_MEMORY_LIMIT).contains(&bytes) {
            return Err(format!(
                "must be between 16M and 1024G, or \"-1\" for no limit, not {value:?}"
            ));
        }
        Ok(Self {
            text,
            bytes: Some(bytes),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// Bytes of a PHP size such as `128M`; `None` for `-1` or anything else.
fn php_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let (digits, unit) = match text.char_indices().last()? {
        (at, 'k' | 'K') => (&text[..at], 1024),
        (at, 'm' | 'M') => (&text[..at], MIB),
        (at, 'g' | 'G') => (&text[..at], 1024 * MIB),
        _ => (text, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// `opcache`: how PHP's OPcache runs in the workers.
///
/// PHP's command line leaves it off (`opcache.enable_cli` is 0 unless a
/// `php.ini` says otherwise, and the official images ship none), so a pool that
/// sets nothing compiles its code without the optimizer and without the JIT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpcacheSetting {
    Off,
    On,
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

    /// The `-d` settings that ask PHP for it. They win over `php.ini`.
    pub(crate) const fn php_settings(self) -> &'static [&'static str] {
        match self {
            Self::Off => &["opcache.enable_cli=0"],
            Self::On => &["opcache.enable=1", "opcache.enable_cli=1"],
            // 64M is PHP's own buffer size since 8.4; it was 0, no JIT, before.
            Self::Jit => &[
                "opcache.enable=1",
                "opcache.enable_cli=1",
                "opcache.jit=tracing",
                "opcache.jit_buffer_size=64M",
            ],
        }
    }
}

/// The settings as the environment gives them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    workers: Option<WorkersSetting>,
    memory_limit: Option<MemoryLimitSetting>,
    opcache: Option<OpcacheSetting>,
}

impl Overrides {
    pub fn from_environment() -> Result<Self, String> {
        Self::read(|name| std::env::var_os(name))
    }

    /// An empty value counts as unset: Compose passes one for
    /// `HAMSTER_PHP_WORKERS: ${WORKERS:-}`.
    fn read(variable: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<Self, String> {
        let value = |name: &str| {
            variable(name)
                .map(|value| value.to_string_lossy().trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        Ok(Self {
            workers: value(WORKERS_ENV)
                .map(|value| {
                    WorkersSetting::parse(&value).ok_or_else(|| {
                        format!(
                            "environment variable {WORKERS_ENV} must be a whole number from 1 to {MAX_WORKERS} or auto, not {value:?}"
                        )
                    })
                })
                .transpose()?,
            memory_limit: value(MEMORY_LIMIT_ENV)
                .map(|value| {
                    MemoryLimitSetting::parse(&value)
                        .map_err(|error| format!("environment variable {MEMORY_LIMIT_ENV} {error}"))
                })
                .transpose()?,
            opcache: value(OPCACHE_ENV)
                .map(|value| {
                    OpcacheSetting::parse(&value)
                        .map_err(|error| format!("environment variable {OPCACHE_ENV} {error}"))
                })
                .transpose()?,
        })
    }
}

/// Where a pool's setting was taken from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Default,
    File,
    Environment,
}

impl Origin {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::File => "file",
            Self::Environment => "environment",
        }
    }
}

/// What one pool runs with, decided when the configuration is compiled.
#[derive(Clone, Debug)]
pub struct PoolSizing {
    pub workers: usize,
    pub setting: WorkersSetting,
    pub workers_origin: Origin,
    /// The file's own value, when the environment replaced it.
    replaced_workers: Option<WorkersSetting>,
    /// `None` leaves `memory_limit` to PHP and its `php.ini`.
    pub memory_limit: Option<MemoryLimitSetting>,
    pub memory_origin: Origin,
    replaced_memory: Option<MemoryLimitSetting>,
    /// `None` leaves OPcache to PHP and its `php.ini`.
    pub opcache: Option<OpcacheSetting>,
    pub opcache_origin: Origin,
    limits: HostLimits,
    /// What `"auto"` gives here, whether or not it is in use.
    pub auto_workers: usize,
}

impl PoolSizing {
    /// `pools` is the number of PHP pools in the configuration: they share
    /// one machine, so `"auto"` gives each an equal part of the memory.
    pub fn new(
        file_workers: Option<WorkersSetting>,
        file_memory: Option<MemoryLimitSetting>,
        file_opcache: Option<OpcacheSetting>,
        overrides: &Overrides,
        limits: HostLimits,
        pools: usize,
    ) -> Self {
        let (setting, workers_origin) = match (overrides.workers, file_workers) {
            (Some(setting), _) => (setting, Origin::Environment),
            (None, Some(setting)) => (setting, Origin::File),
            (None, None) => (WorkersSetting::Count(DEFAULT_WORKERS), Origin::Default),
        };
        let (memory_limit, memory_origin) = match (&overrides.memory_limit, &file_memory) {
            (Some(limit), _) => (Some(limit.clone()), Origin::Environment),
            (None, Some(limit)) => (Some(limit.clone()), Origin::File),
            (None, None) => (None, Origin::Default),
        };
        let (opcache, opcache_origin) = match (overrides.opcache, file_opcache) {
            (Some(setting), _) => (Some(setting), Origin::Environment),
            (None, Some(setting)) => (Some(setting), Origin::File),
            (None, None) => (None, Origin::Default),
        };
        let auto_workers = auto_workers(limits, memory_limit.as_ref(), pools);
        Self {
            workers: match setting {
                WorkersSetting::Count(count) => count,
                WorkersSetting::Auto => auto_workers,
            },
            setting,
            workers_origin,
            replaced_workers: file_workers
                .filter(|_| workers_origin == Origin::Environment)
                .filter(|file| *file != setting),
            replaced_memory: file_memory
                .filter(|_| memory_origin == Origin::Environment)
                .filter(|file| Some(file) != memory_limit.as_ref()),
            memory_limit,
            memory_origin,
            opcache,
            opcache_origin,
            limits,
            auto_workers,
        }
    }

    /// One line on the worker count and one on memory, joined, for the log.
    ///
    /// `php` is what the PHP binary itself reported, when it could be asked.
    pub fn summary(&self, php: Option<&PhpSettings>) -> String {
        let replaced = |value: Option<String>| {
            value.map_or_else(String::new, |value| {
                format!(", replacing {value} in the file")
            })
        };
        let machine = || {
            let cpus = match self.limits.cpus {
                1 => "1 CPU".to_owned(),
                cpus => format!("{cpus} CPUs"),
            };
            match self.limits.memory {
                Some(memory) => format!("{cpus} and {}", memory.describe()),
                None => cpus,
            }
        };
        let workers = match (self.setting, self.workers_origin) {
            (WorkersSetting::Auto, Origin::Environment) => format!(
                "{WORKERS_ENV}=auto, from {}{}",
                machine(),
                replaced(self.replaced_workers.map(|value| value.to_string()))
            ),
            (WorkersSetting::Auto, _) => format!("workers = \"auto\", from {}", machine()),
            (WorkersSetting::Count(_), Origin::Environment) => format!(
                "from {WORKERS_ENV}{}",
                replaced(self.replaced_workers.map(|value| value.to_string()))
            ),
            (WorkersSetting::Count(_), Origin::File) => "from the configuration file".to_owned(),
            (WorkersSetting::Count(_), Origin::Default) => "the default; not set".to_owned(),
        };
        let memory = match (&self.memory_limit, self.memory_origin, php) {
            (Some(limit), Origin::Environment, _) => format!(
                "{} (from {MEMORY_LIMIT_ENV}{})",
                limit.as_str(),
                replaced(
                    self.replaced_memory
                        .as_ref()
                        .map(|value| value.as_str().to_owned())
                )
            ),
            (Some(limit), _, _) => format!("{} (from the configuration file)", limit.as_str()),
            (None, _, Some(php)) => format!(
                "{} ({})",
                php.memory_limit,
                match &php.ini_file {
                    Some(file) => format!("from {file}"),
                    None => "PHP's own default; no php.ini sets it".to_owned(),
                }
            ),
            (None, _, None) => "left to PHP".to_owned(),
        };
        let opcache = match (self.opcache, self.opcache_origin) {
            (Some(setting), Origin::Environment) => {
                format!("{} (from {OPCACHE_ENV})", setting.name())
            }
            (Some(setting), _) => format!("{} (from the configuration file)", setting.name()),
            (None, _) => match php.map(|php| php.opcache) {
                Some(state) => format!("{} (PHP's own settings)", state.name()),
                None => "left to PHP".to_owned(),
            },
        };
        format!(
            "{} worker{} ({workers}); memory_limit per worker {memory}; OPcache {opcache}",
            self.workers,
            if self.workers == 1 { "" } else { "s" }
        )
    }

    /// What an operator should hear about unasked, if anything.
    pub fn warnings(&self, php: Option<&PhpSettings>) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.workers_origin == Origin::Default && self.auto_workers > self.workers {
            warnings.push(format!(
                "runs 1 worker because workers is not set, so PHP handles one request at a time; \
                 set {WORKERS_ENV}=auto or workers = \"auto\" ({} here), or a number (doc/PHP_SIZING.md)",
                self.auto_workers
            ));
        }
        match (self.opcache, php.map(|php| php.opcache)) {
            (None, Some(OpcacheState::Off)) => warnings.push(format!(
                "runs PHP without OPcache, which PHP leaves off for command-line programs; \
                 a Laravel page took up to a third more CPU that way. \
                 Set {OPCACHE_ENV}=jit or opcache = \"jit\" (doc/PHP_SIZING.md)"
            )),
            (Some(OpcacheSetting::On | OpcacheSetting::Jit), Some(OpcacheState::Missing)) => {
                warnings.push(
                    "asks for OPcache, but this PHP does not have the extension; \
                     before PHP 8.5 the official images need docker-php-ext-install opcache"
                        .to_owned(),
                );
            }
            (Some(OpcacheSetting::Jit), Some(OpcacheState::On)) => warnings.push(
                "asks for OPcache's JIT, but PHP runs without it: this build has none, or an \
                 extension such as Xdebug turned it off"
                    .to_owned(),
            ),
            _ => {}
        }
        let limit = match &self.memory_limit {
            Some(limit) => limit.bytes,
            None => php.and_then(|php| php_bytes(&php.memory_limit)),
        };
        if let (Some(limit), Some(memory)) = (limit, self.limits.memory)
            && limit.saturating_mul(self.workers as u64) > memory.bytes
        {
            warnings.push(format!(
                "may need more memory than there is: {} x memory_limit {} MiB is {} MiB, with {}; \
                 when it runs out the kernel kills workers mid-request. \
                 Lower workers or memory_limit, or allow more memory (doc/PHP_SIZING.md)",
                self.workers,
                limit / MIB,
                limit.saturating_mul(self.workers as u64) / MIB,
                memory.describe()
            ));
        }
        warnings
    }

    pub fn memory(&self) -> Option<MemoryLimit> {
        self.limits.memory
    }
}

/// The worker count `"auto"` stands for.
///
/// Two per CPU: a worker waiting for a database or another service leaves its
/// CPU idle, and on a page that only computes the second one cost nothing (a
/// Laravel page on 4 CPUs answered 3,107 requests a second with 4 workers,
/// 3,603 with 8 and 3,715 with 16; one that waits 20 ms, 190, 374 and 734).
/// Never fewer than two, so that one slow request does not hold up the rest,
/// as long as memory allows: a quarter is left to the server and the system
/// and the rest is divided by what one worker may use.
fn auto_workers(
    limits: HostLimits,
    memory_limit: Option<&MemoryLimitSetting>,
    pools: usize,
) -> usize {
    let by_cpu = limits.cpus.saturating_mul(2).max(2);
    let by_memory = limits.memory.map_or(MAX_WORKERS, |memory| {
        let worker = match memory_limit {
            None => PHP_DEFAULT_MEMORY_LIMIT,
            Some(limit) => limit.bytes.unwrap_or(UNLIMITED_WORKER_ALLOWANCE),
        };
        let share = memory.bytes / 4 * 3 / pools.max(1) as u64;
        usize::try_from(share / worker.max(1)).unwrap_or(MAX_WORKERS)
    });
    by_cpu.min(by_memory).clamp(1, MAX_WORKERS)
}

/// What the PHP binary reports about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhpSettings {
    pub memory_limit: String,
    /// The file that sets it, or `None` when none does.
    pub ini_file: Option<String>,
    pub opcache: OpcacheState,
}

/// What OPcache does in this PHP's workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpcacheState {
    Missing,
    Off,
    On,
    Jit,
}

impl OpcacheState {
    const fn name(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Off => "off",
            Self::On => "on",
            Self::Jit => "jit",
        }
    }
}

/// Prints `memory_limit` and, on a second line, the last of PHP's files that
/// sets it: later files win. The third line is OPcache's state.
const PROBE: &str = r#"
$from = '';
$files = explode(',', (string) php_ini_loaded_file() . ',' . (string) php_ini_scanned_files());
foreach (array_filter(array_map('trim', $files)) as $file) {
    $settings = @parse_ini_file($file, false, INI_SCANNER_RAW);
    if (is_array($settings) && isset($settings['memory_limit'])) {
        $from = $file;
    }
}
echo ini_get('memory_limit'), "\n", $from, "\n";
$status = function_exists('opcache_get_status') ? @opcache_get_status(false) : false;
if (!extension_loaded('Zend OPcache')) {
    echo "missing\n";
} elseif (!is_array($status) || empty($status['opcache_enabled'])) {
    echo "off\n";
} else {
    echo empty($status['jit']['on']) ? "on\n" : "jit\n";
}
"#;

/// Asks PHP, started as a pool starts it, for its `memory_limit`, where it
/// read it, and whether OPcache runs.
///
/// Only for the start-up report, so a binary that cannot answer, or not in
/// time, costs nothing but the detail.
pub async fn probe(mut command: tokio::process::Command) -> Option<PhpSettings> {
    command
        .arg("-r")
        .arg(PROBE)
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
    parse_probe(&String::from_utf8_lossy(&output.stdout))
}

fn parse_probe(answer: &str) -> Option<PhpSettings> {
    let mut lines = answer.lines().map(str::trim);
    let memory_limit = lines.next().filter(|value| !value.is_empty())?.to_owned();
    if memory_limit != "-1" && php_bytes(&memory_limit).is_none() {
        return None;
    }
    Some(PhpSettings {
        memory_limit,
        ini_file: lines
            .next()
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        opcache: match lines.next()? {
            "missing" => OpcacheState::Missing,
            "off" => OpcacheState::Off,
            "on" => OpcacheState::On,
            "jit" => OpcacheState::Jit,
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_limits::MemorySource;

    fn limits(cpus: usize, mib: u64) -> HostLimits {
        HostLimits {
            cpus,
            memory: Some(MemoryLimit {
                bytes: mib * MIB,
                source: MemorySource::ControlGroup,
            }),
        }
    }

    fn overrides(variables: &[(&str, &str)]) -> Result<Overrides, String> {
        Overrides::read(|name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| (*value).into())
        })
    }

    fn size(value: &str) -> MemoryLimitSetting {
        MemoryLimitSetting::parse(value).unwrap()
    }

    #[test]
    fn auto_takes_two_per_cpu_within_three_quarters_of_the_memory() {
        for (cpus, mib, expected) in [
            (1, 256, 1),
            (1, 512, 2),
            (1, 1024, 2),
            (2, 512, 3),
            (2, 2048, 4),
            (4, 4096, 8),
            (4, 1024, 6),
            (64, 1024 * 1024, 64),
            // Too small for even one worker's limit: still a server.
            (2, 64, 1),
        ] {
            assert_eq!(
                auto_workers(limits(cpus, mib), None, 1),
                expected,
                "{cpus} CPUs, {mib} MiB"
            );
        }
    }

    #[test]
    fn auto_counts_the_memory_limit_and_the_other_pools() {
        let machine = limits(4, 2048);
        assert_eq!(auto_workers(machine, None, 1), 8);
        assert_eq!(auto_workers(machine, Some(&size("512M")), 1), 3);
        assert_eq!(auto_workers(machine, Some(&size("-1")), 1), 6);
        assert_eq!(auto_workers(machine, None, 2), 6);
        let unknown = HostLimits {
            cpus: 4,
            memory: None,
        };
        assert_eq!(auto_workers(unknown, None, 1), 8);
    }

    #[test]
    fn the_environment_wins_over_the_file_and_the_file_over_the_default() {
        let machine = limits(2, 2048);
        let none = Overrides::default();
        let sizing = |file, memory: Option<&str>, overrides: &Overrides| {
            PoolSizing::new(file, memory.map(size), None, overrides, machine, 1)
        };

        let default = sizing(None, None, &none);
        assert_eq!(
            (default.workers, default.workers_origin),
            (1, Origin::Default)
        );
        assert_eq!(default.memory_limit, None);

        let file = sizing(Some(WorkersSetting::Count(3)), Some("256M"), &none);
        assert_eq!((file.workers, file.workers_origin), (3, Origin::File));
        assert_eq!(file.memory_limit, Some(size("256M")));

        let auto = sizing(Some(WorkersSetting::Auto), None, &none);
        assert_eq!((auto.workers, auto.workers_origin), (4, Origin::File));

        let environment = overrides(&[(WORKERS_ENV, "5"), (MEMORY_LIMIT_ENV, "192m")]).unwrap();
        let both = sizing(Some(WorkersSetting::Count(3)), Some("256M"), &environment);
        assert_eq!(
            (both.workers, both.workers_origin),
            (5, Origin::Environment)
        );
        assert_eq!(both.memory_limit, Some(size("192M")));
        let summary = both.summary(None);
        assert_eq!(
            summary,
            "5 workers (from HAMSTER_PHP_WORKERS, replacing 3 in the file); \
             memory_limit per worker 192M (from HAMSTER_PHP_MEMORY_LIMIT, replacing 256M in the file); OPcache left to PHP"
        );
    }

    #[test]
    fn a_wrong_variable_is_an_error_that_names_it_and_an_empty_one_is_unset() {
        for value in ["0", "65", "-1", "four", "2.5"] {
            let error = overrides(&[(WORKERS_ENV, value)]).unwrap_err();
            assert!(error.contains(WORKERS_ENV), "{error}");
            assert!(error.contains("1 to 64 or auto"), "{error}");
        }
        // PHP reads 256MB as 256 bytes.
        let error = overrides(&[(MEMORY_LIMIT_ENV, "256MB")]).unwrap_err();
        assert!(error.contains(MEMORY_LIMIT_ENV), "{error}");
        assert!(error.contains("\"256M\""), "{error}");
        assert_eq!(
            overrides(&[(WORKERS_ENV, ""), (MEMORY_LIMIT_ENV, " ")]),
            Ok(Overrides::default())
        );
        assert_eq!(
            overrides(&[(WORKERS_ENV, " AUTO ")]).unwrap().workers,
            Some(WorkersSetting::Auto)
        );
    }

    #[test]
    fn memory_limits_are_the_sizes_php_reads_as_written() {
        assert_eq!(size("256M").bytes, Some(256 * MIB));
        assert_eq!(size(" 1g ").as_str(), "1G");
        assert_eq!(size("134217728").bytes, Some(128 * MIB));
        assert_eq!(size("-1").bytes, None);
        for value in [
            "", "M", "256 M", "256MB", "1.5G", "-2", "15M", "2048G", "lots",
        ] {
            assert!(MemoryLimitSetting::parse(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn the_summary_says_where_the_defaults_come_from() {
        let sizing = PoolSizing::new(None, None, None, &Overrides::default(), limits(2, 1024), 1);
        let php = PhpSettings {
            memory_limit: "128M".to_owned(),
            ini_file: None,
            opcache: OpcacheState::On,
        };
        assert_eq!(
            sizing.summary(Some(&php)),
            "1 worker (the default; not set); memory_limit per worker 128M (PHP's own default; no php.ini sets it); \
             OPcache on (PHP's own settings)"
        );
        let warnings = sizing.warnings(Some(&php));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("HAMSTER_PHP_WORKERS=auto"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("(4 here)"), "{warnings:?}");

        let auto = PoolSizing::new(
            Some(WorkersSetting::Auto),
            None,
            None,
            &Overrides::default(),
            limits(2, 1024),
            1,
        );
        assert_eq!(
            auto.summary(Some(&PhpSettings {
                memory_limit: "-1".to_owned(),
                ini_file: Some("/etc/php/8.5/cli/php.ini".to_owned()),
                opcache: OpcacheState::On,
            })),
            "4 workers (workers = \"auto\", from 2 CPUs and a 1024 MiB memory limit); \
             memory_limit per worker -1 (from /etc/php/8.5/cli/php.ini); OPcache on (PHP's own settings)"
        );
        assert_eq!(auto.warnings(Some(&php)), Vec::<String>::new());
    }

    #[test]
    fn a_pool_that_cannot_fit_is_reported() {
        let sizing = PoolSizing::new(
            Some(WorkersSetting::Count(16)),
            None,
            None,
            &Overrides::default(),
            limits(1, 256),
            1,
        );
        assert_eq!(sizing.warnings(None), Vec::<String>::new());
        let warnings = sizing.warnings(Some(&PhpSettings {
            memory_limit: "128M".to_owned(),
            ini_file: None,
            opcache: OpcacheState::On,
        }));
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .contains("16 x memory_limit 128 MiB is 2048 MiB, with a 256 MiB memory limit"),
            "{warnings:?}"
        );
    }

    #[test]
    fn the_probe_answer_is_three_lines() {
        assert_eq!(
            parse_probe("128M\n\non\n"),
            Some(PhpSettings {
                memory_limit: "128M".to_owned(),
                ini_file: None,
                opcache: OpcacheState::On,
            })
        );
        assert_eq!(
            parse_probe("-1\n/etc/php.ini\noff\n")
                .unwrap()
                .ini_file
                .as_deref(),
            Some("/etc/php.ini")
        );
        assert_eq!(parse_probe(""), None);
        assert_eq!(parse_probe("PHP Warning: something\n128M\n"), None);
    }

    #[test]
    fn opcache_comes_from_the_environment_then_the_file_then_php() {
        for (text, setting) in [
            ("on", OpcacheSetting::On),
            ("JIT", OpcacheSetting::Jit),
            (" off ", OpcacheSetting::Off),
        ] {
            assert_eq!(OpcacheSetting::parse(text), Ok(setting));
        }
        assert!(OpcacheSetting::parse("1").is_err());
        assert!(
            OpcacheSetting::Jit
                .php_settings()
                .contains(&"opcache.jit=tracing")
        );

        let environment = Overrides::read(|name| (name == OPCACHE_ENV).then(|| "jit".into()));
        let environment = environment.unwrap();
        let error = Overrides::read(|name| (name == OPCACHE_ENV).then(|| "yes".into()));
        assert!(error.unwrap_err().contains(OPCACHE_ENV));
        let pool = |file, overrides: &Overrides| {
            PoolSizing::new(
                Some(WorkersSetting::Count(2)),
                None,
                file,
                overrides,
                limits(2, 1024),
                1,
            )
        };
        let from = |pool: &PoolSizing| (pool.opcache, pool.opcache_origin);
        let file = Some(OpcacheSetting::On);
        assert_eq!(
            from(&pool(file, &environment)),
            (Some(OpcacheSetting::Jit), Origin::Environment)
        );
        let none = Overrides::default();
        assert_eq!(from(&pool(file, &none)), (file, Origin::File));
        assert_eq!(from(&pool(None, &none)), (None, Origin::Default));
    }

    #[test]
    fn a_pool_without_opcache_is_told_so_only_when_nothing_was_set() {
        let warnings = |file, opcache| {
            PoolSizing::new(
                Some(WorkersSetting::Count(2)),
                None,
                file,
                &Overrides::default(),
                limits(2, 1024),
                1,
            )
            .warnings(Some(&PhpSettings {
                memory_limit: "128M".to_owned(),
                ini_file: None,
                opcache,
            }))
        };
        let off = warnings(None, OpcacheState::Off);
        assert!(off.len() == 1 && off[0].contains(OPCACHE_ENV), "{off:?}");
        assert!(warnings(None, OpcacheState::On).is_empty());
        assert!(warnings(Some(OpcacheSetting::Off), OpcacheState::Off).is_empty());
        assert!(warnings(Some(OpcacheSetting::Jit), OpcacheState::Jit).is_empty());
        let no_jit = warnings(Some(OpcacheSetting::Jit), OpcacheState::On);
        assert!(no_jit.len() == 1 && no_jit[0].contains("JIT"), "{no_jit:?}");
        let missing = warnings(Some(OpcacheSetting::On), OpcacheState::Missing);
        assert!(missing.len() == 1 && missing[0].contains("extension"));
    }
}
