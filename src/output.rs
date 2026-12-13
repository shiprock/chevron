//! Checked output for finite commands. Long-lived subscriptions
//! handle each heartbeat and reconnect separately.
use std::io::{self, Write};

/// Write and explicitly flush even short prompts without a newline.
///
/// # Errors
/// Returns the first stdout write or flush error.
pub fn write(args: std::fmt::Arguments<'_>) -> io::Result<()> {
    stream(|out| out.write_fmt(args))
}

pub(crate) fn stream(f: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    f(&mut out)?;
    out.flush()
}

/// An early reader exit (e.g. piping to head) is normal.
#[must_use]
pub fn error_code(error: &io::Error) -> i32 {
    if error.kind() == io::ErrorKind::BrokenPipe {
        return 0;
    }
    let _ = writeln!(io::stderr().lock(), "chevron: writing stdout: {error}");
    2
}

/// Write a CLI response, returning the exit code on failure.
#[macro_export]
macro_rules! cli_print {
    ($($arg:tt)*) => {
        if let Err(error) = $crate::output::write(format_args!($($arg)*)) {
            return $crate::output::error_code(&error);
        }
    };
}
