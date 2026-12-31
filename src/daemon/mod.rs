//! chevrond — TTL-cached daemon serving git `RepoStatus` over a Unix socket.
//!
//! ## Architecture
//!
//! - **Listener thread** owns the `UnixListener`. Each accepted connection is
//!   handed to a freshly spawned handler thread (one thread per connection).
//! - **Handler thread** parses requests, asks bounded workers to discover
//!   the worktree and consults the state actor. Standalone misses use
//!   a separate limited set of workers.
//! - **State thread** owns the snapshot cache and Git directory watches.
//!   It coalesces interactive refresh requests and delegates scans to a
//!   bounded set of supervised subprocesses, so a slow scan stays off the
//!   prompt path and a hung scan can be terminated.
//!
//! All inter-thread comms via `std::sync::mpsc`. No tokio, no async runtime —
//! prompt workloads are low-QPS and the actor model gives clean panic
//! isolation + trivial unit tests (drive the state thread by channel, no
//! sockets needed).
//!
//! ## Wire protocol
//!
//! See [`proto`] for the full spec. Line-oriented text over a Unix domain
//! socket with V1 percent-encoded fields and V2 JSON Lines. This
//! keeps the protocol debuggable with `socat - UNIX-CONNECT:…/chevrond.sock`.
//!
#[cfg(feature = "daemon")]
pub mod client;
#[cfg(feature = "daemon")]
#[doc(hidden)]
pub mod git_scan;
#[cfg(feature = "daemon")]
pub mod lifecycle;
#[cfg(feature = "daemon")]
pub mod listener;
#[cfg(feature = "daemon")]
pub mod paths;
#[cfg(feature = "daemon")]
mod prewarm;
#[cfg(feature = "daemon")]
pub mod proto;
#[cfg(feature = "daemon")]
mod service_log;
#[cfg(feature = "daemon")]
pub mod spool;
#[cfg(feature = "daemon")]
pub mod state;
#[cfg(feature = "daemon")]
mod watch_limits;
#[cfg(feature = "daemon")]
mod worktree_watch;

use std::path::Path;

use crate::segments::git::{PromptFreshness, RepoStatus};

/// Legacy prompt budget used by the scan timing regressions.
#[cfg(all(test, feature = "daemon"))]
const LEGACY_PROMPT_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
/// Default limit on how long a prompt waits for current Git counts. Past
/// it the prompt shows the branch and counts arrive with the next render.
pub(crate) const DEFAULT_PROMPT_WAIT: std::time::Duration = std::time::Duration::from_millis(300);
/// Upper bound on a configured prompt wait. Beyond about a second the
/// prompt should not block at all.
pub(crate) const MAX_PROMPT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The prompt's Git wait: `CHEVRON_GIT_WAIT_MS`, then
/// `[segment.git].timeout_ms`, then [`DEFAULT_PROMPT_WAIT`]. `0` never waits.
pub(crate) fn prompt_wait(config: &crate::config::Config) -> std::time::Duration {
    std::env::var("CHEVRON_GIT_WAIT_MS")
        .ok()
        .and_then(|ms| ms.trim().parse::<u64>().ok())
        .or_else(|| config.segment.get("git").and_then(|git| git.timeout_ms))
        .map_or(DEFAULT_PROMPT_WAIT, std::time::Duration::from_millis)
        .min(MAX_PROMPT_WAIT)
}
#[cfg(feature = "daemon")]
pub(crate) const INITIAL_CWD_ENV: &str = "CHEVRON_DAEMON_INITIAL_CWD";

/// Only the standalone Chevron binary implements `daemon serve` and
/// exits immediately after dispatch. Probe initialization is independent.
#[cfg(feature = "daemon")]
pub(crate) struct DaemonCli(());

#[cfg(feature = "daemon")]
static CLI: std::sync::OnceLock<DaemonCli> = std::sync::OnceLock::new();

/// Enable process-wide daemon operations for the one-shot Chevron CLI.
#[cfg(feature = "daemon")]
#[doc(hidden)]
pub fn init_cli() {
    let _ = CLI.set(DaemonCli(()));
}

#[cfg(feature = "daemon")]
pub(crate) fn require_cli() -> std::io::Result<&'static DaemonCli> {
    CLI.get().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "daemon startup requires the Chevron CLI",
        )
    })
}

/// Bound the next read on `conn` by `timeout`. Once the peer has closed,
/// macOS refuses every socket option with `EINVAL`, even while the peer's
/// last bytes wait to be read. Such a read returns at once, so it needs no
/// bound.
#[cfg(feature = "daemon")]
fn bound_next_read(
    conn: &std::os::unix::net::UnixStream,
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    match conn.set_read_timeout(Some(timeout)) {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

/// Standalone status for `chevron git` and `chevron tmux-title`.
/// A bounded worker queries the daemon when enabled and can compute
/// locally on a miss. Interactive prompts use their own wait budget.
///
/// `cwd` is canonicalized before being sent to the daemon so the cache key
/// is stable across symlinks and relative paths.
#[must_use]
pub fn status_for_cwd(cwd: &Path) -> Option<RepoStatus> {
    status_for_render(cwd).0
}

pub(crate) fn status_for_render(cwd: &Path) -> (Option<RepoStatus>, PromptFreshness) {
    bounded_render(cwd, std::time::Duration::from_secs(5))
}

fn bounded_render(
    cwd: &Path,
    timeout: std::time::Duration,
) -> (Option<RepoStatus>, PromptFreshness) {
    use crate::process::{Deadline, Supervisor};
    static LOCAL: Supervisor = Supervisor::new("chevron-git", 16);
    let path = cwd.to_owned();
    let deadline = Deadline::after(timeout);
    LOCAL
        .run(deadline, move || lookup(&path, deadline))
        .unwrap_or((None, PromptFreshness::BranchOnly))
}

fn lookup(cwd: &Path, deadline: crate::process::Deadline) -> (Option<RepoStatus>, PromptFreshness) {
    let Ok(canon) = cwd.canonicalize() else {
        return (None, PromptFreshness::Current);
    };
    // Not in this crate's unit tests: they run in the developer's own
    // environment, where this would query — or spawn the test binary
    // as — the machine's real daemon.
    #[cfg(all(feature = "daemon", not(test)))]
    if std::env::var_os("CHEVRON_NO_DAEMON").is_none() {
        match client::try_query(&canon) {
            client::Query::Status(s) => return (Some(s), PromptFreshness::Current),
            // A daemon is there; it just had nothing for this path.
            client::Query::Miss => {}
            // Inline-compute below to give the current prompt a result,
            // and kick off a detached daemon spawn so the *next* prompt
            // is served from cache. Best-effort, non-blocking. Only
            // here: spawning after a mere miss made every prompt
            // outside a repository take the daemon lock, and start a
            // second daemon the moment the lock file had been purged.
            client::Query::NoDaemon => {
                client::try_spawn_for_cwd(Some(&canon), deadline);
            }
        }
    }
    if deadline.remaining().is_none() {
        return (None, PromptFreshness::BranchOnly);
    }
    RepoStatus::for_render(git2::Repository::discover(&canon).ok())
}

/// Resolve the branch and the freshness of any counts for an interactive
/// prompt, waiting at most `wait` for current counts. `after_command` says
/// the shell ran a command since its last prompt.
pub(crate) fn prompt_status_for_cwd(
    cwd: &Path,
    wait: std::time::Duration,
    after_command: bool,
) -> (Option<RepoStatus>, PromptFreshness) {
    #[cfg(all(feature = "daemon", not(test)))]
    if std::env::var_os("CHEVRON_NO_DAEMON").is_none() {
        // PromptContext normally supplies the physical CWD. The daemon
        // resolves the worktree before looking up the snapshot.
        return client::prompt_status(cwd, wait, after_command);
    }
    let _ = after_command;
    bounded_render(cwd, wait.max(std::time::Duration::from_millis(10)))
}

#[cfg(test)]
mod prompt_wait_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    #[serial_test::serial]
    fn prompt_wait_prefers_env_then_config_and_stays_bounded() {
        let mut config = crate::config::Config::default();
        // SAFETY: serialized with other environment tests.
        unsafe { std::env::remove_var("CHEVRON_GIT_WAIT_MS") };
        assert_eq!(prompt_wait(&config), DEFAULT_PROMPT_WAIT);
        config.segment.insert(
            "git".into(),
            crate::config::SegmentConfig {
                timeout_ms: Some(150),
                ..Default::default()
            },
        );
        assert_eq!(prompt_wait(&config), Duration::from_millis(150));
        unsafe { std::env::set_var("CHEVRON_GIT_WAIT_MS", "0") };
        assert_eq!(prompt_wait(&config), Duration::ZERO);
        unsafe { std::env::set_var("CHEVRON_GIT_WAIT_MS", "60000") };
        assert_eq!(prompt_wait(&config), MAX_PROMPT_WAIT);
        unsafe { std::env::remove_var("CHEVRON_GIT_WAIT_MS") };
    }
}
