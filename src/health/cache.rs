use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::config::env_dir;

/// Cache directory for health check results.
/// Honors `CHEVRON_HEALTH_CACHE` (for tests), then `XDG_CACHE_HOME`, then
/// `$HOME/.cache`. `None` when none of them names a directory: never a
/// path relative to the working directory, whose `chevron/health` files
/// would then be read back as check results.
fn cache_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CHEVRON_HEALTH_CACHE") {
        return Some(PathBuf::from(p));
    }
    let base = env_dir("XDG_CACHE_HOME").or_else(|| Some(env_dir("HOME")?.join(".cache")))?;
    Some(base.join("chevron").join("health"))
}

/// Read the cached value for `key` if it exists and is younger than `ttl`.
pub fn read(key: &str, ttl: Duration) -> Option<String> {
    let path = cache_dir()?.join(key);
    let file = crate::file_io::open_owned(&path).ok()?;
    let meta = file.metadata().ok()?;
    let mtime = meta.modified().ok()?;
    let age = SystemTime::now().duration_since(mtime).ok()?;
    if age > ttl {
        return None;
    }
    crate::file_io::text(file, 1024 * 1024).ok()
}

/// Write `value` to the cache under `key`. Best-effort; failures are silent.
pub fn write(key: &str, value: &str) {
    let Some(dir) = cache_dir() else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = crate::file_io::publish(&dir.join(key), value.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::{read, write};
    use serial_test::serial;
    use std::time::Duration;
    use tempfile::TempDir;

    fn with_cache<F: FnOnce()>(f: F) {
        let tmp = TempDir::new().unwrap();
        // SAFETY: tests are serialized; env var is the cache root override.
        unsafe { std::env::set_var("CHEVRON_HEALTH_CACHE", tmp.path()) };
        f();
        unsafe { std::env::remove_var("CHEVRON_HEALTH_CACHE") };
    }

    #[test]
    #[serial]
    fn write_then_read_roundtrip() {
        with_cache(|| {
            write("foo", "bar");
            let got = read("foo", Duration::from_mins(1));
            assert_eq!(got.as_deref(), Some("bar"));
        });
    }

    #[test]
    #[serial]
    fn read_missing_returns_none() {
        with_cache(|| {
            let got = read("nope", Duration::from_mins(1));
            assert!(got.is_none());
        });
    }

    #[test]
    #[serial]
    fn read_returns_none_when_zero_ttl() {
        with_cache(|| {
            write("foo", "bar");
            // Sleep 10ms then read with 1ms TTL: should be stale.
            std::thread::sleep(Duration::from_millis(10));
            let got = read("foo", Duration::from_millis(1));
            assert!(got.is_none());
        });
    }
}
