use std::{collections::BTreeMap, error::Error, io::Write, process::ExitCode};

use hamster_wheel::{config, control, php_sizing, server, validate};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Not `eprintln!`: with stderr closed it would panic and replace
            // this exit code with 101. See `src/output.rs`.
            let _ = writeln!(std::io::stderr().lock(), "hamster-wheel: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    match config::parse_invocation(std::env::args_os().skip(1))? {
        config::Invocation::Serve(selection) => {
            // The configuration decides the thread count, so it is compiled
            // inside a single-threaded runtime first and served by the one
            // built for it.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async { config::load(selection) })?;
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(runtime.runtime_threads())
                .enable_all()
                .build()?
                .block_on(server::run(runtime))?;
            Ok(())
        }
        config::Invocation::Control { selection, command } => {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(control(selection, command))
        }
        config::Invocation::Validate(selection) => validate(selection),
        config::Invocation::Version => print_line(&format!(
            "hamster-wheel {} ({})",
            config::VERSION,
            config::BUILD_STAMP
        )),
        config::Invocation::Help => print_line(config::HELP),
    }
}

/// Compiles a configuration and reports what it would serve, without
/// starting a listener, a worker or a log file.
///
/// The report goes to stdout so it can be piped; a configuration error goes to
/// stderr through `main` with exit code 1, which is what a deployment script
/// checks.
fn validate(selection: config::ConfigSelection) -> Result<(), Box<dyn Error>> {
    let runtime = config::load(selection)?;
    let php = if runtime.php_workers().is_empty() {
        BTreeMap::new()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(php_sizing::ask_php(&runtime))
    };
    let report = validate::report(&runtime, &php);
    // Not `println!`: a closed stdout must not turn a successful validation
    // into a panic and exit code 101. See `src/output.rs`.
    let _ = write!(std::io::stdout().lock(), "{report}");
    Ok(())
}

/// Sends one command to a running server's control endpoint and prints its
/// answer verbatim, so an operator sees exactly what the server reported.
async fn control(
    selection: config::ConfigSelection,
    command: control::Command,
) -> Result<(), Box<dyn Error>> {
    let Some(name) = config::control_endpoint(&selection)? else {
        return Err("this configuration has no [server.control] endpoint".into());
    };
    #[cfg(windows)]
    {
        let response = control::request(&name, command).await?;
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(response.as_bytes());
        let _ = stdout.flush();
        if response.starts_with("ERR ") {
            return Err(format!("control command {} was refused", command.name()).into());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (&name, command);
        Err("the control endpoint is a Windows named pipe".into())
    }
}

/// Prints `--version` or `--help` output. A reader that stops early, as
/// `| head` does, is not an error.
fn print_line(text: &str) -> Result<(), Box<dyn Error>> {
    match writeln!(std::io::stdout().lock(), "{text}") {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}
