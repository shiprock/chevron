use std::fmt::Write;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::cache::{TextCache, fresh};
use crate::color::{arrow, fg};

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

/// Directory holding one cache file per command, directory and lifetime:
/// `$XDG_CACHE_HOME/chevron/command`, or `$HOME/.cache/chevron/command`.
/// `None` when neither names an absolute directory; output is then uncached
/// rather than written relative to the prompt's working directory.
fn cache_dir() -> Option<PathBuf> {
    let root = crate::cache::root()?;
    crate::private_dir::ensure(&root).ok()?;
    Some(root.join("command"))
}

fn cache_path_in(dir: &Path, command: &str, cwd: &Path, cache_secs: u64) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    command.hash(&mut hasher);
    cwd.canonicalize()
        .unwrap_or_else(|_| cwd.to_path_buf())
        .hash(&mut hasher);
    let hash = hasher.finish();
    dir.join(format!("{hash:016x}.{cache_secs}.cache"))
}

fn get_cached_output_in(
    dir: Option<&Path>,
    command: &str,
    cache_secs: u64,
    timeout_ms: u64,
    cwd: &Path,
) -> Option<String> {
    let timeout = Duration::from_millis(timeout_ms);
    let Some((dir, lock)) = dir
        .filter(|_| cache_secs > 0)
        .and_then(|dir| Some((dir, crate::private_dir::ensure(dir).ok()?)))
    else {
        return run_in_with_timeout(command, timeout, cwd);
    };
    let path = cache_path_in(dir, command, cwd, cache_secs);
    let ttl = Duration::from_secs(cache_secs);

    // Check cache freshness
    if let Some(contents) = CACHE.read(&path, Some(ttl)) {
        let trimmed = contents.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }

    // Each miss replaces the expired value with a private empty inode.
    // Keep its descriptor open to prevent inode reuse. Never wait on a
    // competing writer or hold the directory lock while running the command.
    let claim = if lock.try_lock().is_ok() {
        let file = tempfile::NamedTempFile::new_in(dir)
            .ok()
            .and_then(|temp| temp.persist(&path).ok());
        let _ = lock.unlock();
        file
    } else {
        None
    };
    let output = run_in_with_timeout(command, timeout, cwd)?;

    // Check ownership and publish under the same lock as reservation and
    // pruning. A later miss supersedes this writer even if it finishes first.
    if let Some(file) = claim
        && lock.try_lock().is_ok()
        && let Ok(ours) = file.metadata()
        && std::fs::symlink_metadata(&path).is_ok_and(|entry| entry.ino() == ours.ino())
        && CACHE.write(&path, &output).is_ok()
    {
        prune(dir);
    }

    Some(output)
}

// Every directory a prompt renders in gets its own cache file, so expired
// entries are removed. The scan runs at most once per interval, and only after
// a cache miss has already run the command.
const PRUNE_INTERVAL: Duration = Duration::from_hours(1);
const PRUNE_MARKER: &str = ".last-prune";

/// Use each entry's own lifetime. Older filenames without a lifetime
/// are no longer read and can be retired after the default interval.
fn prune(dir: &Path) {
    let marker = dir.join(PRUNE_MARKER);
    let now = SystemTime::now();
    if std::fs::symlink_metadata(&marker)
        .is_ok_and(|meta| meta.is_file() && fresh(&meta, now, PRUNE_INTERVAL))
    {
        return;
    }
    // Claim the interval before scanning so concurrent prompts skip it.
    if crate::file_io::publish(&marker, b"").is_err() {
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
        let seconds = path
            .file_stem()
            .and_then(|stem| Path::new(stem).extension())
            .and_then(|value| value.to_str()?.parse().ok())
            .unwrap_or(DEFAULT_CACHE_SECS);
        let ttl = Duration::from_secs(seconds);
        // DirEntry::metadata does not follow symlinks, so only regular files
        // in this directory are removed.
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && !fresh(&meta, now, ttl)
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

// Bound memory independently of the time budget; oversized output is omitted.
const CACHE: TextCache = TextCache {
    limit: MAX_OUTPUT_BYTES as u64,
};
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

fn run_in_with_timeout(command: &str, timeout: Duration, cwd: &Path) -> Option<String> {
    crate::process::shell_output(command, Some(cwd), timeout, MAX_OUTPUT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;
    fn cache_path(command: &str) -> PathBuf {
        cache_path_in(
            Path::new("/cache"),
            command,
            &std::env::current_dir().unwrap(),
            DEFAULT_CACHE_SECS,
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
        let path = cache_path_in(
            &dir,
            "echo cached-test",
            &std::env::current_dir().unwrap(),
            60,
        );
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
        let path = cache_path_in(&dir, command, tmp.path(), 60);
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
    fn late_command_cannot_replace_a_newer_cached_result() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let dir = cwd.join("command");
        let command = r#"v=$(cat value)
            if test "$v" = old; then
                touch ready
                while ! test -f release; do sleep 0.01; done
            fi
            printf %s "$v""#;
        let read = || get_cached_output_in(Some(&dir), command, 60, 10000, cwd);
        std::fs::write(cwd.join("value"), "old").unwrap();
        std::thread::scope(|scope| {
            let first = scope.spawn(read);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cwd.join("ready").exists() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            std::fs::write(cwd.join("value"), "new").unwrap();
            let second = read();
            std::fs::write(cwd.join("release"), "").unwrap();
            assert_eq!(first.join().unwrap().as_deref(), Some("old"));
            assert_eq!(second.as_deref(), Some("new"));
        });
        std::fs::write(cwd.join("value"), "uncached").unwrap();
        assert_eq!(read().as_deref(), Some("new"));
    }

    #[test]
    fn short_command_ttl_does_not_prune_a_live_long_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let dir = cwd.join("command");
        let read = || get_cached_output_in(Some(&dir), "cat value", 86400, 5000, cwd);
        std::fs::write(cwd.join("value"), "cached").unwrap();
        assert_eq!(read().as_deref(), Some("cached"));
        std::fs::write(cwd.join("value"), "rerun").unwrap();
        for entry in std::fs::read_dir(&dir).unwrap() {
            set_age(&entry.unwrap().path(), Duration::from_hours(2));
        }
        assert_eq!(read().as_deref(), Some("cached"));
        let short = get_cached_output_in(Some(&dir), "printf short", 5, 5000, cwd);
        assert_eq!(short.as_deref(), Some("short"));
        assert_eq!(read().as_deref(), Some("cached"));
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

        prune(dir);
        assert!(!stale.exists(), "expired entry must be removed");
        assert!(fresh.exists(), "unexpired entry must be kept");
        assert!(other.exists(), "only cache entries are removed");

        // The marker rate-limits the next scan.
        set_age(&fresh, ttl + Duration::from_secs(1));
        prune(dir);
        assert!(fresh.exists(), "scan must not repeat within the interval");

        set_age(&dir.join(PRUNE_MARKER), PRUNE_INTERVAL);
        prune(dir);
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
        let current = cache_path_in(&dir, "echo current", &std::env::current_dir().unwrap(), 30);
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

        prune(&dir);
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
            Duration::from_secs(30),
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
        let result = get_cached_output(cache_dir().as_deref(), &command, 30, 30_000).unwrap();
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
            Duration::from_secs(30),
        );
        assert!(result.is_none());
    }

    #[test]
    fn command_runs_in_requested_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let result = run_in_with_timeout("pwd", Duration::from_secs(30), tmp.path()).unwrap();
        assert_eq!(result, tmp.path().canonicalize().unwrap().to_string_lossy());
    }
}
