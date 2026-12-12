//! Supervise a disposable Git scanner off the daemon state thread.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::proto::{self, Response};
use crate::segments::git::RepoStatus;

#[doc(hidden)]
pub const COMMAND: &str = "--internal-git-scan-v1";

// Independent of the prompt's 100 ms budget. A slow repo can still fill
// the cache for the next prompt, but it cannot hold a refresh slot forever.
const SCAN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESULT_BYTES: usize = 64 * 1024;

#[cfg(not(test))]
pub(super) fn daemon_executable() -> io::Result<std::path::PathBuf> {
    // On Linux, keep using this daemon's image even after an upgrade
    // replaces or removes the installed executable.
    let proc_exe = Path::new("/proc/self/exe");
    if cfg!(target_os = "linux") && proc_exe.exists() {
        Ok(proc_exe.to_path_buf())
    } else {
        std::env::current_exe()
    }
}

pub(super) fn scan(executable: &Path, workdir: &Path, git_dir: &Path) -> Option<RepoStatus> {
    let mut command = Command::new(executable);
    command.arg(COMMAND).arg(workdir).arg(git_dir);
    supervise(command, SCAN_TIMEOUT)
}

pub(super) fn supervise(mut command: Command, timeout: Duration) -> Option<RepoStatus> {
    let (parent, child_io) = UnixStream::pair().ok()?;
    command
        .stdin(OwnedFd::from(child_io.try_clone().ok()?))
        .stdout(OwnedFd::from(child_io))
        .stderr(Stdio::null());
    let deadline = Instant::now() + timeout;
    let mut child = crate::process::ChildGuard::spawn(&mut command).ok()?;
    // The builder retains stdio descriptors for reuse. Close its copies
    // so the parent can see EOF when the child exits.
    drop(command);

    let result = read_result(&parent, deadline);
    if result.is_some() {
        // EOF can become visible just before the kernel reports child exit.
        while let Some(remaining) = remaining(deadline) {
            match child.try_wait() {
                Ok(Some(status)) => return result.filter(|_| status.success()),
                Ok(None) => std::thread::sleep(remaining.min(Duration::from_millis(1))),
                Err(_) => break,
            }
        }
    }
    // Discard partial results and do not free the slot until the process
    // is reaped. A timed-out attempt has no publication path after this.
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
}

fn read_result(mut stream: &UnixStream, deadline: Instant) -> Option<RepoStatus> {
    let mut result = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        super::bound_next_read(stream, remaining(deadline)?).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) if result.len() + n <= MAX_RESULT_BYTES => result.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
    match proto::decode_response(std::str::from_utf8(&result).ok()?).ok()? {
        Response::Status(status) if result.ends_with(b"\n") => status,
        _ => None,
    }
}

pub(super) fn compute(workdir: &Path, git_dir: &Path) -> Option<RepoStatus> {
    let mut repo = git2::Repository::discover(workdir).ok()?;
    if repo.path() != git_dir || repo.workdir()?.canonicalize().ok()? != workdir {
        return None;
    }
    RepoStatus::compute_stable(&mut repo)
}

/// Internal entry point for the child, with the supervisor socket on stdin
/// and stdout. An engine call can block even when the supervisor goes away.
#[doc(hidden)]
pub fn run(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(workdir), Some(git_dir), None) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    std::thread::Builder::new()
        .name("chevron-scan-parent".into())
        .spawn(|| {
            // No control bytes are sent. EOF means the daemon exited,
            // including when it was killed without a shutdown handler.
            let _ = io::stdin().read_exact(&mut [0]);
            // SAFETY: This private helper owns no persistent state. Exit
            // without library cleanup that could wait on the scan thread.
            unsafe { libc::_exit(1) };
        })?;
    let status = compute(Path::new(&workdir), Path::new(&git_dir));
    writeln!(
        io::stdout().lock(),
        "{}",
        proto::encode_response(&Response::Status(status))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scanner writes its result and exits, often before the
    /// supervisor looks for EOF. macOS refuses to set a timeout on a
    /// socket whose peer has closed, and that error discarded the result.
    #[test]
    fn result_survives_the_scanner_exiting_first() {
        let status = RepoStatus {
            branch: "main".into(),
            ..RepoStatus::default()
        };
        let (parent, mut scanner) = UnixStream::pair().unwrap();
        let response = proto::encode_response(&Response::Status(Some(status.clone())));
        writeln!(scanner, "{response}").unwrap();
        drop(scanner);
        assert_eq!(
            read_result(&parent, Instant::now() + Duration::from_secs(5)),
            Some(status)
        );
    }
}
