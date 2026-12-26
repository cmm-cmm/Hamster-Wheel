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

use std::{collections::BTreeMap, fmt, process::Stdio, sync::Arc, time::Duration};

use serde::{Deserialize, Deserializer, de};

use tokio::task::JoinSet;

use crate::{
    config::RuntimeConfig,
    host_limits::{HostLimits, MemoryLimit},
    php_opcache::{self, Opcache, OpcacheSetting},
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
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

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
    replaced_opcache: Option<OpcacheSetting>,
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
            replaced_opcache: file_opcache
                .filter(|_| opcache_origin == Origin::Environment)
                .filter(|file| Some(*file) != opcache),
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
        format!(
            "{} worker{} ({workers}); memory_limit per worker {memory}",
            self.workers,
            if self.workers == 1 { "" } else { "s" }
        )
    }

    /// Where `opcache` came from, for the log.
    pub fn opcache_source(&self) -> String {
        php_opcache::describe_setting(self.opcache, self.opcache_origin, self.replaced_opcache)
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

/// What PHP reports about itself when it is started as a pool starts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhpSettings {
    pub memory_limit: String,
    /// The file that sets it, or `None` when none does.
    pub ini_file: Option<String>,
    /// `None` when PHP stopped before it came to that.
    pub opcache: Option<Opcache>,
}

/// Starts every line of the probe's answer. PHP can write its own messages to
/// the same output before it, such as an extension it cannot load.
const PROBE_LINE: &str = "hamster-probe ";

/// Prints one `name=value` line per fact. A setting's file is the last of
/// PHP's files that sets it: later files win.
const PROBE: &str = r#"
$say = function ($name, $value) { echo "\nhamster-probe $name=$value\n"; };
$from = [];
$files = explode(',', (string) php_ini_loaded_file() . ',' . (string) php_ini_scanned_files());
foreach (array_filter(array_map('trim', $files)) as $file) {
    $settings = @parse_ini_file($file, false, INI_SCANNER_RAW);
    foreach (is_array($settings) ? $settings : [] as $name => $value) {
        $from[$name] = $file;
    }
}
$say('memory_limit', ini_get('memory_limit'));
$say('memory_limit.file', $from['memory_limit'] ?? '');
"#;

/// Asks each pool's PHP about its settings, by the pool's label. Each pool on
/// its own, since `php.env` can name another `php.ini`.
///
/// Only for the report at start and in `--validate`, so a PHP that cannot
/// answer, or not in time, costs nothing but the detail.
pub async fn ask_php(config: &RuntimeConfig) -> BTreeMap<String, PhpSettings> {
    let mut probes = JoinSet::new();
    for pool in config.php_workers() {
        let pool = Arc::clone(pool);
        probes.spawn(async move {
            // The workers may not be started yet, or never, as in `--validate`.
            pool.check_jit().await;
            let mut answer = probe(pool.php_command()).await;
            for _ in 0..crate::php_worker::ACCESS_VIOLATION_RESTARTS {
                if !matches!(answer, Err(ProbeError::SharedMemory)) {
                    break;
                }
                tokio::time::sleep(crate::php_worker::ACCESS_VIOLATION_PAUSE).await;
                answer = probe(pool.php_command()).await;
            }
            (pool.label().to_owned(), answer.ok())
        });
    }
    let mut settings = BTreeMap::new();
    while let Some(answer) = probes.join_next().await {
        if let Ok((label, Some(answer))) = answer {
            settings.insert(label, answer);
        }
    }
    settings
}

enum ProbeError {
    /// Windows only: PHP ended on the OPcache memory it shares with this
    /// user's other PHP processes, as a worker can (`PhpWorkerPool::start`).
    SharedMemory,
    NoAnswer,
}

async fn probe(mut command: tokio::process::Command) -> Result<PhpSettings, ProbeError> {
    command
        // The application's preload script is not run a second time for this.
        .args(["-d", "opcache.preload=", "-r"])
        .arg([PROBE, php_opcache::PROBE].concat())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::php_worker::CREATE_NO_WINDOW);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| ProbeError::NoAnswer)?
        .map_err(|_| ProbeError::NoAnswer)?;
    if cfg!(windows) && output.status.code() == Some(0xc000_0005_u32.cast_signed()) {
        return Err(ProbeError::SharedMemory);
    }
    parse_probe(&String::from_utf8_lossy(&output.stdout)).ok_or(ProbeError::NoAnswer)
}

fn parse_probe(answer: &str) -> Option<PhpSettings> {
    let answer: BTreeMap<_, _> = answer
        .lines()
        .filter_map(|line| line.strip_prefix(PROBE_LINE)?.trim_end().split_once('='))
        .collect();
    let memory_limit = *answer.get("memory_limit")?;
    if memory_limit != "-1" && php_bytes(memory_limit).is_none() {
        return None;
    }
    Some(PhpSettings {
        memory_limit: memory_limit.to_owned(),
        ini_file: answer
            .get("memory_limit.file")
            .filter(|file| !file.is_empty())
            .map(|file| (*file).to_owned()),
        opcache: Opcache::read(&answer),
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
             memory_limit per worker 192M (from HAMSTER_PHP_MEMORY_LIMIT, replacing 256M in the file)"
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
    fn opcache_comes_from_the_environment_then_the_file_then_php() {
        let environment = overrides(&[(OPCACHE_ENV, "Jit")]).unwrap();
        let none = Overrides::default();
        let source = |file, overrides: &Overrides| {
            let sizing = PoolSizing::new(None, None, file, overrides, limits(2, 1024), 1);
            (sizing.opcache, sizing.opcache_source())
        };
        let on = Some(OpcacheSetting::On);
        assert_eq!(
            source(on, &environment),
            (
                Some(OpcacheSetting::Jit),
                "from HAMSTER_PHP_OPCACHE=jit, replacing on in the file".to_owned()
            )
        );
        assert_eq!(source(on, &none).0, on);
        assert_eq!(source(None, &none), (None, "PHP's own settings".to_owned()));
        assert_eq!(overrides(&[(OPCACHE_ENV, "")]).unwrap(), none);
        let error = overrides(&[(OPCACHE_ENV, "yes")]).unwrap_err();
        assert_eq!(
            error,
            "environment variable HAMSTER_PHP_OPCACHE must be \"on\", \"jit\" or \"off\", not \"yes\""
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
            opcache: None,
        };
        assert_eq!(
            sizing.summary(Some(&php)),
            "1 worker (the default; not set); memory_limit per worker 128M (PHP's own default; no php.ini sets it)"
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
                opcache: None,
            })),
            "4 workers (workers = \"auto\", from 2 CPUs and a 1024 MiB memory limit); \
             memory_limit per worker -1 (from /etc/php/8.5/cli/php.ini)"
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
            opcache: None,
        }));
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .contains("16 x memory_limit 128 MiB is 2048 MiB, with a 256 MiB memory limit"),
            "{warnings:?}"
        );
    }

    #[test]
    fn the_probe_answer_is_read_past_what_else_php_prints() {
        let answer = |lines: &str| parse_probe(lines);
        assert_eq!(
            answer("\nhamster-probe memory_limit=128M\n\nhamster-probe memory_limit.file=\n"),
            Some(PhpSettings {
                memory_limit: "128M".to_owned(),
                ini_file: None,
                opcache: None,
            })
        );
        // display_startup_errors writes to standard output on the command line.
        let settings = answer(
            "PHP Warning:  PHP Startup: Unable to load dynamic library 'nope'\r\n\
             hamster-probe memory_limit=-1\r\n\
             hamster-probe memory_limit.file=/etc/a=b/php.ini\r\n\
             hamster-probe php=8.3.6\r\nhamster-probe php_id=80306\r\n\
             hamster-probe opcache=0\r\n",
        )
        .unwrap();
        assert_eq!(settings.memory_limit, "-1");
        assert_eq!(settings.ini_file.as_deref(), Some("/etc/a=b/php.ini"));
        assert_eq!(
            settings.opcache.unwrap().fields(),
            "php=8.3.6 opcache=missing jit=off"
        );
        assert_eq!(answer(""), None);
        assert_eq!(answer("PHP Warning: something\n128M\n"), None);
        assert_eq!(answer("hamster-probe memory_limit=lots\n"), None);
    }
}
