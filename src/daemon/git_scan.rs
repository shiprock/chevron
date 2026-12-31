//! Supervise a disposable Git scanner off the daemon state thread.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::lifecycle::Cancellation;
use super::proto::{self, Response};
use super::state::MetadataStamp;
use crate::process::{ChildGuard, Deadline, Supervisor};
use crate::segments::git::RepoStatus;

#[doc(hidden)]
pub const COMMAND: &str = "--internal-git-scan-v1";

// Independent of the prompt budget. Expiry rejects the result and starts
// cleanup. A child that cannot be reaped still occupies its slot.
pub(super) const SCAN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESULT_BYTES: usize = 64 * 1024;

// Only the real daemon can exec itself. Embedded actors may be hosted
// by a test binary or another program with a different CLI.
static EXECUTABLE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
const INSPECT: &str = "--inspect-v1";
const PREWARM: &str = "--prewarm-v1";

/// One cancellable child for the whole ranking pass. Only the real
/// daemon enables helpers. Embedded hosts do not inspect user history.
pub(super) fn startup_candidates(
    db: &Path,
    cancel: &Cancellation,
) -> Option<Vec<super::state::WarmRepo>> {
    let mut command = Command::new(EXECUTABLE.get()?);
    command.arg(COMMAND).arg(PREWARM).arg(db);
    let deadline = Deadline::after(SCAN_TIMEOUT);
    let bytes = Worker::spawn(command, deadline)?.receive(deadline, cancel)?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(not(test))]
pub(super) fn enable_helpers() -> io::Result<()> {
    let _ = EXECUTABLE.set(crate::process::helper_executable()?);
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Inspection {
    workdir: Vec<u8>,
    git_dir: Vec<u8>,
    branch: RepoStatus,
    stamp: MetadataStamp,
}

impl Inspection {
    fn fetch(
        exe: &Path,
        cwd: &Path,
        deadline: Deadline,
        cancel: &Cancellation,
    ) -> io::Result<Option<Self>> {
        if cancel.cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut cmd = Command::new(exe);
        cmd.arg(COMMAND).arg(INSPECT).arg(cwd);
        let bytes = Worker::spawn(cmd, deadline)
            .and_then(|worker| worker.receive(deadline, cancel))
            .ok_or(io::ErrorKind::BrokenPipe)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn read(cwd: &Path) -> Option<Self> {
        let repo = git2::Repository::discover(cwd).ok()?;
        Some(Self {
            workdir: repo
                .workdir()?
                .canonicalize()
                .ok()?
                .into_os_string()
                .into_vec(),
            git_dir: repo.path().as_os_str().as_encoded_bytes().to_vec(),
            branch: RepoStatus::branch_only(&repo),
            stamp: MetadataStamp::of(&repo),
        })
    }
}

pub(super) struct Discovery {
    pub workdir: PathBuf,
    pub git_dir: PathBuf,
    pub branch: RepoStatus,
    pub stamp: MetadataStamp,
}

pub(super) fn discover(cwd: &Path, deadline: Deadline) -> io::Result<Option<Discovery>> {
    // Discovery must still be possible with all four refresh slots busy.
    static LOOKUPS: Supervisor = Supervisor::new("chevrond-discover", 16);
    let cwd = cwd.to_owned();
    let found = LOOKUPS.run(deadline, move || {
        // Zero-wait requests have only the transport allowance. A cold
        // exec can consume that entire allowance before reading HEAD.
        // Keep the same admission and deadline for the native lookup.
        let Some(exe) = EXECUTABLE.get().filter(|_| {
            deadline
                .remaining()
                .is_some_and(|left| left > super::client::QUERY_TIMEOUT)
        }) else {
            return Ok(Inspection::read(&cwd));
        };
        Inspection::fetch(exe, &cwd, deadline, &Cancellation::default())
    })??;
    Ok(found.map(|found| Discovery {
        workdir: OsString::from_vec(found.workdir).into(),
        git_dir: OsString::from_vec(found.git_dir).into(),
        branch: found.branch,
        stamp: found.stamp,
    }))
}

/// The refresh already owns a slot. Run its children sequentially under
/// that permit, including any stamp recheck requested by a watcher.
pub(super) fn refresh_stamp(
    workdir: &Path,
    git_dir: &Path,
    deadline: Deadline,
    cancel: &Cancellation,
) -> Option<MetadataStamp> {
    deadline.remaining()?;
    let Some(exe) = EXECUTABLE.get() else {
        return Some(MetadataStamp::at(workdir, git_dir));
    };
    let found = Inspection::fetch(exe, workdir, deadline, cancel).ok()??;
    (found.workdir == workdir.as_os_str().as_encoded_bytes()
        && found.git_dir == git_dir.as_os_str().as_encoded_bytes())
    .then_some(found.stamp)
}

pub(super) fn standalone(workdir: &Path, git_dir: &Path, deadline: Deadline) -> Option<RepoStatus> {
    static STANDALONE: Supervisor = Supervisor::new("chevrond-standalone", 4);
    let (workdir, git_dir) = (workdir.to_owned(), git_dir.to_owned());
    STANDALONE
        .run(deadline, move || {
            let Some(exe) = EXECUTABLE.get() else {
                return compute(&workdir, &git_dir);
            };
            let mut cmd = Command::new(exe);
            cmd.arg(COMMAND).arg(workdir).arg(git_dir);
            Worker::spawn(cmd, deadline)?.finish(deadline, &Cancellation::default())
        })
        .ok()?
}

pub(super) fn scanner(
    executable: PathBuf,
) -> impl Fn(&Path, &Path, &Cancellation, Deadline) -> Option<RepoStatus> {
    #[cfg(target_os = "macos")]
    let standby = standby::Standby::start(executable.clone(), Duration::from_secs(30));
    move |workdir, git_dir, cancel, deadline| {
        if cancel.cancelled() {
            return None;
        }
        let mut command = Command::new(&executable);
        command.arg(COMMAND).arg(workdir).arg(git_dir);
        #[cfg(target_os = "macos")]
        if let Some(standby) = &standby {
            return standby.scan(command, workdir, git_dir, cancel, deadline);
        }
        supervise(command, deadline, cancel)
    }
}

pub(super) fn supervise(
    command: Command,
    deadline: Deadline,
    cancel: &Cancellation,
) -> Option<RepoStatus> {
    Worker::spawn(command, deadline)?.finish(deadline, cancel)
}

struct Worker {
    child: ChildGuard,
    socket: UnixStream,
}

impl Worker {
    fn spawn(command: Command, deadline: Deadline) -> Option<Self> {
        let (child, socket) = ChildGuard::socket(command, deadline).ok()?;
        Some(Self { child, socket })
    }

    fn finish(self, deadline: Deadline, cancel: &Cancellation) -> Option<RepoStatus> {
        decode_status(&self.receive(deadline, cancel)?)
    }

    fn receive(mut self, deadline: Deadline, cancel: &Cancellation) -> Option<Vec<u8>> {
        // Cancellation interrupts the socket read. ChildGuard kills and
        // reaps the scanner even if it never writes or closes its output.
        let socket = cancel.attach(self.socket);
        let result = read_result(&socket, deadline)?;
        // EOF can precede process exit. Keep the original scan budget.
        let status = self
            .child
            .wait_until(deadline, Duration::from_millis(1), || cancel.cancelled())
            .ok()?;
        status.success().then_some(result)
    }
}

// Starting a new image dominates small scans on macOS. Keep one disposable
// child off the critical path, independent of worktree and refresh slots.
#[cfg(target_os = "macos")]
mod standby {
    use super::{COMMAND, Deadline, SCAN_TIMEOUT, Worker};
    use crate::segments::git::RepoStatus;
    use std::ffi::OsString;
    use std::io::{self, BufRead, Read, Write};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::thread;
    use std::time::Duration;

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
            let manager = crate::process::spawn_thread("chevron-scan-standby", move || {
                maintain(&shared, &rx, &executable, idle);
            })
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
            deadline: Deadline,
        ) -> Option<RepoStatus> {
            // Never wait for another supervisor, a spawn, or a reap under
            // the lock. A failed handoff uses the original scan budget.
            let ready = self
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let worker = ready
                .filter(|worker| dispatch(&worker.socket, workdir, git_dir, deadline))
                .or_else(|| {
                    deadline
                        .remaining()
                        .and_then(|_| Worker::spawn(cold, deadline))
                })?;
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
                    let Some(worker) = Worker::spawn(command, Deadline::after(SCAN_TIMEOUT)) else {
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
        deadline: Deadline,
    ) -> bool {
        let Some(timeout) = deadline.remaining() else {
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
                Deadline::after(SCAN_TIMEOUT)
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
            let worker = Worker::spawn(command, Deadline::after(SCAN_TIMEOUT)).unwrap();
            let pid = i32::try_from(worker.child.id()).unwrap();
            let end = Deadline::after(Duration::from_millis(250));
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

fn read_result(mut stream: &UnixStream, deadline: Deadline) -> Option<Vec<u8>> {
    let mut result = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        super::bound_next_read(stream, deadline.remaining()?).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) if result.len() + n <= MAX_RESULT_BYTES => result.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
    Some(result)
}

fn decode_status(result: &[u8]) -> Option<RepoStatus> {
    match proto::decode_response(std::str::from_utf8(result).ok()?).ok()? {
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
    if workdir == PREWARM {
        let ranked = super::prewarm::rank(
            Path::new(&git_dir),
            &crate::event::hostname(),
            crate::event::now_ms(),
        )
        .unwrap_or_default();
        return Ok(serde_json::to_writer(io::stdout().lock(), &ranked)?);
    }
    if workdir == INSPECT {
        return Ok(serde_json::to_writer(
            io::stdout().lock(),
            &Inspection::read(Path::new(&git_dir)),
        )?);
    }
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

    #[test]
    fn discovery_round_trip_preserves_raw_worktree_and_metadata_paths() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::segments::testutil::init_repo(dir.path());
        let mut expected = Inspection::read(dir.path()).unwrap();
        // macOS filesystems can reject invalid UTF-8 at mkdir. Exercise
        // these bytes at the wire boundary on every platform.
        expected.workdir.extend_from_slice(b"/raw-\xff\n");
        expected.git_dir.extend_from_slice(b"/raw-\xfe");
        let encoded = serde_json::to_vec(&Some(&expected)).unwrap();
        let found = serde_json::from_slice::<Option<Inspection>>(&encoded)
            .unwrap()
            .unwrap();
        assert_eq!(found.workdir, expected.workdir);
        assert_eq!(found.git_dir, expected.git_dir);
        assert_eq!(found.branch, expected.branch);
        assert_eq!(found.stamp, MetadataStamp::of(&repo));
    }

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
            decode_status(&read_result(&parent, Deadline::after(Duration::from_secs(5))).unwrap()),
            Some(status)
        );
    }
}
