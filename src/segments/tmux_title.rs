use crate::color::{BRANCH_ICON, PENCIL_ICON};
use crate::segments::git::RepoStatus;

/// Double each `#` so a name reads as written in a tmux format. The shell
/// hooks pass the title to `rename-window`, which expands its argument as a
/// format: there `#{...}` inserts tmux data, `#(...)` runs a shell command
/// and `#[...]` sets a style, while `##` stands for one `#`. A status line
/// drawing the window name, or the output of `#(chevron tmux-title)`, also
/// shows `##` as `#`.
fn tmux_literal(name: &str) -> String {
    name.replace('#', "##")
}

/// Render tmux title from a pre-computed [`RepoStatus`], avoiding redundant
/// repo discovery. Used by the prompt path which has already computed status
/// for the git segment and stashes it in `PromptContext::repo_status`.
#[must_use]
pub fn render_from_status(home: &str, pwd: &str, status: Option<&RepoStatus>) -> String {
    if pwd == home {
        return "\u{1F3E0} ~".to_string();
    }

    let dir_name = std::path::Path::new(pwd)
        .file_name()
        .map_or_else(|| pwd.to_string(), |n| n.to_string_lossy().to_string());

    let Some(s) = status else {
        return format!("\u{1F4C1} {}", tmux_literal(&dir_name));
    };

    let (repo, branch) = (tmux_literal(&s.repo_name), tmux_literal(&s.branch));
    if s.is_dirty() {
        format!(
            "#[fg=colour174]{BRANCH_ICON}#[default] {repo} {branch} #[fg=colour245]{PENCIL_ICON}#[default]"
        )
    } else {
        format!("#[fg=colour117]{BRANCH_ICON}#[default] {repo} {branch}")
    }
}

/// Standalone entry for the `chevron tmux-title` subcommand. Goes through
/// [`crate::daemon::status_for_cwd`] so it shares the daemon's cached
/// view with the prompt's git segment — the two can't disagree about
/// dirtiness even when computed in separate processes.
#[must_use]
pub fn render(home: &str, pwd: &str) -> String {
    if pwd == home {
        return "\u{1F3E0} ~".to_string();
    }
    let status = crate::daemon::status_for_cwd(std::path::Path::new(pwd));
    render_from_status(home, pwd, status.as_ref())
}

#[cfg(test)]
mod tests {
    use super::{render, render_from_status};
    use crate::color::{BRANCH_ICON, PENCIL_ICON};
    use crate::segments::git::RepoStatus;
    use crate::segments::testutil::init_repo;
    use std::fs;
    use tempfile::TempDir;

    fn clean_status(repo_name: &str, branch: &str) -> RepoStatus {
        RepoStatus {
            repo_name: repo_name.to_string(),
            branch: branch.to_string(),
            detached: false,
            state: None,
            staged: 0,
            modified: 0,
            untracked: 0,
            conflicted: 0,
            ahead: 0,
            behind: 0,
            stashed: 0,
        }
    }

    // ── Snapshot tests ──────────────────────────────────────────────────
    // Lock down the tmux title format for representative scenarios. Snapshots
    // live in src/segments/snapshots/. Regenerate with `cargo insta accept`
    // after intentional format changes.

    #[test]
    fn snap_clean_repo() {
        insta::assert_snapshot!(render_from_status(
            "/home/user",
            "/home/user/src/chevron",
            Some(&clean_status("chevron", "master"))
        ));
    }

    #[test]
    fn snap_dirty_repo() {
        let s = RepoStatus {
            modified: 1,
            ..clean_status("chevron", "feature/refactor")
        };
        insta::assert_snapshot!(render_from_status(
            "/home/user",
            "/home/user/src/chevron",
            Some(&s)
        ));
    }

    #[test]
    fn snap_home_no_repo() {
        insta::assert_snapshot!(render_from_status("/home/user", "/home/user", None));
    }

    #[test]
    fn snap_non_repo_directory() {
        insta::assert_snapshot!(render_from_status("/home/user", "/tmp/scratch", None));
    }

    /// rename-window expands the title as a tmux format, so a `#` in a
    /// directory, repo or branch name must not start a format sequence: a
    /// directory named `#(cmd)` would otherwise run `cmd` (chevron-rhn).
    #[test]
    fn names_are_literal_in_tmux_formats() {
        let out = render_from_status("/home/user", "/tmp/#(touch x)#{pane_id}#[bg=red]##", None);
        assert_eq!(out, "\u{1F4C1} ##(touch x)##{pane_id}##[bg=red]####");
        let s = RepoStatus {
            modified: 1,
            ..clean_status("#S#W", "#(id)")
        };
        let out = render_from_status("/home/user", "/home/user/src", Some(&s));
        assert_eq!(
            out,
            format!(
                "#[fg=colour174]{BRANCH_ICON}#[default] ##S##W ##(id) #[fg=colour245]{PENCIL_ICON}#[default]"
            )
        );
    }

    #[test]
    fn home_directory() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().to_string_lossy().to_string();
        let out = render(&home, &home);
        assert!(out.contains('\u{1F3E0}'), "expected house emoji");
        assert!(out.contains('~'));
    }

    #[test]
    fn non_repo_directory() {
        let tmp = TempDir::new().unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        let out = render("/nonexistent", &pwd);
        assert!(out.contains('\u{1F4C1}'), "expected folder emoji");
    }

    #[test]
    fn clean_repo() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let pwd = tmp.path().to_string_lossy().to_string();

        let out = render("/nonexistent", &pwd);
        assert!(
            out.contains("#[fg=colour117]"),
            "expected blue branch in: {out}"
        );
        assert!(out.contains(BRANCH_ICON));
        assert!(
            !out.contains(PENCIL_ICON),
            "clean repo should not have pencil"
        );
    }

    #[test]
    fn dirty_repo() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        fs::write(tmp.path().join("dirty.txt"), "x").unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();

        let out = render("/nonexistent", &pwd);
        assert!(
            out.contains("#[fg=colour174]"),
            "expected pink branch in: {out}"
        );
        assert!(out.contains(PENCIL_ICON), "dirty repo should have pencil");
    }

    // ── render_from_status tests ────────────────────────────────────────

    #[test]
    fn render_from_status_home_returns_house() {
        let home = "/home/user";
        let out = render_from_status(home, home, None);
        assert!(out.contains('\u{1F3E0}'), "expected house emoji");
        assert!(out.contains('~'));
    }

    #[test]
    fn render_from_status_no_status_returns_folder() {
        let tmp = TempDir::new().unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        let out = render_from_status("/nonexistent", &pwd, None);
        assert!(out.contains('\u{1F4C1}'), "expected folder emoji in: {out}");
    }

    #[test]
    fn render_from_status_clean_repo_is_blue() {
        let s = clean_status("myrepo", "main");
        let out = render_from_status("/home/user", "/home/user/src", Some(&s));
        assert!(
            out.contains("#[fg=colour117]"),
            "expected blue branch in: {out}"
        );
        assert!(out.contains("myrepo"), "expected repo name in: {out}");
        assert!(out.contains("main"), "expected branch in: {out}");
        assert!(
            !out.contains(PENCIL_ICON),
            "clean repo should not have pencil icon"
        );
    }

    #[test]
    fn render_from_status_dirty_repo_is_pink_with_pencil() {
        let s = RepoStatus {
            modified: 1,
            ..clean_status("myrepo", "feature")
        };
        let out = render_from_status("/home/user", "/home/user/src", Some(&s));
        assert!(
            out.contains("#[fg=colour174]"),
            "expected pink branch in: {out}"
        );
        assert!(
            out.contains(PENCIL_ICON),
            "dirty repo should have pencil icon"
        );
        assert!(out.contains("feature"), "expected branch name in: {out}");
        assert!(out.contains(BRANCH_ICON), "expected branch icon in: {out}");
    }
}
