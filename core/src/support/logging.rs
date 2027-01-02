// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Tiny logging facade: forwards diagnostic lines to stderr and to an optional
//! host callback. The messenger UI does not require a log viewer, but keeping
//! one callback keeps debugging straightforward.

use std::io::Write;
use std::sync::Mutex;

static LOG_CALLBACK: Mutex<Option<Box<dyn Fn(String) + Send + Sync>>> = Mutex::new(None);

pub fn set_log_callback(callback: Box<dyn Fn(String) + Send + Sync>) {
    if let Ok(mut guard) = LOG_CALLBACK.lock() {
        *guard = Some(callback);
    }
}

fn emit(prefix: &str, arguments: std::fmt::Arguments<'_>) {
    let line = format!("{prefix}{arguments}");
    if let Ok(guard) = LOG_CALLBACK.lock()
        && let Some(callback) = guard.as_ref()
    {
        callback(line.clone());
    }
    let _ = writeln!(std::io::stderr(), "{line}");
}

pub fn stdout(arguments: std::fmt::Arguments<'_>) {
    emit("", arguments);
}

pub fn stderr(arguments: std::fmt::Arguments<'_>) {
    emit("", arguments);
}

#[macro_export]
macro_rules! log_output {
    ($($argument:tt)*) => {{
        $crate::support::logging::stdout(format_args!($($argument)*));
    }};
}

#[macro_export]
macro_rules! log_error {
    ($($argument:tt)*) => {{
        $crate::support::logging::stderr(format_args!($($argument)*));
    }};
}
