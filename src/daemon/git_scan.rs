//! Supervise a disposable Git scanner off the daemon state thread.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::lifecycle::Cancellation;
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

pub(super) fn scanner(
    executable: PathBuf,
) -> impl Fn(&Path, &Path, &Cancellation) -> Option<RepoStatus> {
    #[cfg(target_os = "macos")]
    let standby = standby::Standby::start(executable.clone(), Duration::from_secs(30));
    move |workdir, git_dir, cancel| {
        let mut command = Command::new(&executable);
        command.arg(COMMAND).arg(workdir).arg(git_dir);
        #[cfg(target_os = "macos")]
        if let Some(standby) = &standby {
            return standby.scan(command, workdir, git_dir, cancel);
        }
        supervise(command, SCAN_TIMEOUT, cancel)
    }
}

pub(super) fn supervise(
    command: Command,
    timeout: Duration,
    cancel: &Cancellation,
) -> Option<RepoStatus> {
    let deadline = Instant::now() + timeout;
    Worker::spawn(command)?.finish(deadline, cancel)
}

struct Worker {
    child: crate::process::ChildGuard,
    socket: UnixStream,
}

impl Worker {
    fn spawn(mut command: Command) -> Option<Self> {
        let (socket, child_io) = {
            #[cfg(target_os = "macos")]
            let _guard = crate::process::spawn_lock();
            UnixStream::pair().ok()?
        };
        command
            .stdin(OwnedFd::from(child_io.try_clone().ok()?))
            .stdout(OwnedFd::from(child_io))
            .stderr(Stdio::null());
        let child = crate::process::ChildGuard::spawn(&mut command).ok()?;
        // Drop the builder's stdio copies so we can see EOF on child exit.
        Some(Self { child, socket })
    }

    fn finish(mut self, deadline: Instant, cancel: &Cancellation) -> Option<RepoStatus> {
        // Cancellation interrupts the socket read. ChildGuard kills and
        // reaps the scanner even if it never writes or closes its output.
        let socket = cancel.attach(self.socket);
        let result = read_result(&socket, deadline)?;
        // EOF can become visible just before the kernel reports child exit.
        while let Some(remaining) = remaining(deadline) {
            if cancel.cancelled() {
                return None;
            }
            match self.child.try_wait().ok()? {
                Some(status) => return status.success().then_some(result),
                None => std::thread::sleep(remaining.min(Duration::from_millis(1))),
            }
        }
        // On all failures ChildGuard kills and reaps before the supervisor
        // returns its slot. No partial result can be published.
        None
    }
}

// Starting a new image dominates small scans on macOS. Keep one disposable
// child off the critical path, independent of worktree and refresh slots.
#[cfg(target_os = "macos")]
mod standby {
    use super::{COMMAND, SCAN_TIMEOUT, Worker, remaining};
    use crate::segments::git::RepoStatus;
    use std::ffi::OsString;
    use std::io::{self, BufRead, Read, Write};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    pub(super) const ARG: &str = "--standby-v1";
    const PATH_LIMIT: usize = libc::PATH_MAX as usize;

    pub(super) struct Standby {
        slot: Arc<Mutex<Option<Worker>>>,
        refill: Option<mpsc::SyncSender<()>>,
        manager: Option<thread::JoinHandle<()>>,
    }

    impl Standby {
        pub(super) fn start(executable: PathBuf, idle: Duration) -> Option<Self> {
            let slot = Arc::new(Mutex::new(None));
            let (tx, rx) = mpsc::sync_channel(1);
            let shared = Arc::clone(&slot);
            #[expect(
                clippy::disallowed_methods,
                reason = "Standby::drop disconnects the refill channel and joins this manager"
            )]
            let manager = thread::Builder::new()
                .name("chevron-scan-standby".into())
                .spawn(move || maintain(&shared, &rx, &executable, idle))
                .ok()?;
            Some(Self {
                slot,
                refill: Some(tx),
                manager: Some(manager),
            })
        }

        pub(super) fn scan(
            &self,
            cold: Command,
            workdir: &Path,
            git_dir: &Path,
            cancel: &super::Cancellation,
        ) -> Option<RepoStatus> {
            let deadline = Instant::now() + SCAN_TIMEOUT;
            // Never wait for another supervisor, a spawn, or a reap under
            // the lock. A failed handoff uses the original scan budget.
            let ready = self
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let worker = ready
                .filter(|worker| dispatch(&worker.socket, workdir, git_dir, deadline))
                .or_else(|| remaining(deadline).and_then(|_| Worker::spawn(cold)))?;
            let status = worker.finish(deadline, cancel)?;
            if let Some(tx) = &self.refill {
                let _ = tx.try_send(());
            }
            Some(status)
        }
    }

    // Only this thread fills the slot. A burst of completions needs
    // just one pending wakeup. After expiry, sleep until the next success.
    fn maintain(
        slot: &Mutex<Option<Worker>>,
        rx: &mpsc::Receiver<()>,
        executable: &Path,
        idle: Duration,
    ) {
        let lock = || slot.lock().unwrap_or_else(PoisonError::into_inner);
        while rx.recv().is_ok() {
            loop {
                if lock().is_none() {
                    let mut command = Command::new(executable);
                    command.arg(COMMAND).arg(ARG);
                    let Some(worker) = Worker::spawn(command) else {
                        break;
                    };
                    *lock() = Some(worker);
                }
                match rx.recv_timeout(idle) {
                    Ok(()) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let expired = lock().take();
                        drop(expired);
                        break;
                    }
                }
            }
        }
    }

    impl Drop for Standby {
        fn drop(&mut self) {
            self.refill.take();
            if let Some(manager) = self.manager.take() {
                let _ = manager.join();
            }
        }
    }

    // Unix paths can contain newlines and arbitrary non-UTF-8 bytes. Use
    // two NUL-terminated paths in a single bounded write. A short write
    // cannot start Git and the caller discards the child.
    fn dispatch(
        mut socket: &UnixStream,
        workdir: &Path,
        git_dir: &Path,
        deadline: Instant,
    ) -> bool {
        let Some(timeout) = remaining(deadline) else {
            return false;
        };
        let mut request = Vec::new();
        for path in [workdir, git_dir] {
            let bytes = path.as_os_str().as_bytes();
            if bytes.len() >= PATH_LIMIT {
                return false;
            }
            request.extend_from_slice(bytes);
            request.push(0);
        }
        socket.set_write_timeout(Some(timeout)).is_ok()
            && socket.write(&request).ok() == Some(request.len())
    }

    pub(super) fn read_path(input: &mut impl BufRead) -> io::Result<OsString> {
        let mut bytes = Vec::new();
        input.take(PATH_LIMIT as u64).read_until(0, &mut bytes)?;
        if bytes.pop() != Some(0) || !bytes.starts_with(b"/") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(OsString::from_vec(bytes))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dispatch_preserves_raw_paths_and_rejects_incomplete_frames() {
            let (parent, child) = UnixStream::pair().unwrap();
            let workdir = Path::new(std::ffi::OsStr::from_bytes(b"/a\n\xff"));
            let git_dir = Path::new("/elsewhere/.git/worktrees/b");
            assert!(dispatch(
                &parent,
                workdir,
                git_dir,
                Instant::now() + SCAN_TIMEOUT
            ));
            drop(parent);
            let mut input = io::BufReader::new(child);
            assert_eq!(read_path(&mut input).unwrap(), workdir);
            assert_eq!(read_path(&mut input).unwrap(), git_dir);
            assert!(read_path(&mut input).is_err());
            assert!(read_path(&mut b"/truncated".as_slice()).is_err());
            assert!(read_path(&mut b"relative\0".as_slice()).is_err());
            assert!(read_path(&mut [b'/'; PATH_LIMIT + 1].as_slice()).is_err());
        }

        #[test]
        fn dispatched_child_that_never_reads_is_reaped_at_the_scan_deadline() {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "kill -STOP $$"]);
            let worker = Worker::spawn(command).unwrap();
            let pid = i32::try_from(worker.child.id()).unwrap();
            let end = Instant::now() + Duration::from_millis(250);
            assert!(dispatch(
                &worker.socket,
                Path::new("/a"),
                Path::new("/b"),
                end
            ));
            assert!(
                worker
                    .finish(end, &super::super::Cancellation::default())
                    .is_none()
            );
            // SAFETY: signal zero only tests for existence.
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        }
    }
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

fn scan_paths(mut args: impl Iterator<Item = OsString>) -> io::Result<(OsString, OsString)> {
    let paths = (args.next(), args.next(), args.next());
    #[cfg(target_os = "macos")]
    if let (Some(arg), None, None) = &paths
        && arg == standby::ARG
    {
        let mut input = io::stdin().lock();
        return Ok((
            standby::read_path(&mut input)?,
            standby::read_path(&mut input)?,
        ));
    }
    let (Some(workdir), Some(git_dir), None) = paths else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    Ok((workdir, git_dir))
}

/// Internal entry point for the child, with the supervisor socket on stdin
/// and stdout. An engine call can block even when the supervisor goes away.
#[doc(hidden)]
pub fn run(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (workdir, git_dir) = scan_paths(args)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "scan child exits on parent EOF or scan completion, whichever happens first"
    )]
    std::thread::Builder::new()
        .name("chevron-scan-parent".into())
        .spawn(|| {
            // Dispatch is complete. EOF means the daemon exited,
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
