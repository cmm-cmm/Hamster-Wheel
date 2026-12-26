//! What the server and `--validate` say about OPcache and JIT, through the
//! shipped binary and a real PHP.

mod support;

use support::PHP_RELATIVE_PATH;

use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

/// A pool whose PHP reads only the settings given here: `PHPRC` names the
/// directory of its `php.ini`, and `PHP_INI_SCAN_DIR` an empty one, so the
/// distribution's own files (which load OPcache before PHP 8.5) are left out.
struct Pool {
    directory: PathBuf,
    /// `HAMSTER_PHP_OPCACHE` for the server.
    variable: Option<&'static str>,
}

impl Pool {
    fn new(tag: &str, settings: &str, pool: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = root
            .join("target/php-opcache-tests")
            .join(format!("{tag}-{}-{stamp}", std::process::id()));
        let scanned = directory.join("conf.d");
        fs::create_dir_all(&scanned).unwrap();
        fs::write(directory.join("php.ini"), settings).unwrap();
        fs::write(
            directory.join("hamster.toml"),
            format!(
                "[server]\nlisten = \"127.0.0.1:0\"\n\n[[hosts]]\nname = \"localhost\"\n\n\
                 [[hosts.locations]]\npath = \"/\"\nhandler = \"php_worker\"\n\n\
                 [hosts.locations.php]\nexecutable = '{}'\nscript = '{}'\nworkers = 2\nstartup_timeout = 30\n{pool}\n\
                 [hosts.locations.php.env]\nPHPRC = '{}'\nPHP_INI_SCAN_DIR = '{}'\n",
                root.join(PHP_RELATIVE_PATH).display(),
                root.join("fixtures/php-worker/worker.php").display(),
                directory.display(),
                scanned.display(),
            ),
        )
        .unwrap();
        Self {
            directory,
            variable: None,
        }
    }

    fn server(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hamster-wheel"));
        command
            .arg("--config")
            .arg(self.directory.join("hamster.toml"))
            .env_remove("HAMSTER_PHP_OPCACHE");
        if let Some(value) = self.variable {
            command.env("HAMSTER_PHP_OPCACHE", value);
        }
        command
    }

    /// The lines of `--validate` on OPcache and what it warns about.
    fn validate(&self) -> (String, Vec<String>) {
        let output = self.server().arg("--validate").output().unwrap();
        let report = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "a warning is no error: {report}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "");
        let state = report
            .lines()
            .find_map(|line| line.strip_prefix("php_opcache=localhost/ "))
            .unwrap_or_else(|| panic!("no OPcache line: {report}"))
            .to_owned();
        let warnings = report
            .lines()
            .filter_map(|line| line.strip_prefix("warning=localhost/ "))
            .filter(|warning| warning.contains("OPcache"))
            .map(str::to_owned)
            .collect();
        (state, warnings)
    }

    /// Starts the server and returns what it logs up to its listener.
    fn start(&self) -> Vec<String> {
        let log = self.directory.join("stderr.log");
        let mut child = self
            .server()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut lines = Vec::new();
        let mut listening = false;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            listening = line.starts_with("Hamster Wheel listening on ");
            lines.push(line);
            if listening {
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let errors = fs::read_to_string(&log).unwrap();
        assert!(listening, "the server did not start: {lines:?} {errors}");
        lines.extend(errors.lines().map(str::to_owned));
        lines
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}

/// The setting that loads the extension. From PHP 8.5 it is part of PHP.
fn load() -> &'static str {
    if version() >= 80_500 {
        ""
    } else {
        "zend_extension=opcache\n"
    }
}

fn version() -> u32 {
    let php = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(PHP_RELATIVE_PATH);
    let output = Command::new(php)
        .args(["-r", "echo PHP_VERSION_ID;"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap()
}

#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn a_php_without_opcache_is_warned_about_and_still_serves() {
    let pool = Pool::new("off", load(), "");
    let (state, warnings) = pool.validate();
    assert!(state.ends_with(" opcache=off jit=off"), "{state}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("opcache.enable_cli is 0, PHP's default for the command line"),
        "{warnings:?}"
    );
    let log = pool.start();
    let said = |text: &str| log.iter().filter(|line| line.contains(text)).count();
    assert_eq!(
        said("OPcache off, JIT off; PHP's own settings"),
        1,
        "{log:?}"
    );
    assert_eq!(said("runs without OPcache"), 1, "{log:?}");
}

#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn a_php_ini_that_turns_opcache_off_is_named() {
    let pool = Pool::new("file", &format!("{}opcache.enable_cli=0\n", load()), "");
    let (_, warnings) = pool.validate();
    assert!(
        warnings[0].contains("opcache.enable_cli is 0 in "),
        "{warnings:?}"
    );
    assert!(warnings[0].contains("php.ini"), "{warnings:?}");
}

#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn a_php_with_opcache_is_not_warned_about() {
    let on = format!("{}opcache.enable_cli=1\nopcache.jit=disable\n", load());
    let pool = Pool::new("on", &on, "");
    let (state, warnings) = pool.validate();
    assert!(state.ends_with(" opcache=on jit=off"), "{state}");
    assert_eq!(warnings, Vec::<String>::new());
    let log = pool.start();
    let said = |text: &str| log.iter().filter(|line| line.contains(text)).count();
    assert_eq!(
        said("OPcache on, JIT off (opcache.jit=disable)"),
        1,
        "{log:?}"
    );
    assert_eq!(said("runs without OPcache"), 0, "{log:?}");
}

/// On Windows all of a user's PHP processes share one cache, so there the
/// answer also depends on whether this PHP has the fix for CVE-2026-150691.
#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn jit_is_reported_as_it_runs() {
    let on = format!(
        "{}opcache.enable_cli=1\nopcache.jit=tracing\nopcache.jit_buffer_size=16M\n",
        load()
    );
    let (state, warnings) = Pool::new("jit", &on, "").validate();
    assert!(state.ends_with(" opcache=on jit=tracing"), "{state}");
    if cfg!(not(windows)) {
        assert_eq!(warnings, Vec::<String>::new());
    }
}

#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn the_variable_wins_over_the_file_and_the_file_over_php_ini() {
    let mut pool = Pool::new("variable", load(), "opcache = \"on\"");
    let (state, warnings) = pool.validate();
    assert!(
        state.starts_with("opcache_setting=on opcache_from=file "),
        "{state}"
    );
    assert!(state.ends_with(" opcache=on jit=off"), "{state}");
    assert_eq!(warnings, Vec::<String>::new());

    pool.variable = Some("off");
    let (state, warnings) = pool.validate();
    assert!(
        state.starts_with("opcache_setting=off opcache_from=environment "),
        "{state}"
    );
    assert!(state.ends_with(" opcache=off jit=off"), "{state}");
    assert_eq!(warnings, Vec::<String>::new(), "it was asked for");
    let log = pool.start();
    assert!(
        log.iter().any(|line| line.ends_with(
            "OPcache off, JIT off; from HAMSTER_PHP_OPCACHE=off, replacing on in the file"
        )),
        "{log:?}"
    );

    pool.variable = Some("yes");
    let output = pool.server().arg("--validate").output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        error.contains("HAMSTER_PHP_OPCACHE must be \"on\", \"jit\" or \"off\""),
        "{error}"
    );
}

/// On Windows workers that started at the same moment could find OPcache's
/// shared memory half set up, and one of them ended with 0xc0000005. Now each
/// has its own. When a `php.ini` turns OPcache on they still share it, and one
/// that ended that way is started again.
#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn a_pool_with_the_jit_starts_every_time() {
    let ini = format!(
        "{}opcache.enable_cli=1\nopcache.jit=tracing\nopcache.jit_buffer_size=16M\n",
        load()
    );
    for round in 0..if cfg!(windows) { 50 } else { 4 } {
        let pool = if round % 2 == 0 {
            Pool::new("jit-start", load(), "opcache = \"jit\"")
        } else {
            Pool::new("jit-ini-start", &ini, "")
        };
        let file = pool.directory.join("hamster.toml");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("workers = 2", "workers = 8")).unwrap();
        let log = pool.start();
        assert!(
            log.iter().any(|line| line.contains("OPcache on")),
            "round {round}: {log:?}"
        );
    }
}

#[test]
#[ignore = "requires repository php/8.5/php.exe"]
fn a_php_without_the_extension_is_told_apart() {
    if version() >= 80_500 {
        // OPcache cannot be left out of PHP 8.5.
        return;
    }
    let pool = Pool::new("missing", "opcache.enable_cli=1\n", "");
    let (state, warnings) = pool.validate();
    assert!(state.ends_with(" opcache=missing jit=off"), "{state}");
    assert!(
        warnings[0].contains("does not load the extension"),
        "{warnings:?}"
    );
    assert!(!pool.start().is_empty());
}
