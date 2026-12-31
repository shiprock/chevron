//! Partition the native watch pool between metadata and worktrees.
//! Each worktree backend also costs one thread and one native instance.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;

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
pub(super) fn metadata_plan(
    roots: &HashSet<PathBuf>,
    limit: usize,
    recursive: bool,
) -> HashSet<PathBuf> {
    let mut sorted: Vec<_> = roots.iter().cloned().collect();
    sorted.sort();
    sorted.truncate(limit);
    let mut plan: HashSet<_> = sorted.iter().cloned().collect();
    if recursive {
        return plan;
    }
    let mut pending = VecDeque::from(sorted);
    while let Some(dir) = pending.pop_front() {
        if plan.len() >= limit {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if roots.contains(&dir)
                && (entry.file_name() == "objects" || entry.file_name() == "worktrees")
            {
                continue;
            }
            if entry.file_type().is_ok_and(|ty| ty.is_dir()) && plan.insert(entry.path()) {
                if plan.len() == limit {
                    return plan;
                }
                pending.push_back(entry.path());
            }
        }
    }
    plan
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
        assert_eq!(metadata_plan(&roots, 2, false), roots);
        assert_eq!(metadata_plan(&roots, 10, true), roots);
        let limited = metadata_plan(&roots, 3, false);
        assert_eq!(limited.len(), 3);
        assert!(limited.contains(&a.join("refs")));
        assert_eq!(metadata_plan(&roots, 10, false).len(), 4);
    }
}
