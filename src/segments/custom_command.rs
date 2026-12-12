use std::fmt::Write;
use std::hash::{Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::color::{arrow, fg};
use crate::config::env_dir;
use crate::segments::prompt::PromptContext;
use crate::segments::registry::{Segment, SegmentOutput};

const DEFAULT_BG: u8 = 240;
const DEFAULT_FG: u8 = 15;
const DEFAULT_CACHE_SECS: u64 = 30;
// Default timeout: 100ms. On cache miss, this segment blocks the prompt render
// synchronously for up to `timeout_ms`. Keep the default tight so a poorly
// behaved user command can't jank the prompt by more than ~100ms. Users with
// known-slow commands should explicitly raise `timeout_ms` in their config and
// also bump `cache_secs` so the slow path is taken less often.
const DEFAULT_TIMEOUT_MS: u64 = 100;
// Polling cadence inside run_with_timeout. Lower = snappier return for fast
// commands, at the cost of slightly more scheduler wakeups.
const POLL_SLEEP_MS: u64 = 5;

pub struct CustomCommandSegment;

impl Segment for CustomCommandSegment {
    fn name(&self) -> &'static str {
        "custom_command"
    }

    fn render(&self, ctx: &mut PromptContext, from_bg: Option<u8>) -> SegmentOutput {
        let empty = SegmentOutput {
            text: String::new(),
            end_bg: from_bg,
        };

        let seg_config = ctx.config.segment.get("custom_command");
        let Some(command) = seg_config.and_then(|c| c.command.as_deref()) else {
            return empty;
        };

        let cache_secs = seg_config
            .and_then(|c| c.cache_secs)
            .unwrap_or(DEFAULT_CACHE_SECS);
        let timeout_ms = seg_config
            .and_then(|c| c.timeout_ms)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        let background = seg_config.and_then(|c| c.bg).unwrap_or(DEFAULT_BG);
        let foreground = seg_config.and_then(|c| c.fg).unwrap_or(DEFAULT_FG);

        let output = get_cached_output_in(
            cache_dir().as_deref(),
            command,
            cache_secs,
            timeout_ms,
            Path::new(&ctx.pwd),
        );
        let Some(output) = output else {
            return empty;
        };

        let mut out = String::with_capacity(128);
        let _ = write!(
            out,
            "{} {}{output} ",
            arrow(from_bg, background),
            fg(foreground),
        );
        SegmentOutput {
            text: out,
            end_bg: Some(background),
        }
    }
}

/// Directory holding one cache file per (command, directory) pair:
/// `$XDG_CACHE_HOME/chevron/command`, or `$HOME/.cache/chevron/command`.
/// `None` when neither names an absolute directory; output is then uncached
/// rather than written relative to the prompt's working directory.
fn cache_dir() -> Option<PathBuf> {
    let base = env_dir("XDG_CACHE_HOME").or_else(|| Some(env_dir("HOME")?.join(".cache")))?;
    let root = base.join("chevron");
    crate::private_dir::ensure(&root).ok()?;
    Some(root.join("command"))
}

fn cache_path_in(dir: &Path, command: &str, cwd: &Path) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    command.hash(&mut hasher);
    cwd.canonicalize()
        .unwrap_or_else(|_| cwd.to_path_buf())
        .hash(&mut hasher);
    let hash = hasher.finish();
    dir.join(format!("{hash:016x}.cache"))
}

/// Age of a cache file. A missing or future mtime counts as infinitely old.
fn age(meta: &std::fs::Metadata, now: SystemTime) -> Duration {
    meta.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .unwrap_or(Duration::MAX)
}

// Never open an existing entry for writing, including the prune marker.
// Publish a complete private file in one rename, even with concurrent prompts.
fn publish(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.persist(path)?;
    Ok(())
}

fn get_cached_output_in(
    dir: Option<&Path>,
    command: &str,
    cache_secs: u64,
    timeout_ms: u64,
    cwd: &Path,
) -> Option<String> {
    let timeout = Duration::from_millis(timeout_ms);
    let Some(dir) = dir.filter(|dir| cache_secs > 0 && crate::private_dir::ensure(dir).is_ok())
    else {
        return run_in_with_timeout(command, timeout, cwd);
    };
    let path = cache_path_in(dir, command, cwd);
    let ttl = Duration::from_secs(cache_secs);

    // Check cache freshness
    let mut contents = String::new();
    if let Ok(file) = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        && let Ok(meta) = file.metadata()
        && meta.is_file()
        && age(&meta, SystemTime::now()) < ttl
        && file
            .take(MAX_OUTPUT_BYTES as u64 + 1)
            .read_to_string(&mut contents)
            .is_ok()
        && contents.len() <= MAX_OUTPUT_BYTES
    {
        let trimmed = contents.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }

    // Cache miss: run the command
    let output = run_in_with_timeout(command, timeout, cwd)?;

    // Write to cache (best-effort)
    if publish(dir, &path, output.as_bytes()).is_ok() {
        prune(dir, ttl);
    }

    Some(output)
}

// Every directory a prompt renders in gets its own cache file, so expired
// entries are removed. The scan runs at most once per interval, and only after
// a cache miss has already run the command.
const PRUNE_INTERVAL: Duration = Duration::from_hours(1);
const PRUNE_MARKER: &str = ".last-prune";

/// Remove `*.cache` files in `dir` that are at least `ttl` old, unless the
/// marker records a scan within the last [`PRUNE_INTERVAL`]. Best-effort.
fn prune(dir: &Path, ttl: Duration) {
    let marker = dir.join(PRUNE_MARKER);
    let now = SystemTime::now();
    if std::fs::symlink_metadata(&marker)
        .is_ok_and(|meta| meta.is_file() && age(&meta, now) < PRUNE_INTERVAL)
    {
        return;
    }
    // Claim the interval before scanning so concurrent prompts skip it.
    if publish(dir, &marker, b"").is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() != Some("cache".as_ref()) {
            continue;
        }
        // DirEntry::metadata does not follow symlinks, so only regular files
        // in this directory are removed.
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && age(&meta, now) >= ttl
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

// Bound memory independently of the time budget; oversized output is omitted.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

fn run_in_with_timeout(command: &str, timeout: Duration, cwd: &Path) -> Option<String> {
    let start = Instant::now();
    // The shell leads a new process group. Until the shell is reaped, its
    // pid reserves the group id, so dropping the guard on any incomplete
    // path kills the shell and every descendant, including a background
    // writer that would otherwise outlive a failed render.
    let mut child = crate::process::ChildGuard::spawn_group(
        Command::new("sh")
            .args(["-c", command])
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .ok()?;
    let mut stdout = child.stdout.take()?;
    let fd = stdout.as_raw_fd();
    // SAFETY: fd is owned by the live ChildStdout; fcntl does not retain it.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: the same owned descriptor remains open throughout this call.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return None;
    }
    let mut output = Vec::new();
    let mut eof = false;
    loop {
        // Check even while a producer continuously writes to the pipe.
        if start.elapsed() >= timeout {
            return None;
        }
        let mut chunk = [0_u8; 8192];
        match stdout.read(&mut chunk) {
            Ok(0) => eof = true,
            Ok(n) => {
                if output.len() + n > MAX_OUTPUT_BYTES {
                    return None;
                }
                output.extend_from_slice(&chunk[..n]);
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        // Reap only once no descendant holds the pipe open, so an
        // incomplete render still finds the shell's group to kill.
        if eof && let Some(status) = child.try_wait().ok()? {
            if !status.success() {
                return None;
            }
            let text = String::from_utf8(output).ok()?.trim().to_owned();
            return (!text.is_empty()).then_some(text);
        }
        std::thread::sleep(
            Duration::from_millis(POLL_SLEEP_MS).min(timeout.saturating_sub(start.elapsed())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cache_path(command: &str) -> PathBuf {
        cache_path_in(
            Path::new("/cache"),
            command,
            &std::env::current_dir().unwrap(),
        )
    }
    fn get_cached_output(dir: Option<&Path>, command: &str, secs: u64, ms: u64) -> Option<String> {
        get_cached_output_in(dir, command, secs, ms, &std::env::current_dir().unwrap())
    }
    fn run_with_timeout(command: &str, timeout: Duration) -> Option<String> {
        run_in_with_timeout(command, timeout, &std::env::current_dir().unwrap())
    }

    #[test]
    fn cache_path_is_deterministic() {
        let a = cache_path("echo hello");
        let b = cache_path("echo hello");
        assert_eq!(a, b);
    }

    #[test]
    fn cache_path_differs_for_different_commands() {
        let a = cache_path("echo hello");
        let b = cache_path("echo world");
        assert_ne!(a, b);
    }

    #[test]
    fn run_simple_command() {
        let output = run_with_timeout("echo hello", Duration::from_secs(5));
        assert_eq!(output.unwrap(), "hello");
    }

    #[test]
    fn run_failing_command_returns_none() {
        let output = run_with_timeout("false", Duration::from_secs(5));
        assert!(output.is_none());
    }

    #[test]
    fn run_empty_output_returns_none() {
        // `true` is portable; `echo -n ''` was flaky on GitHub's macOS runner
        // (some shells print "-n" as a literal when the -n flag is followed by
        // an empty argument). `true` always succeeds and writes nothing.
        let output = run_with_timeout("true", Duration::from_secs(5));
        assert!(output.is_none());
    }

    #[test]
    fn run_timeout_returns_none() {
        let output = run_with_timeout("sleep 10", Duration::from_millis(50));
        assert!(output.is_none());
    }

    #[test]
    fn cached_output_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("command");
        let output = get_cached_output(Some(&dir), "echo cached-test", 60, 5000);
        assert_eq!(output.unwrap(), "cached-test");
        let path = cache_path_in(&dir, "echo cached-test", &std::env::current_dir().unwrap());
        std::fs::write(&path, "from-cache").unwrap();

        // Second call should hit cache
        let output2 = get_cached_output(Some(&dir), "echo cached-test", 60, 5000);
        assert_eq!(output2.unwrap(), "from-cache");
    }

    #[test]
    fn cache_never_reads_or_writes_through_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("command");
        std::fs::create_dir(&dir).unwrap();
        let target = tmp.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        let command = "echo fresh";
        let path = cache_path_in(&dir, command, tmp.path());
        for ttl in [0, 60] {
            symlink(&target, &path).unwrap();
            let result = get_cached_output_in(Some(&dir), command, ttl, 5000, tmp.path());
            assert_eq!(result.as_deref(), Some("fresh"));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn cache_refuses_symlinked_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("command");
        let target = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(target.path(), &dir).unwrap();
        let result = get_cached_output(Some(&dir), "echo fresh", 60, 5000);
        assert_eq!(result.as_deref(), Some("fresh"));
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[test]
    fn uncached_without_cache_dir() {
        let output = get_cached_output(None, "echo uncached", 60, 5000);
        assert_eq!(output.unwrap(), "uncached");
    }

    fn set_age(path: &Path, age: Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn regression_prune_removes_expired_entries_and_keeps_fresh_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let ttl = Duration::from_secs(30);
        let stale = dir.join("0000000000000001.cache");
        let fresh = dir.join("0000000000000002.cache");
        let other = dir.join("unrelated");
        for path in [&stale, &fresh, &other] {
            std::fs::write(path, "x").unwrap();
        }
        set_age(&stale, ttl + Duration::from_secs(1));
        set_age(&other, Duration::from_hours(24));

        prune(dir, ttl);
        assert!(!stale.exists(), "expired entry must be removed");
        assert!(fresh.exists(), "unexpired entry must be kept");
        assert!(other.exists(), "only cache entries are removed");

        // The marker rate-limits the next scan.
        set_age(&fresh, ttl + Duration::from_secs(1));
        prune(dir, ttl);
        assert!(fresh.exists(), "scan must not repeat within the interval");

        set_age(&dir.join(PRUNE_MARKER), PRUNE_INTERVAL);
        prune(dir, ttl);
        assert!(!fresh.exists(), "scan runs again once the interval passes");
    }

    #[test]
    fn regression_cache_miss_prunes_entries_from_other_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("command");
        std::fs::create_dir(&dir).unwrap();
        let elsewhere = dir.join("00000000000000ff.cache");
        std::fs::write(&elsewhere, "old").unwrap();
        set_age(&elsewhere, Duration::from_secs(31));

        let output = get_cached_output(Some(&dir), "echo current", 30, 5000);
        assert_eq!(output.unwrap(), "current");
        assert!(!elsewhere.exists());
        let current = cache_path_in(&dir, "echo current", &std::env::current_dir().unwrap());
        assert_eq!(std::fs::read_to_string(current).unwrap(), "current");
    }

    #[test]
    fn prune_does_not_follow_symlinked_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("command");
        std::fs::create_dir(&dir).unwrap();
        let target = tmp.path().join("target.cache");
        std::fs::write(&target, "keep").unwrap();
        set_age(&target, Duration::from_hours(24));
        std::os::unix::fs::symlink(&target, dir.join("0000000000000003.cache")).unwrap();

        prune(&dir, Duration::from_secs(30));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }
    #[test]
    fn regression_timeout_covers_descendant_stdout() {
        let start = Instant::now();
        let result = run_with_timeout("sleep 1 & printf READY", Duration::from_millis(20));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "stdout exceeded deadline: {:?}",
            start.elapsed()
        );
        assert!(result.is_none());
    }

    #[test]
    fn regression_output_larger_than_pipe_is_drained() {
        let result = run_with_timeout(
            "head -c 100000 /dev/zero | tr '\\000' X",
            Duration::from_secs(2),
        );
        let output = result.expect("stdout must be drained while the command runs");
        assert_eq!(output.len(), 100_000);
        assert!(output.bytes().all(|b| b == b'X'));
    }

    #[test]
    fn regression_cache_worker() {
        let Ok(output_path) = std::env::var("CHEVRON_TEST_CACHE_RESULT") else {
            return;
        };
        let command = std::env::var("CHEVRON_TEST_COMMAND").unwrap();
        let result = get_cached_output(cache_dir().as_deref(), &command, 30, 2000).unwrap();
        std::fs::write(output_path, result).unwrap();
    }

    #[test]
    fn regression_cache_does_not_cross_directories() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["repo-A", "repo-B"] {
            let cwd = tmp.path().join(name);
            std::fs::create_dir(&cwd).unwrap();
            let output = tmp.path().join(format!("{name}.result"));
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "segments::custom_command::tests::regression_cache_worker",
                ])
                .current_dir(&cwd)
                .env("XDG_CACHE_HOME", tmp.path())
                .env(
                    "CHEVRON_TEST_COMMAND",
                    format!("pwd # {}", tmp.path().display()),
                )
                .env("CHEVRON_TEST_CACHE_RESULT", &output)
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
            assert_eq!(
                std::fs::read_to_string(output).unwrap(),
                cwd.canonicalize().unwrap().to_string_lossy()
            );
        }
    }
    #[test]
    fn oversized_command_output_is_bounded() {
        let result = run_with_timeout(
            "head -c 300000 /dev/zero | tr '\\000' X",
            Duration::from_secs(2),
        );
        assert!(result.is_none());
    }

    #[test]
    fn command_runs_in_requested_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let result = run_in_with_timeout("pwd", Duration::from_secs(2), tmp.path()).unwrap();
        assert_eq!(result, tmp.path().canonicalize().unwrap().to_string_lossy());
    }
}
