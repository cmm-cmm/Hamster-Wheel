//! Operational output that cannot take the server down.
//!
//! `println!` and `eprintln!` panic when the write fails, and it does fail
//! once the reader of a piped stream is gone: Windows reports `The pipe is
//! being closed` (os error 232), Unix `EPIPE`. A supervisor or log shipper
//! that exits or closes its end first would then turn the next line into a
//! panic wherever it happens to be written. On the main task, including the
//! accept loop reporting a failed connection task, it ends the process with
//! exit code 101 before PHP workers are shut down. In a pool's lifecycle
//! supervisor it ends replacement, and the pool refuses every request once its
//! last worker is gone. In the certificate reload task it leaves Ctrl+Break
//! unhandled, and Windows ends a process on the next one. (A generation task
//! was already contained: its panic is reported as a failed generation.)
//!
//! The server reports; it never depends on anyone reading the report. A line
//! that cannot be written is dropped, as a line written with no reader at all
//! would be. Writes remain synchronous and unbuffered beyond the standard
//! line buffer, exactly as before, so ordering and blocking behavior toward a
//! slow reader are unchanged.
//!
//! The lines themselves are written by `src/oplog.rs`, through the
//! `log_error!`, `log_warn!`, `log_info!` and `log_debug!` macros below.
//! This crate's own unit tests write through the standard macros instead,
//! because only they reach libtest's per-test output capture. The
//! process-level regressions in `tests/` run the real binary.

/// Records one lifecycle event in the configured log, if there is one.
///
/// This is deliberately separate from `log_info!`/`log_warn!`/`log_error!`:
/// the human line says what happened for someone watching a console, and the
/// record says it in a shape a log shipper can group and alert on. Both are
/// written at the same place so they cannot disagree, and neither blocks: the
/// record goes to the same bounded queue every access record goes to.
macro_rules! lifecycle {
    ($event:expr $(, $key:literal = $value:expr)* $(,)?) => {
        $crate::access_log::lifecycle_record(
            $event,
            ::std::vec![$(($key, ::std::convert::Into::into($value))),*],
        )
    };
}

/// Writes one operational line at a level (`src/oplog.rs`). The arguments
/// are formatted only when the level is enabled.
macro_rules! oplog_at {
    ($level:expr, $($arg:tt)*) => {{
        let level = $level;
        if $crate::oplog::enabled(level) {
            $crate::oplog::write(level, ::std::format_args!($($arg)*));
        }
    }};
}

/// An unrecovered failure.
macro_rules! log_error {
    ($($arg:tt)*) => { oplog_at!($crate::oplog::Level::Error, $($arg)*) };
}

/// A handled failure.
macro_rules! log_warn {
    ($($arg:tt)*) => { oplog_at!($crate::oplog::Level::Warn, $($arg)*) };
}

/// What the server did.
macro_rules! log_info {
    ($($arg:tt)*) => { oplog_at!($crate::oplog::Level::Info, $($arg)*) };
}

/// Per-connection detail that is normal on a public listener.
macro_rules! log_debug {
    ($($arg:tt)*) => { oplog_at!($crate::oplog::Level::Debug, $($arg)*) };
}
