//! Storage shared by file-backed probes. Each probe owns its key, format,
//! freshness policy and choice of whether stale data is usable.
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::{config::env_dir, file_io};

pub(crate) fn root() -> Option<PathBuf> {
    let base = env_dir("XDG_CACHE_HOME").or_else(|| Some(env_dir("HOME")?.join(".cache")))?;
    Some(base.join("chevron"))
}

/// Missing and future timestamps cannot establish freshness.
pub(crate) fn fresh(meta: &std::fs::Metadata, now: SystemTime, ttl: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age < ttl)
}

pub(crate) struct TextCache {
    pub(crate) limit: u64,
}

impl TextCache {
    /// Multi-entry files (weather) check timestamps inside the payload.
    pub(crate) fn read(&self, path: &Path, ttl: Option<Duration>) -> Option<String> {
        let file = file_io::open_owned(path).ok()?;
        if let Some(ttl) = ttl
            && !fresh(&file.metadata().ok()?, SystemTime::now(), ttl)
        {
            return None;
        }
        file_io::text(file, self.limit).ok()
    }

    /// Never replace a readable entry with one we cannot read back.
    pub(crate) fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        if value.len() as u64 > self.limit {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        std::fs::create_dir_all(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        file_io::publish(path, value.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_and_size_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache");
        let cache = TextCache { limit: 3 };
        cache.write(&path, "abc").unwrap();
        assert!(cache.write(&path, "abcd").is_err());
        assert_eq!(cache.read(&path, None).as_deref(), Some("abc"));
        let meta = path.metadata().unwrap();
        let then = meta.modified().unwrap();
        let ttl = Duration::from_secs(1);
        assert!(!fresh(&meta, then - ttl, ttl));
        assert!(fresh(&meta, then, ttl));
        assert!(!fresh(&meta, then + ttl, ttl));
        assert!(!fresh(&meta, then, Duration::ZERO));
    }
}
