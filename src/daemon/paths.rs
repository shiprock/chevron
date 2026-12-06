//! Filesystem locations the daemon uses for its socket, lockfile, pidfile,
//! and log file. Both the daemon and the client need these, so the lookups
//! live in one place and are derived from environment variables with
//! sensible cross-platform defaults.
//!
//! Two roots. The RUNTIME directory holds what only means something
//! while a daemon runs: socket, lock, pidfile. The STATE directory
//! holds what must outlive it: the command-history database, captured
//! output and the event spool. They are different places because the
//! runtime directory is purged by the system — macOS deletes regular
//! files in `/tmp` that went untouched for three days, systemd removes
//! `$XDG_RUNTIME_DIR` at the last logout — and history kept there was
//! silently reset every time.

use std::ffi::OsString;
use std::path::PathBuf;

const SOCKET_FILE: &str = "chevrond.sock";
const LOCK_FILE: &str = "chevrond.lock";
const OWNERSHIP_LOCK_FILE: &str = "runtime-ownership.lock";
const PID_FILE: &str = "chevrond.pid";
const LOG_FILE: &str = "chevrond.log";
pub const DB_FILE: &str = "commands.db";
pub const OUTPUTS_DIR: &str = "outputs";
pub const SPOOL_DIR: &str = "spool";

/// Directory holding the daemon's runtime files. Resolution order:
///   1. `CHEVRON_SOCKET_DIR` — for tests and explicit overrides.
///   2. `$XDG_RUNTIME_DIR/chevron/` — Linux convention when set.
///   3. `/tmp/chevrond-$UID/` — macOS default (no `XDG_RUNTIME_DIR`) and
///      Linux fallback.
#[must_use]
pub fn socket_dir() -> PathBuf {
    socket_dir_in(&|var| std::env::var_os(var))
}

/// Directory holding durable records (see the module docs). Resolution
/// order:
///   1. `CHEVRON_STATE_DIR` — explicit override.
///   2. `CHEVRON_SOCKET_DIR` — an explicit runtime override keeps one
///      self-contained tree, so tests and side-by-side instances that
///      isolate themselves with it never write into the real state.
///   3. `$XDG_STATE_HOME/chevron/`.
///   4. `$HOME/.local/state/chevron/`.
///   5. The runtime directory, when there is no home to hold it.
#[must_use]
pub fn state_dir() -> PathBuf {
    state_dir_in(&|var| std::env::var_os(var))
}

/// Environment lookup, injected so the resolution order is testable
/// without mutating the process environment under parallel tests.
type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn socket_dir_in(env: Env) -> PathBuf {
    if let Some(d) = absolute(env("CHEVRON_SOCKET_DIR")) {
        return d;
    }
    if let Some(mut p) = absolute(env("XDG_RUNTIME_DIR")) {
        p.push("chevron");
        return p;
    }
    PathBuf::from(format!("/tmp/chevrond-{}", current_uid()))
}

fn state_dir_in(env: Env) -> PathBuf {
    for var in ["CHEVRON_STATE_DIR", "CHEVRON_SOCKET_DIR"] {
        if let Some(d) = absolute(env(var)) {
            return d;
        }
    }
    if let Some(mut p) = absolute(env("XDG_STATE_HOME")) {
        p.push("chevron");
        return p;
    }
    if let Some(mut p) = absolute(env("HOME")) {
        p.extend([".local", "state", "chevron"]);
        return p;
    }
    socket_dir_in(env)
}

/// A directory named by an environment variable, when it is an absolute
/// path. The XDG spec says to ignore anything else — and an empty value
/// joined with a file name is a path relative to whatever directory the
/// shell happens to be in: each prompt then probed, locked and spooled
/// into its own working directory.
fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|p| p.is_absolute())
}

/// The command-history database.
#[must_use]
pub fn db_path() -> PathBuf {
    state_dir().join(DB_FILE)
}

/// Captured command output, one `<event id>.log` per command.
#[must_use]
pub fn outputs_dir() -> PathBuf {
    state_dir().join(OUTPUTS_DIR)
}

#[must_use]
pub fn socket_path() -> PathBuf {
    socket_dir().join(SOCKET_FILE)
}

#[must_use]
pub fn lock_path() -> PathBuf {
    socket_dir().join(LOCK_FILE)
}

/// Stable lock for socket and pidfile transitions across runtime cleanup.
pub(super) fn ownership_lock_path() -> PathBuf {
    state_dir().join(OWNERSHIP_LOCK_FILE)
}

/// Directory holding spooled lifecycle events awaiting a daemon (see
/// `daemon::spool`). Durable: an event queued while no daemon was
/// reachable has to survive until one is.
#[must_use]
pub fn spool_dir() -> PathBuf {
    state_dir().join(SPOOL_DIR)
}

#[must_use]
pub fn pid_path() -> PathBuf {
    socket_dir().join(PID_FILE)
}

/// Log file location. Resolution order:
///   1. `CHEVRON_LOG_DIR/chevrond.log`
///   2. `$XDG_STATE_HOME/chevron/chevrond.log`
///   3. `$HOME/.local/state/chevron/chevrond.log`
///   4. `./chevrond.log` (last-resort fallback)
#[must_use]
pub fn log_path() -> PathBuf {
    let mut dir = if let Some(d) = std::env::var_os("CHEVRON_LOG_DIR") {
        PathBuf::from(d)
    } else if let Some(d) = std::env::var_os("XDG_STATE_HOME") {
        let mut p = PathBuf::from(d);
        p.push("chevron");
        p
    } else if let Some(h) = std::env::var_os("HOME") {
        let mut p = PathBuf::from(h);
        p.push(".local");
        p.push("state");
        p.push("chevron");
        p
    } else {
        PathBuf::from(".")
    };
    dir.push(LOG_FILE);
    dir
}

fn current_uid() -> u32 {
    // SAFETY: getuid() is async-signal-safe and always succeeds.
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn socket_dir_honours_override() {
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", "/tmp/test-override") };
        assert_eq!(socket_dir(), PathBuf::from("/tmp/test-override"));
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn socket_dir_uses_xdg_runtime_dir_when_no_override() {
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000") };
        assert_eq!(socket_dir(), PathBuf::from("/run/user/1000/chevron"));
        unsafe { std::env::remove_var("XDG_RUNTIME_DIR") };
    }

    #[test]
    #[serial]
    fn socket_dir_falls_back_to_tmp_with_uid() {
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
        unsafe { std::env::remove_var("XDG_RUNTIME_DIR") };
        let d = socket_dir();
        assert!(
            d.to_string_lossy().starts_with("/tmp/chevrond-"),
            "got {d:?}"
        );
    }

    /// A lookup over exactly the given variables.
    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn empty_or_relative_directories_are_ignored() {
        // Joined with a file name, an empty value is a path relative to
        // the current directory: every prompt probed (and a spawned
        // daemon bound) `chevron/chevrond.sock` wherever the shell was,
        // and events spooled into `./spool`.
        for var in ["XDG_RUNTIME_DIR", "CHEVRON_SOCKET_DIR"] {
            for bad in ["", "run/user"] {
                let d = socket_dir_in(&env(&[(var, bad)]));
                assert!(
                    d.to_string_lossy().starts_with("/tmp/chevrond-"),
                    "{var}={bad:?} -> {d:?}"
                );
            }
        }
        for var in ["CHEVRON_STATE_DIR", "CHEVRON_SOCKET_DIR", "XDG_STATE_HOME"] {
            for bad in ["", "state"] {
                let d = state_dir_in(&env(&[(var, bad), ("HOME", "/home/u")]));
                assert_eq!(
                    d,
                    PathBuf::from("/home/u/.local/state/chevron"),
                    "{var}={bad:?}"
                );
            }
        }
    }

    #[test]
    fn durable_records_do_not_live_in_the_default_runtime_dir() {
        // /tmp (macOS) and $XDG_RUNTIME_DIR (systemd) are purged by the
        // system; history kept there was reset again and again.
        let home = PathBuf::from("/home/u/.local/state/chevron");
        assert_eq!(state_dir_in(&env(&[("HOME", "/home/u")])), home);
        assert_eq!(
            state_dir_in(&env(&[
                ("HOME", "/home/u"),
                ("XDG_RUNTIME_DIR", "/run/user/1000")
            ])),
            home
        );
        assert_eq!(
            state_dir_in(&env(&[
                ("HOME", "/home/u"),
                ("XDG_STATE_HOME", "/home/u/state")
            ])),
            PathBuf::from("/home/u/state/chevron")
        );
        // Not absolute: ignored, per the XDG spec.
        assert_eq!(
            state_dir_in(&env(&[("HOME", "/home/u"), ("XDG_STATE_HOME", "")])),
            home
        );
    }

    #[test]
    fn explicit_overrides_keep_state_out_of_the_real_home() {
        // Tests isolate themselves with CHEVRON_SOCKET_DIR alone; their
        // history must not land in the developer's real state directory.
        assert_eq!(
            state_dir_in(&env(&[
                ("HOME", "/home/u"),
                ("CHEVRON_SOCKET_DIR", "/t/rt")
            ])),
            PathBuf::from("/t/rt")
        );
        let both = [
            ("HOME", "/home/u"),
            ("CHEVRON_SOCKET_DIR", "/t/rt"),
            ("CHEVRON_STATE_DIR", "/t/st"),
        ];
        assert_eq!(state_dir_in(&env(&both)), PathBuf::from("/t/st"));
        assert_eq!(socket_dir_in(&env(&both)), PathBuf::from("/t/rt"));
        // No home at all: the runtime directory, as before.
        assert_eq!(state_dir_in(&env(&[])), socket_dir_in(&env(&[])));
    }

    #[test]
    #[serial]
    fn socket_path_joins_filename() {
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", "/tmp/x") };
        assert_eq!(socket_path(), PathBuf::from("/tmp/x/chevrond.sock"));
        assert_eq!(lock_path(), PathBuf::from("/tmp/x/chevrond.lock"));
        assert_eq!(pid_path(), PathBuf::from("/tmp/x/chevrond.pid"));
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn log_path_uses_log_dir_override() {
        unsafe { std::env::set_var("CHEVRON_LOG_DIR", "/var/log/x") };
        assert_eq!(log_path(), PathBuf::from("/var/log/x/chevrond.log"));
        unsafe { std::env::remove_var("CHEVRON_LOG_DIR") };
    }
}
