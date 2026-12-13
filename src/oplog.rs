//! The operational log: what the server says about itself, with a level.
//!
//! Every line the server writes about its own operation (listeners bound, a
//! worker that died, a reload refused, a backend that stopped answering)
//! goes through one of the `log_error!`, `log_warn!`, `log_info!` and
//! `log_debug!` macros. Requests are the access log's business
//! (`src/access_log.rs`); this is everything else.
//!
//! Without `[server.log]` the output is what it has always been: info lines
//! on stdout and everything else on stderr, with no prefix, because a
//! supervisor such as systemd or a container runtime already stamps each
//! line. With the section, an operator chooses a level, a format (`text`
//! with a UTC timestamp and the level, or `json`, one object per line) and a
//! destination (stderr, or a file with size-based rotation).
//!
//! Writes stay synchronous, as before: these lines are rare, and a line that
//! cannot be written is dropped rather than failing the code that wrote it
//! (see `src/output.rs`). The level is read with one relaxed atomic load, so
//! a filtered-out debug line costs no formatting.

use std::{
    fmt::{self, Write as _},
    fs::File,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU8, Ordering},
    },
};

/// How severe a line is. Lower is more severe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    /// Something failed and was not recovered: a request path broken by an
    /// internal fault, a reload refused, a pool with no live worker.
    Error = 1,
    /// Something went wrong and was handled: a worker replaced, a backend
    /// error answered with 502, a rotation that failed and kept writing.
    Warn = 2,
    /// What the server did: listeners bound, workers ready, reloads applied.
    Info = 3,
    /// Per-connection detail that is normal on a public listener.
    Debug = 4,
}

impl Level {
    /// The name used in the configuration and in each line.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// Parses a configured level name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "error" => Some(Self::Error),
            "warn" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }
}

/// How a line is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `2026-12-13T04:40:01.123Z WARN  message`.
    Text,
    /// `{"ts":"2026-12-13T04:40:01.123Z","level":"warn","msg":"message"}`.
    Json,
}

impl Format {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "text" => Some(Self::Text),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// `[server.log]`, validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    level: Level,
    format: Format,
    path: Option<PathBuf>,
    rotate_bytes: Option<u64>,
    keep: usize,
}

impl Settings {
    pub(crate) fn new(
        level: Level,
        format: Format,
        path: Option<PathBuf>,
        rotate_bytes: Option<u64>,
        keep: usize,
    ) -> Self {
        Self {
            level,
            format,
            path,
            rotate_bytes,
            keep,
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn rotate_bytes(&self) -> Option<u64> {
        self.rotate_bytes
    }

    pub fn keep(&self) -> usize {
        self.keep
    }

    /// What a reload may not change: everything but the level, because the
    /// destination is an open file and the format is what a log shipper was
    /// set up to parse.
    pub(crate) fn fingerprint(&self) -> String {
        format!(
            "{}|{:?}|{:?}|{}",
            self.format.name(),
            self.path,
            self.rotate_bytes,
            self.keep
        )
    }

    /// One line for startup and `--validate`.
    pub fn description(&self) -> String {
        let target = match &self.path {
            None => "stderr".to_owned(),
            Some(path) => path.display().to_string(),
        };
        let rotation = match self.rotate_bytes {
            None => "no rotation".to_owned(),
            Some(bytes) => format!("rotation {bytes} bytes, {} kept", self.keep),
        };
        format!(
            "level {}, format {}, to {target} ({rotation})",
            self.level.name(),
            self.format.name()
        )
    }
}

/// Where configured lines go.
enum Destination {
    Stderr,
    File(FileTarget),
}

struct FileTarget {
    file: File,
    path: PathBuf,
    written: u64,
    rotate_bytes: Option<u64>,
    keep: usize,
    reported_failure: bool,
}

impl FileTarget {
    fn open(path: PathBuf, rotate_bytes: Option<u64>, keep: usize) -> io::Result<Self> {
        let file = crate::access_log::open_log_file(&path)?;
        let written = file.metadata().map(|data| data.len()).unwrap_or(0);
        Ok(Self {
            file,
            path,
            written,
            rotate_bytes,
            keep,
            reported_failure: false,
        })
    }

    fn write_line(&mut self, line: &[u8]) {
        if let Some(limit) = self.rotate_bytes
            && self.written > 0
            && self.written + line.len() as u64 > limit
        {
            self.rotate();
        }
        if self.file.write_all(line).is_ok() {
            self.written += line.len() as u64;
        }
    }

    /// Rotates as the access log does; a failure keeps the open file and is
    /// reported once, on stderr, since this log is the thing that failed.
    fn rotate(&mut self) {
        let result = crate::access_log::shift_archives(&self.path, self.keep)
            .and_then(|()| Self::open(self.path.clone(), self.rotate_bytes, self.keep));
        match result {
            Ok(fresh) => {
                self.file = fresh.file;
                self.written = fresh.written;
                self.reported_failure = false;
            }
            Err(error) => {
                if !self.reported_failure {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "log rotation failed, still writing to {}: {error}",
                        self.path.display()
                    );
                    self.reported_failure = true;
                }
                self.written = 0;
            }
        }
    }
}

struct Configured {
    format: Format,
    destination: Mutex<Destination>,
}

/// The most verbose level written. Before configuration, and without
/// `[server.log]`, every line is written, as it always was.
static LEVEL: AtomicU8 = AtomicU8::new(Level::Debug as u8);
static CONFIGURED: OnceLock<Configured> = OnceLock::new();

/// Whether a line at `level` would be written. One relaxed load.
#[inline]
pub fn enabled(level: Level) -> bool {
    level as u8 <= LEVEL.load(Ordering::Relaxed)
}

/// Applies `[server.log]` once, at startup, before anything is served.
///
/// The file is opened here so that a path the service user cannot write is a
/// startup failure, not a silent gap. Calling it again (a second server in a
/// test process) only changes the level.
pub fn install(settings: &Settings) -> io::Result<()> {
    LEVEL.store(settings.level as u8, Ordering::Relaxed);
    if CONFIGURED.get().is_some() {
        return Ok(());
    }
    let destination = match &settings.path {
        None => Destination::Stderr,
        Some(path) => Destination::File(FileTarget::open(
            path.clone(),
            settings.rotate_bytes,
            settings.keep,
        )?),
    };
    let _ = CONFIGURED.set(Configured {
        format: settings.format,
        destination: Mutex::new(destination),
    });
    Ok(())
}

/// Changes the level, as a configuration reload does.
pub fn set_level(level: Level) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Writes one line. Use the macros, which skip the formatting when the level
/// is filtered out.
pub fn write(level: Level, message: fmt::Arguments<'_>) {
    let Some(configured) = CONFIGURED.get() else {
        write_plain(level, message);
        return;
    };
    let line = render(
        configured.format,
        level,
        crate::access_log::unix_millis(),
        message,
    );
    let mut destination = configured
        .destination
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match &mut *destination {
        Destination::Stderr => {
            let _ = io::stderr().lock().write_all(line.as_bytes());
        }
        Destination::File(file) => file.write_line(line.as_bytes()),
    }
}

/// The unconfigured output: info on stdout, the rest on stderr, no prefix.
fn write_plain(level: Level, message: fmt::Arguments<'_>) {
    let message = plain(message);
    if level == Level::Info {
        #[cfg(not(test))]
        {
            let _ = writeln!(io::stdout().lock(), "{message}");
        }
        #[cfg(test)]
        println!("{message}");
    } else {
        #[cfg(not(test))]
        {
            let _ = writeln!(io::stderr().lock(), "{message}");
        }
        #[cfg(test)]
        eprintln!("{message}");
    }
}

/// Writes `text` with each control character other than a tab as `\xNN`
/// (`\u{NNNN}` past U+00FF never occurs: every control is below U+00A0).
/// Line breaks become `\n` when `one_line`, and are kept otherwise.
fn escape_controls(text: &str, one_line: bool, out: &mut String) {
    for c in text.chars() {
        match c {
            '\t' => out.push(c),
            '\n' | '\r' if one_line => out.push_str("\\n"),
            '\n' | '\r' => out.push(c),
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
}

/// `message` with its control characters escaped, line breaks kept: the
/// unconfigured output has always passed multi-line messages through.
fn plain(message: fmt::Arguments<'_>) -> String {
    let text = message.to_string();
    if !text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return text;
    }
    let mut out = String::with_capacity(text.len() + 8);
    escape_controls(&text, false, &mut out);
    out
}

/// One finished line, newline included.
fn render(format: Format, level: Level, at_ms: u64, message: fmt::Arguments<'_>) -> String {
    let mut line = String::with_capacity(96);
    match format {
        Format::Text => {
            push_timestamp(at_ms, &mut line);
            let _ = write!(line, " {:<5} ", level.name().to_ascii_uppercase());
            // One line per record: a message that carries a newline (a PHP
            // stack trace on a worker's stderr) stays one record.
            // Other control characters are written as `\xNN`: a PHP
            // script's stderr can carry a client's input, and a terminal
            // escape sequence in a log should not act on the terminal that
            // reads it.
            let start = line.len();
            let _ = write!(line, "{message}");
            if line[start..].chars().any(char::is_control) {
                let tail = line.split_off(start);
                escape_controls(&tail.replace("\r\n", "\n"), true, &mut line);
            }
        }
        Format::Json => {
            line.push_str(r#"{"ts":""#);
            push_timestamp(at_ms, &mut line);
            let _ = write!(line, r#"","level":"{}","msg":""#, level.name());
            crate::access_log::escape_json(&message.to_string(), &mut line);
            line.push_str(r#""}"#);
        }
    }
    line.push('\n');
    line
}

/// RFC 3339 UTC with milliseconds, from Unix epoch milliseconds.
fn push_timestamp(at_ms: u64, out: &mut String) {
    let seconds = at_ms / 1_000;
    let millis = at_ms % 1_000;
    let days = (seconds / 86_400) as i64;
    let in_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        in_day / 3_600,
        in_day % 3_600 / 60,
        in_day % 60
    );
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(format: Format, level: Level, message: &str) -> String {
        render(format, level, 1_797_136_801_123, format_args!("{message}"))
    }

    #[test]
    fn timestamps_are_utc_rfc3339_with_milliseconds() {
        let mut out = String::new();
        push_timestamp(0, &mut out);
        assert_eq!(out, "1970-01-01T00:00:00.000Z");
        out.clear();
        // 2026-12-13T04:40:01.123Z
        push_timestamp(1_797_136_801_123, &mut out);
        assert_eq!(out, "2026-12-13T04:40:01.123Z");
        out.clear();
        // A leap day.
        push_timestamp(1_709_164_800_000, &mut out);
        assert_eq!(out, "2024-02-29T00:00:00.000Z");
    }

    #[test]
    fn text_lines_carry_time_and_level_and_stay_one_line() {
        assert_eq!(
            line(Format::Text, Level::Warn, "worker replaced"),
            "2026-12-13T04:40:01.123Z WARN  worker replaced\n"
        );
        assert_eq!(
            line(Format::Text, Level::Error, "PHP Fatal\nStack trace:\r\n#0"),
            "2026-12-13T04:40:01.123Z ERROR PHP Fatal\\nStack trace:\\n#0\n"
        );
    }

    #[test]
    fn text_lines_cannot_carry_terminal_escapes() {
        assert_eq!(
            line(
                Format::Text,
                Level::Warn,
                "FastCGI stderr: \u{1b}[2J\u{1b}]0;owned\u{07}\tok\u{7f}\u{9b}"
            ),
            "2026-12-13T04:40:01.123Z WARN  FastCGI stderr: \\x1b[2J\\x1b]0;owned\\x07\tok\\x7f\\x9b\n"
        );
        assert_eq!(
            plain(format_args!("a\nb\u{1b}[31m")),
            "a\nb\\x1b[31m",
            "the unconfigured output keeps its line breaks"
        );
        assert_eq!(plain(format_args!("plain text")), "plain text");
    }

    #[test]
    fn json_lines_cannot_be_forged_by_the_message() {
        assert_eq!(
            line(
                Format::Json,
                Level::Info,
                "say \"hi\"\n{\"level\":\"error\"}"
            ),
            "{\"ts\":\"2026-12-13T04:40:01.123Z\",\"level\":\"info\",\"msg\":\"say \\\"hi\\\"\\n{\\\"level\\\":\\\"error\\\"}\"}\n"
        );
    }

    #[test]
    fn levels_order_from_most_to_least_severe() {
        assert!(Level::Error < Level::Warn && Level::Warn < Level::Info);
        assert!(Level::Info < Level::Debug);
        for level in [Level::Error, Level::Warn, Level::Info, Level::Debug] {
            assert_eq!(Level::parse(level.name()), Some(level));
        }
        assert_eq!(Level::parse("trace"), None);
        assert_eq!(Format::parse("json"), Some(Format::Json));
        assert_eq!(Format::parse("logfmt"), None);
    }

    #[test]
    fn a_file_target_rotates_at_its_bound_and_keeps_archives() {
        let dir = std::env::temp_dir().join(format!("hamster-oplog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.log");
        let mut target = FileTarget::open(path.clone(), Some(100), 2).unwrap();
        for index in 0..10 {
            target.write_line(format!("line {index:02} {}\n", "x".repeat(30)).as_bytes());
        }
        let active = std::fs::read_to_string(&path).unwrap();
        assert!(active.len() <= 100, "{}", active.len());
        assert!(active.ends_with(&format!("line 09 {}\n", "x".repeat(30))));
        assert!(dir.join("server.log.1").exists());
        assert!(dir.join("server.log.2").exists());
        assert!(!dir.join("server.log.3").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
