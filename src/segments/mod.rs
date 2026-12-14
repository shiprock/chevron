pub mod aws;
pub mod character;
pub mod cmd_duration;
pub mod custom_command;
pub mod git;
pub mod hostname;
pub mod jobs;
pub mod k8s;
pub mod nix_shell;
pub mod node;
pub mod path;
pub mod prompt;
pub mod python;
pub mod registry;
pub mod reset;
pub mod rust_toolchain;
pub mod status;
pub mod tmux_title;
pub mod username;
pub mod venv;

use std::path::{Path, PathBuf};

fn read_version_file(path: &Path) -> Option<String> {
    crate::file_io::read_text(path, 64 * 1024).ok()
}

/// Walk up from `start` looking for `filename`. Returns the path to the file
/// if found within `max_depth` parent directories.
pub(crate) fn find_ancestor_file(start: &str, filename: &str, max_depth: usize) -> Option<PathBuf> {
    let mut dir = PathBuf::from(start);
    for _ in 0..=max_depth {
        let candidate = dir.join(filename);
        if candidate.exists() {
            return Some(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod testutil {
    use git2::Repository;

    #[test]
    fn version_files_allow_regular_symlink_targets_and_bound_reads() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("version");
        let link = dir.path().join(".node-version");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::write(&target, "22").unwrap();
        assert_eq!(super::read_version_file(&link).as_deref(), Some("22"));
        std::fs::write(target, vec![b'x'; 65537]).unwrap();
        assert!(super::read_version_file(&link).is_none());
    }

    pub fn init_repo(dir: &std::path::Path) -> Repository {
        let repo = Repository::init(dir).expect("failed to init repo");
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test").unwrap();
        config.set_str("user.email", "test@test.com").unwrap();

        {
            let sig = repo.signature().unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }

        repo
    }

    /// Give HEAD's branch an `origin` upstream at the current commit, then
    /// commit once more so the branch is one ahead. Returns the upstream ref
    /// name and the local commit, which `push_to` publishes.
    pub fn one_ahead_of_upstream(repo: &Repository) -> (String, git2::Oid) {
        let head = repo.head().unwrap();
        let branch = head.shorthand().unwrap().to_string();
        let base = repo.find_commit(head.target().unwrap()).unwrap();
        let upstream = format!("refs/remotes/origin/{branch}");
        repo.remote("origin", "https://example.invalid/repo.git")
            .unwrap();
        repo.reference(&upstream, base.id(), true, "fetch").unwrap();
        let mut config = repo.config().unwrap();
        config
            .set_str(&format!("branch.{branch}.remote"), "origin")
            .unwrap();
        config
            .set_str(
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{branch}"),
            )
            .unwrap();
        let sig = repo.signature().unwrap();
        let local = repo
            .commit(
                Some("HEAD"),
                &sig,
                &sig,
                "local",
                &base.tree().unwrap(),
                &[&base],
            )
            .unwrap();
        (upstream, local)
    }

    /// Move the upstream ref the way `git push` does.
    pub fn push_to(repo: &Repository, upstream: &str, commit: git2::Oid) {
        repo.reference(upstream, commit, true, "push").unwrap();
    }
}
