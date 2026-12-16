//! Lightweight always-on diagnostic trace.
//!
//! OpenDeck does not reliably capture this plugin's stdout/stderr (the
//! plugin log file stays empty), so runtime diagnostics are written to a
//! dedicated file: `%TEMP%\rs-ulanzi-d200-trace.log` (truncated on start).
//! Every HID report, forwarded key event, action trigger and outgoing
//! small-window frame is timestamped there, which makes "who sent what,
//! when" questions answerable without attaching a debugger.

use std::fmt::Arguments;
use std::fs::File;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

/// `None` means the last open attempt failed; [`logf`] retries opening the file
/// (in append mode) so a transient failure at startup does not disable tracing
/// for the rest of the process.
static LOG: OnceLock<Mutex<Option<File>>> = OnceLock::new();

fn trace_path() -> std::path::PathBuf {
    std::env::temp_dir().join("rs-ulanzi-d200-trace.log")
}

fn open_trace(truncate: bool) -> Option<File> {
    let path = trace_path();
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).append(!truncate);
    if truncate {
        options.truncate(true);
    }
    match options.open(&path) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("trace: cannot open {}: {}", path.display(), e);
            None
        }
    }
}

fn log_mutex() -> &'static Mutex<Option<File>> {
    LOG.get_or_init(|| Mutex::new(None))
}

/// Open (and truncate) the trace file. Called once at startup.
pub fn init() {
    let mut guard = log_mutex().lock().unwrap_or_else(|e| e.into_inner());
    *guard = open_trace(true);
}

/// Append one timestamped line. Retries a previously failed open in append
/// mode; a no-op if the file is still unavailable.
pub fn logf(args: Arguments<'_>) {
    let mut guard = log_mutex().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = open_trace(false);
    }
    let Some(file) = guard.as_mut() else { return };
    let ts = chrono::Local::now().format("%H:%M:%S%.3f");
    let _ = writeln!(file, "[{}] {}", ts, args);
    let _ = file.flush();
}
