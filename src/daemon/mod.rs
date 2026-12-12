//! chevrond — TTL-cached daemon serving git `RepoStatus` over a Unix socket.
//!
//! ## Architecture
//!
//! - **Listener thread** owns the `UnixListener`. Each accepted connection is
//!   handed to a freshly spawned handler thread (one thread per connection).
//! - **Handler thread** parses the request, runs `Repository::discover` to find
//!   the workdir, and asks the state thread for a snapshot. Standalone status
//!   requests can compute inline in the handler on a miss.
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
//! socket, kv-encoded responses with percent-escaping for string fields. This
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
pub mod proto;
#[cfg(feature = "daemon")]
pub mod spool;
#[cfg(feature = "daemon")]
pub mod state;
#[cfg(feature = "daemon")]
mod worktree_watch;

use std::path::Path;

use crate::segments::git::{PromptFreshness, RepoStatus};

/// Maximum time a cold prompt request waits for the background Git scan.
#[cfg(feature = "daemon")]
const PROMPT_COLD_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
#[cfg(feature = "daemon")]
const INITIAL_CWD_ENV: &str = "CHEVRON_DAEMON_INITIAL_CWD";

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

/// Unified status entry point used by `chevron git`, the prompt path, and
/// `chevron tmux-title`. With the `daemon` feature enabled (default), this
/// tries the running daemon first and falls back to inline compute on any
/// failure or when the env var `CHEVRON_NO_DAEMON=1` is set. With the
/// feature disabled, it always computes inline.
///
/// `cwd` is canonicalized before being sent to the daemon so the cache key
/// is stable across symlinks and relative paths.
#[must_use]
pub fn status_for_cwd(cwd: &Path) -> Option<RepoStatus> {
    let canon = cwd.canonicalize().ok()?;
    // Not in this crate's unit tests: they run in the developer's own
    // environment, where this would query — or spawn the test binary
    // as — the machine's real daemon.
    #[cfg(all(feature = "daemon", not(test)))]
    if std::env::var_os("CHEVRON_NO_DAEMON").is_none() {
        match client::try_query(&canon) {
            client::Query::Status(s) => return Some(s),
            // A daemon is there; it just had nothing for this path.
            client::Query::Miss => {}
            // Inline-compute below to give the current prompt a result,
            // and kick off a detached daemon spawn so the *next* prompt
            // is served from cache. Best-effort, non-blocking. Only
            // here: spawning after a mere miss made every prompt
            // outside a repository take the daemon lock, and start a
            // second daemon the moment the lock file had been purged.
            client::Query::NoDaemon => {
                client::try_spawn_for_cwd(Some(&canon));
            }
        }
    }
    let mut repo = git2::Repository::discover(&canon).ok()?;
    Some(RepoStatus::compute(&mut repo))
}

/// Resolve the branch and the freshness of any counts for an interactive prompt.
pub(crate) fn prompt_status_for_cwd(cwd: &Path) -> (Option<RepoStatus>, PromptFreshness) {
    #[cfg(all(feature = "daemon", not(test)))]
    if std::env::var_os("CHEVRON_NO_DAEMON").is_none() {
        // PromptContext normally supplies the physical CWD. The daemon
        // resolves the worktree before looking up the snapshot.
        return client::prompt_status(cwd);
    }
    (status_for_cwd(cwd), PromptFreshness::Current)
}
