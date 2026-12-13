use std::path::PathBuf;
use std::time::Duration;

use crate::cache::TextCache;
use crate::config::env_dir;

const CACHE: TextCache = TextCache { limit: 1024 * 1024 };

/// Cache directory for health check results.
/// Honors `CHEVRON_HEALTH_CACHE` (for tests), then `XDG_CACHE_HOME`, then
/// `$HOME/.cache`. `None` when none of them names a directory: never a
/// path relative to the working directory, whose `chevron/health` files
/// would then be read back as check results.
fn cache_dir() -> Option<PathBuf> {
    env_dir("CHEVRON_HEALTH_CACHE").or_else(|| Some(crate::cache::root()?.join("health")))
}

pub fn read(key: &str, ttl: Duration) -> Option<String> {
    CACHE.read(&cache_dir()?.join(key), Some(ttl))
}

pub fn write(key: &str, value: &str) {
    if let Some(dir) = cache_dir() {
        let _ = CACHE.write(&dir.join(key), value);
    }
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
    fn ignores_empty_or_relative_overrides() {
        let old = std::env::var_os("CHEVRON_HEALTH_CACHE");
        for invalid in ["", "relative"] {
            unsafe { std::env::set_var("CHEVRON_HEALTH_CACHE", invalid) };
            assert_eq!(
                super::cache_dir(),
                crate::cache::root().map(|p| p.join("health"))
            );
        }
        unsafe {
            if let Some(old) = old {
                std::env::set_var("CHEVRON_HEALTH_CACHE", old);
            } else {
                std::env::remove_var("CHEVRON_HEALTH_CACHE");
            }
        }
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
            let got = read("foo", Duration::ZERO);
            assert!(got.is_none());
        });
    }
}
