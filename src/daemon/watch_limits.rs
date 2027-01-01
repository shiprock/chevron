//! Partition the native watch pool between metadata and worktrees.
//! Each worktree backend also costs one thread and one native instance.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

// The actor owns one Coverage per GitWatch. Only weak handles cross
// worker queues. Reusing the same pathname cannot revive a retired watch.
pub(super) type Enrollment = Weak<Mutex<Coverage>>;

#[derive(Default)]
pub(super) struct Coverage {
    metadata: Option<Instant>,
    worktree: Option<Instant>,
    pub missing_ignore_parent: bool,
    waiting: Option<Arc<()>>,
}

pub(super) fn covered_before<T: Copy + Ord>(
    metadata: Option<T>,
    worktree: Option<T>,
    scan: T,
) -> bool {
    metadata.is_some_and(|at| at < scan) && worktree.is_some_and(|at| at < scan)
}

impl Coverage {
    pub fn complete(&self) -> bool {
        self.metadata.is_some() && self.worktree.is_some()
    }

    pub fn before(&mut self, scan: Instant) -> Option<Weak<()>> {
        if !covered_before(self.metadata, self.worktree, scan) {
            return None;
        }
        Some(Arc::downgrade(
            self.waiting.get_or_insert_with(|| Arc::new(())),
        ))
    }

    pub fn invalidate(&mut self) {
        self.waiting = None;
    }
}

// Only the worker holding the corresponding native watches can grant
// coverage. Release the grant before removing or replacing the backend.
pub(super) struct Lease {
    pub enrollment: Enrollment,
    side: Side,
}

#[derive(Clone, Copy)]
pub(super) enum Side {
    Metadata,
    Worktree,
    // A watch on the first missing component can still cover the rules.
    MissingIgnoreParent { covered: bool },
}

impl Lease {
    pub fn start(enrollment: &Enrollment, side: Side) -> Option<Self> {
        let lease = Self {
            enrollment: enrollment.clone(),
            side,
        };
        lease.update(Some(Instant::now()))?;
        Some(lease)
    }

    fn update(&self, since: Option<Instant>) -> Option<()> {
        let owner = self.enrollment.upgrade()?;
        let mut coverage = owner.lock().unwrap_or_else(PoisonError::into_inner);
        coverage.invalidate();
        match self.side {
            Side::Metadata => coverage.metadata = since,
            Side::Worktree => coverage.worktree = since,
            Side::MissingIgnoreParent { covered } => {
                coverage.missing_ignore_parent = since.is_some();
                coverage.worktree = since.filter(|_| covered);
            }
        }
        Some(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.update(None);
    }
}

/// Only trust known local filesystems. Network and unknown mounts
/// can still be queried normally by an interactive prompt.
pub(super) fn local_filesystem(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: path is NUL-terminated and stat points to writable storage.
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: a successful statfs initialized the structure.
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_os = "macos")]
    {
        stat.f_flags & u32::try_from(libc::MNT_LOCAL).unwrap_or_default() != 0
    }
    #[cfg(target_os = "linux")]
    {
        matches!(
            stat.f_type,
            libc::EXT4_SUPER_MAGIC
                | libc::BTRFS_SUPER_MAGIC
                | libc::XFS_SUPER_MAGIC
                | libc::TMPFS_MAGIC
                | libc::OVERLAYFS_SUPER_MAGIC
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stat;
        false
    }
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub metadata: usize,
    pub directories: usize,
    pub instances: usize,
    pub repositories: usize,
}

fn file_limit() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is writable for the duration of getrlimit.
    (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0).then_some(limit)
}

// Only the standalone daemon owns the process limit. Read it back when
// budgeting so a refused increase never grants extra watches.
#[cfg(target_os = "macos")]
pub(super) fn raise_daemon_limit() {
    if let Some(mut limit) = file_limit() {
        let target = limit.rlim_max.min(8192);
        if target > limit.rlim_cur {
            limit.rlim_cur = target;
            // SAFETY: the hard limit is unchanged and limit is initialized.
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
        }
    }
}

impl Limits {
    pub fn current() -> Self {
        let files = file_limit().map_or(256, |limit| {
            usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
        });
        if cfg!(target_os = "macos") {
            // notify allows soft-limit / 12 paths. Leave room for stream
            // replacement and two paths per tree (root and external excludes).
            Self::partition(files / 24, files / 8, true)
        } else {
            let sysctl = |name: &str, fallback| {
                crate::file_io::read_text(format!("/proc/sys/fs/inotify/{name}"), 64)
                    .ok()
                    .and_then(|text| text.trim().parse::<usize>().ok())
                    .unwrap_or(fallback)
            };
            let paths = sysctl("max_user_watches", 8192) / 8;
            let instances = sysctl("max_user_instances", 128) / 4;
            Self::partition(
                paths.min(32_768),
                instances.saturating_sub(1).min(files / 8),
                false,
            )
        }
    }

    fn partition(paths: usize, instances: usize, recursive: bool) -> Self {
        let metadata = if recursive { paths / 2 } else { paths / 4 };
        let directories = paths - metadata;
        let trees = if recursive {
            directories / 2
        } else {
            directories
        };
        Self {
            metadata,
            directories,
            instances: instances.min(trees).min(128),
            // Keep the logical cache usable even without native capacity.
            repositories: (metadata / if recursive { 2 } else { 8 }).clamp(8, 512),
        }
    }
}

// Linux recursive watches can grow without bound after enrollment. Watch
// explicit directories breadth first, reserving roots before descendants.
// Object contents do not determine which refs or index Git will report.
pub(super) struct MetadataPlan {
    pub paths: HashSet<PathBuf>,
    pub complete: HashSet<PathBuf>,
}

pub(super) fn metadata_plan(
    roots: &HashSet<PathBuf>,
    limit: usize,
    recursive: bool,
) -> MetadataPlan {
    let mut sorted: Vec<_> = roots.iter().cloned().collect();
    sorted.sort();
    sorted.truncate(limit);
    let mut paths: HashSet<_> = sorted.iter().cloned().collect();
    let mut complete = paths.clone();
    if !recursive {
        let mut pending: VecDeque<_> = sorted.iter().map(|root| (root, root.clone())).collect();
        while let Some((root, dir)) = pending.pop_front() {
            if paths.len() >= limit {
                complete.remove(root);
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                complete.remove(root);
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    complete.remove(root);
                    continue;
                };
                if root == &dir
                    && (entry.file_name() == "objects" || entry.file_name() == "worktrees")
                {
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    complete.remove(root);
                    continue;
                };
                if kind.is_dir() && paths.insert(entry.path()) {
                    pending.push_back((root, entry.path()));
                    if paths.len() == limit {
                        complete.remove(root);
                        break;
                    }
                }
            }
        }
    }
    MetadataPlan { paths, complete }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_respect_paths_and_instances() {
        for paths in 0..1024 {
            for recursive in [false, true] {
                let limits = Limits::partition(paths, 19, recursive);
                assert_eq!(limits.metadata + limits.directories, paths);
                assert!(limits.instances <= 19);
                assert!(limits.instances * if recursive { 2 } else { 1 } <= limits.directories);
            }
        }
        assert!(Limits::partition(341, 100, true).repositories > 64);
    }

    #[test]
    fn metadata_reserves_roots_and_skips_objects_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [a.join("objects/pack"), a.join("refs/heads"), b.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&b, a.join("link")).unwrap();
        let roots = HashSet::from([a.clone(), b]);
        assert_eq!(metadata_plan(&roots, 2, false).paths, roots);
        assert_eq!(metadata_plan(&roots, 10, true).paths, roots);
        let limited = metadata_plan(&roots, 3, false);
        assert_eq!(limited.paths.len(), 3);
        assert!(limited.paths.contains(&a.join("refs")));
        assert!(!limited.complete.contains(&a));
        let full = metadata_plan(&roots, 10, false);
        assert_eq!(full.paths.len(), 4);
        assert_eq!(full.complete, roots);
    }
}
