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

/// Version files may be symlinks. Check the opened descriptor so a
/// replacement between lookup and open cannot block the foreground prompt.
fn read_version_file(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    const LIMIT: u64 = 64 * 1024;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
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
}
