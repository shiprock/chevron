//! Directories only this user may reach.
//!
//! The daemon's runtime directory defaults to `/tmp/chevrond-<uid>` when
//! `XDG_RUNTIME_DIR` is unset, and the retired prompt cache lived under
//! `/tmp/chevron-<uid>`. Both names are predictable, so another local user
//! can create them first: a socket planted there receives every command
//! line the shell hooks publish, and a file planted there is read back as
//! ours. Nothing may be connected to, locked, read or written under such a
//! directory until it has been checked here.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Why a directory cannot be trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Nothing exists at the path.
    Absent,
    /// The path is a symlink or not a directory, belongs to another user,
    /// or grants group or other permissions. The message names the path and
    /// the problem.
    Unsafe(String),
    /// The path could not be inspected or created.
    Failed(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("directory does not exist"),
            Self::Unsafe(reason) | Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl From<Refusal> for io::Error {
    fn from(refusal: Refusal) -> Self {
        let kind = match refusal {
            Refusal::Absent => io::ErrorKind::NotFound,
            Refusal::Unsafe(_) => io::ErrorKind::PermissionDenied,
            Refusal::Failed(_) => io::ErrorKind::Other,
        };
        Self::new(kind, refusal.to_string())
    }
}

/// Open `path` as a directory owned by the effective user with no group or
/// other permission bits. The open uses `O_NOFOLLOW`, so a symlink in the
/// final component is refused rather than followed, and the checks run on
/// the opened descriptor.
///
/// # Errors
///
/// [`Refusal::Absent`] when nothing is there, [`Refusal::Unsafe`] when the
/// directory fails a check, [`Refusal::Failed`] for any other error.
pub fn open(path: &Path) -> Result<File, Refusal> {
    let (handle, mode) = open_owned(path, effective_uid())?;
    if mode & 0o077 != 0 {
        return Err(Refusal::Unsafe(format!(
            "{} is accessible to other users (mode {mode:04o})",
            path.display()
        )));
    }
    Ok(handle)
}

/// Create `path` with mode 0700 when it is missing, or take over the
/// existing directory when it is this user's and nobody else can write to
/// it: only then can nothing in it have been placed by another user. Its
/// remaining group and other bits are cleared through the descriptor, as
/// for a directory an older release or another command created with the
/// default umask. Missing parents are created with the default mode; only
/// the final component has to be private.
///
/// # Errors
///
/// [`Refusal::Unsafe`] for a symlink, a non-directory, another user's
/// directory or one that group or others can write; [`Refusal::Failed`]
/// when the directory cannot be created or re-permissioned.
pub fn ensure(path: &Path) -> Result<File, Refusal> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| Refusal::Failed(format!("create {}: {e}", parent.display())))?;
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Refusal::Failed(format!("create {}: {e}", path.display()))),
    }
    let (handle, mode) = open_owned(path, effective_uid())?;
    if mode & 0o022 != 0 {
        return Err(Refusal::Unsafe(format!(
            "{} is writable by other users (mode {mode:04o})",
            path.display()
        )));
    }
    if mode & 0o077 != 0 {
        handle
            .set_permissions(fs::Permissions::from_mode(mode & 0o7700))
            .map_err(|e| Refusal::Failed(format!("chmod {}: {e}", path.display())))?;
    }
    Ok(handle)
}

/// Open `path` without following a final symlink and check that it is a
/// directory owned by `uid`. Returns the descriptor and its permission bits.
fn open_owned(path: &Path, uid: u32) -> Result<(File, u32), Refusal> {
    let handle = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Refusal::Absent),
        // Linux reports a final symlink under O_DIRECTORY as ENOTDIR.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            let symlink = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
            return Err(Refusal::Unsafe(if symlink {
                format!(
                    "{} is a symlink where a directory is expected",
                    path.display()
                )
            } else {
                format!("{} is not a directory", path.display())
            }));
        }
        Err(e) => return Err(Refusal::Failed(format!("open {}: {e}", path.display()))),
    };
    let meta = handle
        .metadata()
        .map_err(|e| Refusal::Failed(format!("stat {}: {e}", path.display())))?;
    if !meta.is_dir() {
        return Err(Refusal::Unsafe(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    if meta.uid() != uid {
        return Err(Refusal::Unsafe(format!(
            "{} is owned by uid {}, not by you",
            path.display(),
            meta.uid()
        )));
    }
    Ok((handle, meta.mode() & 0o7777))
}

pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid() has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn dir_with_mode(root: &Path, mode: u32) -> std::path::PathBuf {
        let dir = root.join("private");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        dir
    }

    fn unsafe_reason(result: Result<File, Refusal>) -> String {
        match result {
            Err(Refusal::Unsafe(reason)) => reason,
            other => panic!("expected Unsafe, got {other:?}"),
        }
    }

    #[test]
    fn accepts_an_owned_owner_only_directory() {
        let root = TempDir::new().unwrap();
        let dir = dir_with_mode(root.path(), 0o700);
        open(&dir).unwrap();
        ensure(&dir).unwrap();
    }

    #[test]
    fn missing_directory_is_absent() {
        let root = TempDir::new().unwrap();
        assert_eq!(
            open(&root.path().join("nope")).unwrap_err(),
            Refusal::Absent
        );
    }

    #[test]
    fn refuses_group_or_world_access() {
        for mode in [0o777, 0o755, 0o750, 0o720, 0o701] {
            let root = TempDir::new().unwrap();
            let dir = dir_with_mode(root.path(), mode);
            let reason = unsafe_reason(open(&dir));
            assert!(reason.contains("accessible to other users"), "{reason}");
        }
    }

    #[test]
    fn ensure_refuses_a_directory_others_can_write() {
        for mode in [0o777, 0o770, 0o720, 0o702, 0o1777] {
            let root = TempDir::new().unwrap();
            let dir = dir_with_mode(root.path(), mode);
            let reason = unsafe_reason(ensure(&dir));
            assert!(reason.contains("writable by other users"), "{reason}");
            let left = fs::metadata(&dir).unwrap().mode() & 0o7777;
            assert_eq!(left, mode, "a refused directory is left as found");
        }
    }

    #[test]
    fn ensure_makes_an_owned_read_only_shared_directory_private() {
        for mode in [0o755, 0o750, 0o701] {
            let root = TempDir::new().unwrap();
            let dir = dir_with_mode(root.path(), mode);
            ensure(&dir).unwrap();
            assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
            open(&dir).unwrap();
        }
    }

    #[test]
    fn refuses_a_symlink_even_to_a_private_directory() {
        let root = TempDir::new().unwrap();
        let real = dir_with_mode(root.path(), 0o700);
        let link = root.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(unsafe_reason(open(&link)).contains("symlink"));
        assert!(unsafe_reason(ensure(&link)).contains("symlink"));
        let dangling = root.path().join("dangling");
        symlink(root.path().join("missing"), &dangling).unwrap();
        assert!(unsafe_reason(ensure(&dangling)).contains("symlink"));
        assert!(!root.path().join("missing").exists());
    }

    #[test]
    fn refuses_a_file() {
        let root = TempDir::new().unwrap();
        let file = root.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(unsafe_reason(open(&file)).contains("not a directory"));
    }

    /// A directory owned by someone else cannot be made without privilege;
    /// checking an owned one against a different uid exercises the same
    /// comparison.
    #[test]
    fn refuses_another_users_directory() {
        let root = TempDir::new().unwrap();
        let dir = dir_with_mode(root.path(), 0o700);
        let other = effective_uid().wrapping_add(1);
        match open_owned(&dir, other) {
            Err(Refusal::Unsafe(reason)) => assert!(reason.contains("not by you"), "{reason}"),
            other => panic!("expected Unsafe, got {other:?}"),
        }
    }

    #[test]
    fn ensure_creates_the_final_component_owner_only() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("a").join("b");
        ensure(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    }
}
