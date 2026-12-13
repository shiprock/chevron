//! Whole-file reads for configuration, cache entries and local records.
//! `O_NONBLOCK` prevents waiting for a FIFO writer. It cannot impose a
//! deadline on filesystem lookup or I/O to a stalled network mount.
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(crate) const CONFIG_LIMIT: u64 = 1024 * 1024;

fn open(path: &Path, owned: bool) -> io::Result<File> {
    let flags = libc::O_NONBLOCK | libc::O_NOCTTY | if owned { libc::O_NOFOLLOW } else { 0 };
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    // Inspect the descriptor we actually read, even if the pathname changes.
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    if owned && meta.uid() != crate::private_dir::effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected file owner",
        ));
    }
    Ok(file)
}

/// Cache and state files must belong to us and must not be symlinks.
pub(crate) fn open_owned(path: &Path) -> io::Result<File> {
    open(path, true)
}

pub(crate) fn bytes(file: File, limit: u64) -> io::Result<Vec<u8>> {
    // Also bound the read itself: procfs reports zero and files can grow.
    if file.metadata()?.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds read limit",
        ));
    }
    let mut data = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds read limit",
        ));
    }
    Ok(data)
}

pub(crate) fn text(file: File, limit: u64) -> io::Result<String> {
    String::from_utf8(bytes(file, limit)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub(crate) fn read_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    bytes(open(path, false)?, limit)
}

/// User configuration can be symlinked, including by Home Manager.
pub(crate) fn read_text(path: impl AsRef<Path>, limit: u64) -> io::Result<String> {
    text(open(path.as_ref(), false)?, limit)
}

#[cfg(any(feature = "daemon", feature = "weather", test))]
pub(crate) fn read_owned(path: &Path, limit: u64) -> io::Result<String> {
    text(open_owned(path)?, limit)
}

/// Publish in one rename without opening an existing FIFO or symlink for writing.
pub(crate) fn publish(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(data)?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn reads_are_bounded_and_use_the_checked_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("file");
        std::fs::write(&p, "x").unwrap();
        let file = open_owned(&p).unwrap();
        std::fs::write(&p, "abc").unwrap();
        assert!(text(file, 2).is_err());
        let file = open_owned(&p).unwrap();
        publish(&p, &[0xff]).unwrap();
        assert_eq!(text(file, 3).unwrap(), "abc");
        assert!(read_text(&p, 3).is_err());
        assert!(read_text(tmp.path(), 3).is_err());
    }

    #[test]
    fn symlinks_allowed_only_for_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("link");
        let target = tmp.path().join("target");
        symlink(&target, &link).unwrap();
        assert_eq!(
            read_text(&link, 3).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::write(&target, "abc").unwrap();
        assert_eq!(read_text(&link, 3).unwrap(), "abc");
        assert!(read_owned(&link, 3).is_err());
        publish(&link, b"new").unwrap();
        assert_eq!(read_owned(&link, 3).unwrap(), "new");
        assert_eq!(read_text(&target, 3).unwrap(), "abc");
    }
}
