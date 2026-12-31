use std::fmt::Write;

use git2::{AttrCheckFlags, Repository, StatusOptions, StatusShow};

use crate::color::{ARROW, BRANCH_ICON, RST, arrow, bg, fg};

/// In-flight repository state (rebase, merge, cherry-pick, bisect).
/// Rendered as a yellow chip immediately after the branch when dirty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OpState {
    Rebasing,
    Merging,
    #[serde(rename = "cherry")]
    CherryPick,
    Bisect,
}

impl OpState {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Rebasing => "REBASING",
            Self::Merging => "MERGING",
            Self::CherryPick => "CHERRY",
            Self::Bisect => "BISECT",
        }
    }
}

/// Complete snapshot of the data the git segment renders: repo identity,
/// current branch (named or detached SHA), in-flight git operation, and
/// staged / modified / untracked / conflicted / ahead / behind / stashed
/// counts. Produced in a single libgit2 pass by [`RepoStatus::compute`].
///
/// The renderer [`render_segment`] is pure over this struct — no I/O at
/// render time. This is the data type the chevrond daemon caches and
/// serves in later phases; the inline-fallback path and daemon path both
/// produce `RepoStatus` from identical code, so they cannot drift.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct RepoStatus {
    pub repo_name: String,
    /// Either the branch shorthand ("master", "feature/foo"), the 7-char
    /// detached HEAD SHA, or the literal "HEAD" if neither is resolvable.
    pub branch: String,
    pub detached: bool,
    #[serde(rename = "operation", skip_serializing_if = "Option::is_none")]
    pub state: Option<OpState>,
    pub staged: u32,
    pub modified: u32,
    pub untracked: u32,
    pub conflicted: u32,
    pub ahead: u32,
    pub behind: u32,
    pub stashed: u32,
}

impl RepoStatus {
    /// Discard a scan if HEAD changes between its initial and final samples.
    pub(crate) fn compute_stable(repo: &mut Repository) -> Option<Self> {
        Self::scan_with_head_check(repo, Self::try_compute)
    }

    fn scan_with_head_check(
        repo: &mut Repository,
        scan: impl FnOnce(&mut Repository) -> Option<Self>,
    ) -> Option<Self> {
        let before = head_identity(repo)?;
        let status = scan(repo)?;
        (head_identity(repo)? == before).then_some(status)
    }

    /// Resolve the branch and repository name without scanning the index or worktree.
    pub(crate) fn branch_only(repo: &Repository) -> Self {
        let (branch, detached) = branch_info(repo);
        Self {
            repo_name: repo_short_name(repo),
            branch,
            detached,
            ..Self::default()
        }
    }

    /// Best-effort status, retaining just the branch if the index cannot
    /// be read. Use `try_compute` when the distinction from clean matters.
    #[must_use]
    pub fn compute(repo: &mut Repository) -> Self {
        Self::try_compute(repo).unwrap_or_else(|| Self::branch_only(repo))
    }

    /// A failed worktree scan must never be cached as a clean snapshot.
    #[must_use]
    pub fn try_compute(repo: &mut Repository) -> Option<Self> {
        let head = Self::branch_only(repo);
        let state = op_state(repo);
        let (staged, modified, untracked, conflicted) = status_counts(repo)?;
        let (ahead, behind) = ahead_behind(repo);
        let stashed = stash_count(repo);
        Some(Self {
            state,
            staged,
            modified,
            untracked,
            conflicted,
            ahead,
            behind,
            stashed,
            ..head
        })
    }

    pub(crate) fn for_render(repo: Option<Repository>) -> (Option<Self>, PromptFreshness) {
        let Some(mut repo) = repo else {
            return (None, PromptFreshness::Current);
        };
        match Self::try_compute(&mut repo) {
            Some(status) => (Some(status), PromptFreshness::Current),
            None => (Some(Self::branch_only(&repo)), PromptFreshness::BranchOnly),
        }
    }

    /// True iff the segment should render in dirty (pink) mode. Stashes alone
    /// don't flip dirty — a clean repo with stashes shows green with a stash
    /// indicator chip.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.staged + self.modified + self.untracked + self.conflicted + self.ahead + self.behind
            > 0
            || self.state.is_some()
    }
}

fn head_identity(repo: &Repository) -> Option<(Vec<u8>, Option<git2::Oid>)> {
    let head = repo.find_reference("HEAD").ok()?;
    let name = head.symbolic_target_bytes().unwrap_or(head.name_bytes());
    let target = match head.resolve() {
        Ok(resolved) => resolved.target(),
        Err(error)
            if error.code() == git2::ErrorCode::NotFound
                && head.symbolic_target_bytes().is_some() =>
        {
            None
        }
        Err(_) => return None,
    };
    Some((name.to_vec(), target))
}

fn repo_short_name(repo: &Repository) -> String {
    repo.workdir()
        .and_then(|p| p.file_name())
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

fn branch_info(repo: &Repository) -> (String, bool) {
    let detached = repo.head_detached().unwrap_or(false);
    let branch = if detached {
        repo.head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map_or_else(
                || "HEAD".to_string(),
                |c| c.id().to_string()[..7].to_string(),
            )
    } else {
        match repo.head() {
            Ok(h) => h.shorthand().ok().map(str::to_string),
            // Fresh `git init`: HEAD names a branch with no commit yet.
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => unborn_branch(repo),
            Err(_) => None,
        }
        .unwrap_or_else(|| "HEAD".to_string())
    };
    (branch, detached)
}

fn unborn_branch(repo: &Repository) -> Option<String> {
    let head = repo.find_reference("HEAD").ok()?;
    let target = head.symbolic_target().ok().flatten()?;
    Some(
        target
            .strip_prefix("refs/heads/")
            .unwrap_or(target)
            .to_string(),
    )
}

fn op_state(repo: &Repository) -> Option<OpState> {
    match repo.state() {
        git2::RepositoryState::Rebase
        | git2::RepositoryState::RebaseInteractive
        | git2::RepositoryState::RebaseMerge => Some(OpState::Rebasing),
        git2::RepositoryState::Merge => Some(OpState::Merging),
        git2::RepositoryState::CherryPick | git2::RepositoryState::CherryPickSequence => {
            Some(OpState::CherryPick)
        }
        git2::RepositoryState::Bisect => Some(OpState::Bisect),
        _ => None,
    }
}

fn status_counts(repo: &Repository) -> Option<(u32, u32, u32, u32)> {
    let mut staged = 0u32;
    let mut modified = 0u32;
    let mut untracked = 0u32;
    let mut conflicted = 0u32;

    let mut opts = StatusOptions::new();
    opts.show(StatusShow::IndexAndWorkdir);
    opts.include_untracked(true);
    // libgit2 2 defaults to refreshing the on-disk index. Prompt scans
    // must preserve intent-to-add flags and the daemon's metadata stamp.
    opts.update_index(false);

    // For example, libgit2 cannot read Git's split index.
    let statuses = repo.statuses(Some(&mut opts)).ok()?;

    // Bound extra work for filtered checkouts across the entire scan.
    let mut evidence_budget = 1024 * 1024;
    for entry in statuses.iter() {
        let s = entry.status();
        if s.is_conflicted() {
            conflicted += 1;
            continue;
        }
        // Intent-to-add is always unstaged. An empty file matches the
        // placeholder blob and has no separate worktree-modified flag.
        let intent = s.is_index_new() && is_intent_to_add(repo, &entry);
        let is_staged = (s.is_index_new() && !intent)
            || s.is_index_modified()
            || s.is_index_deleted()
            || s.is_index_renamed()
            || s.is_index_typechange();
        if is_staged {
            staged += 1;
        }
        if intent
            || s.is_wt_deleted()
            || s.is_wt_typechange()
            || (s.is_wt_modified()
                && !unchanged_filtered_checkout(repo, &entry, &mut evidence_budget))
        {
            modified += 1;
        }
        if s.is_wt_new() {
            untracked += 1;
        }
    }

    Some((staged, modified, untracked, conflicted))
}

fn is_intent_to_add(repo: &Repository, entry: &git2::StatusEntry<'_>) -> bool {
    let Some(delta) = entry.head_to_index() else {
        return false;
    };
    let Some(path) = delta.new_file().path() else {
        return false;
    };
    repo.index()
        .ok()
        .and_then(|index| index.get_path(path, 0))
        .is_some_and(|e| {
            git2::IndexEntryExtendedFlag::from_bits_truncate(e.flags_extended).is_intent_to_add()
        })
}

fn ahead_behind(repo: &Repository) -> (u32, u32) {
    let Ok(head) = repo.head() else {
        return (0, 0);
    };

    let Some(local_oid) = head.target() else {
        return (0, 0);
    };

    let Ok(branch_name) = head.shorthand() else {
        return (0, 0);
    };

    let Ok(branch) = repo.find_branch(branch_name, git2::BranchType::Local) else {
        return (0, 0);
    };

    let Ok(upstream) = branch.upstream() else {
        return (0, 0);
    };

    let Some(upstream_oid) = upstream.get().target() else {
        return (0, 0);
    };

    repo.graph_ahead_behind(local_oid, upstream_oid)
        .map_or((0, 0), |(a, b)| {
            (
                u32::try_from(a).unwrap_or(u32::MAX),
                u32::try_from(b).unwrap_or(u32::MAX),
            )
        })
}

fn stash_count(repo: &mut Repository) -> u32 {
    let mut stashed = 0u32;
    let _ = repo.stash_foreach(|_, _, _| {
        stashed += 1;
        true
    });
    stashed
}

/// Git records the smudged file's stat data alongside the clean blob.
/// libgit2 can compare raw bytes again when the file and index timestamps
/// coincide. Ignore that difference only for an unchanged checkout.
/// Never run a configured filter from the prompt.
fn unchanged_filtered_checkout(
    repo: &Repository,
    entry: &git2::StatusEntry<'_>,
    budget: &mut u64,
) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some(delta) = entry.index_to_workdir() else {
        return false;
    };
    let file = delta.new_file();
    if file.mode() != delta.old_file().mode() || file.size() != delta.old_file().size() {
        return false;
    }
    let (Some(path), Some(root)) = (file.path(), repo.workdir()) else {
        return false;
    };
    let Ok(attr) = repo.get_attr(path, "filter", AttrCheckFlags::default()) else {
        return false;
    };
    let git2::AttrValue::String(driver) = git2::AttrValue::from_string(attr) else {
        return false;
    };
    let Some(indexed) = repo.index().ok().and_then(|index| index.get_path(path, 0)) else {
        return false;
    };
    let path = root.join(path);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != u64::from(indexed.file_size) {
        return false;
    }
    let Ok(config) = repo.config() else {
        return false;
    };
    let setting = |name| {
        config
            .get_string(&format!("filter.{driver}.{name}"))
            .unwrap_or_default()
    };
    let clean = setting("clean");
    let process = setting("process");
    if clean.is_empty() && process.is_empty() {
        return false;
    }
    let recorded = meta.mtime() == i64::from(indexed.mtime.seconds())
        && meta.mtime_nsec() == i64::from(indexed.mtime.nanoseconds())
        && meta.ctime() == i64::from(indexed.ctime.seconds())
        && meta.ctime_nsec() == i64::from(indexed.ctime.nanoseconds());

    // At most 16 files and 1 MiB per scan. A cold or over-budget
    // comparison can rely only on Git's recorded stat data.
    let Some(left) = budget.checked_sub(meta.len().max(64 * 1024)) else {
        return recorded;
    };
    *budget = left;
    let Some(cache) = crate::cache::root() else {
        return recorded;
    };
    let context = format!(
        "{} {:?} {:?} {} {} {} {driver:?} {clean:?} {process:?} {:?}",
        indexed.id,
        indexed.mtime,
        indexed.ctime,
        indexed.mode,
        meta.dev(),
        meta.ino(),
        setting("smudge")
    );
    matches_checkout(&path, &meta, &cache, context.into_bytes(), recorded).unwrap_or(false)
}

/// Store just a digest in one of 256 slots. A collision evicts evidence,
/// never grants a hit. Bind the bytes to this checkout, index entry and
/// driver so a same-length edit or a changed filter cannot reuse a match.
fn matches_checkout(
    path: &std::path::Path,
    meta: &std::fs::Metadata,
    cache: &std::path::Path,
    mut context: Vec<u8>,
    recorded: bool,
) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    const STORE: crate::cache::TextCache = crate::cache::TextCache { limit: 64 };
    let hash = |bytes: &[u8]| {
        git2::Oid::hash_object_ext(git2::ObjectType::Blob, bytes, git2::ObjectFormat::Sha256).ok()
    };
    context.push(0);
    context.extend_from_slice(path.as_os_str().as_encoded_bytes());
    let id = hash(&context)?;
    let slot = cache
        .join("filtered-v1")
        .join(format!("{:02x}", id.as_bytes()[0]));
    let saved = STORE.read(&slot, None);
    if !recorded && saved.is_none() {
        return Some(false);
    }
    let same = |m: &std::fs::Metadata| {
        m.dev() == meta.dev()
            && m.ino() == meta.ino()
            && m.len() == meta.len()
            && m.mtime() == meta.mtime()
            && m.mtime_nsec() == meta.mtime_nsec()
            && m.ctime() == meta.ctime()
            && m.ctime_nsec() == meta.ctime_nsec()
    };
    let file = crate::file_io::open_owned(path).ok()?;
    if !same(&file.metadata().ok()?) {
        return None;
    }
    let mut bytes = crate::file_io::bytes(file, meta.len()).ok()?;
    if bytes.len() as u64 != meta.len() || !same(&std::fs::symlink_metadata(path).ok()?) {
        return None;
    }
    bytes.extend_from_slice(id.as_bytes());
    let digest = hash(&bytes)?.to_string();
    if saved.as_ref() == Some(&digest) {
        return Some(true);
    }
    if recorded {
        let _ = STORE.write(&slot, &digest);
    }
    Some(recorded)
}

/// Pure renderer over a pre-computed `RepoStatus`. No I/O. `None` produces
/// the closing arrow appropriate for "not a repo" so the previous segment
/// terminates cleanly.
#[must_use]
pub fn render_segment(status: Option<&RepoStatus>, from_bg: Option<u8>) -> (String, Option<u8>) {
    render_prompt_segment(status, from_bg, PromptFreshness::Current)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptFreshness {
    Current,
    BranchOnly,
}

pub(crate) fn render_prompt_segment(
    status: Option<&RepoStatus>,
    from_bg: Option<u8>,
    freshness: PromptFreshness,
) -> (String, Option<u8>) {
    let Some(s) = status else {
        return (arrow(from_bg, 236), Some(236));
    };

    let mut out = String::with_capacity(512);

    if s.is_dirty() {
        // Pink bar: arrow from previous(usually path 237) to 161
        let _ = write!(
            out,
            "{} {}{BRANCH_ICON} {} ",
            arrow(from_bg, 161),
            fg(15),
            s.branch,
        );
        let mut prev: u8 = 161;

        // In-flight op state (rebase/merge/cherry/bisect) — yellow chip
        if let Some(state) = s.state {
            let _ = write!(
                out,
                "{}{}{ARROW} {}{} ",
                fg(prev),
                bg(220),
                fg(0),
                state.label(),
            );
            prev = 220;
        }

        // Status indicator chips (kept in the existing visual order)
        let mut segs: Vec<(u8, String)> = Vec::new();
        if s.ahead > 0 {
            segs.push((240, format!("{}\u{2B06}", s.ahead)));
        }
        if s.behind > 0 {
            segs.push((240, format!("{}\u{2B07}", s.behind)));
        }
        if s.staged > 0 {
            segs.push((22, format!("{}\u{2714}", s.staged)));
        }
        if s.modified > 0 {
            segs.push((130, format!("{}\u{270E}", s.modified)));
        }
        if s.untracked > 0 {
            segs.push((52, format!("{}+", s.untracked)));
        }
        if s.conflicted > 0 {
            segs.push((9, format!("{}\u{273C}", s.conflicted)));
        }
        if s.stashed > 0 {
            segs.push((20, format!("{}\u{2691}", s.stashed)));
        }

        for (seg_bg, seg_text) in &segs {
            let _ = write!(
                out,
                "{}{}{ARROW} {}{seg_text} ",
                fg(prev),
                bg(*seg_bg),
                fg(15),
            );
            prev = *seg_bg;
        }

        // Final arrow to terminal bg (236)
        let _ = write!(out, "{}{}{ARROW}", fg(prev), bg(236));
    } else {
        // Blue marks a known branch with pending counts. Stash alone
        // stays on a separate chip.
        let (branch_bg, label_color) = if freshness == PromptFreshness::BranchOnly {
            (25, 15)
        } else {
            (148, 0)
        };
        if s.stashed > 0 {
            let _ = write!(
                out,
                "{} {}{BRANCH_ICON} {} {}{}{ARROW} {}{}\u{2691} {}{}{ARROW}",
                arrow(from_bg, branch_bg),
                fg(label_color),
                s.branch,
                fg(branch_bg),
                bg(20),
                fg(15),
                s.stashed,
                fg(20),
                bg(236),
            );
        } else {
            let _ = write!(
                out,
                "{} {}{BRANCH_ICON} {} {}{}{ARROW}",
                arrow(from_bg, branch_bg),
                fg(label_color),
                s.branch,
                fg(branch_bg),
                bg(236),
            );
        }
    }

    (out, Some(236))
}

/// Use the daemon cache when available and preserve scan failures when
/// computing inline so `chevron git` can show a branch without counts.
#[must_use]
pub fn render(discover_from: &std::path::Path) -> String {
    let (status, freshness) = crate::daemon::status_for_render(discover_from);
    let (out, _) = render_prompt_segment(status.as_ref(), Some(237), freshness);
    format!("{out}{RST}")
}

#[cfg(test)]
mod tests {
    use super::{
        OpState, PromptFreshness, RepoStatus, render, render_prompt_segment, render_segment,
    };
    use crate::color::{ARROW, BRANCH_ICON, RST, bg, fg};
    use crate::segments::testutil::init_repo;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn scan_crossing_a_head_change_is_discarded() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repo = crate::segments::testutil::init_repo(tmp.path());
        assert!(RepoStatus::compute_stable(&mut repo).is_some());
        let status = RepoStatus::scan_with_head_check(&mut repo, |repo| {
            let before = RepoStatus::try_compute(repo);
            repo.set_head("refs/heads/different").unwrap();
            before
        });
        assert!(status.is_none());
        assert_eq!(
            RepoStatus::compute_stable(&mut repo).unwrap().branch,
            "different"
        );
    }

    #[test]
    fn unborn_branch_reports_its_name_not_head() {
        let tmp = TempDir::new().unwrap();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        repo.set_head("refs/heads/trunk").unwrap();
        assert_eq!(super::branch_info(&repo), ("trunk".to_string(), false));
    }

    // ── Helpers ─────────────────────────────────────────────────────────

    fn clean_status() -> RepoStatus {
        RepoStatus {
            repo_name: "chevron".to_string(),
            branch: "master".to_string(),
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

    /// Cached counts render exactly like fresh ones: a staleness marker
    /// appeared on nearly every prompt and its removal by the live repaint
    /// shifted the line. Only unknown counts look different (blue).
    #[test]
    fn only_unknown_counts_use_blue() {
        let status = clean_status();
        let (cached, _) = render_prompt_segment(Some(&status), Some(237), PromptFreshness::Current);
        let (branch_only, _) =
            render_prompt_segment(Some(&status), Some(237), PromptFreshness::BranchOnly);
        assert!(cached.contains(bg(148)) && !cached.contains('~'));
        assert!(branch_only.contains(bg(25)) && !branch_only.contains('~'));
    }

    // ── Behavior tests (using top-level render() against real repos) ────

    #[test]
    fn not_a_repo() {
        let tmp = TempDir::new().unwrap();
        let out = render(tmp.path());
        assert!(out.contains(ARROW));
        assert!(out.contains(RST));
        assert!(!out.contains(BRANCH_ICON));
    }

    #[test]
    fn clean_repo_green() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());

        let out = render(tmp.path());
        assert!(out.contains(bg(148)), "expected green bg(148) in: {out}");
        assert!(out.contains(BRANCH_ICON));
    }

    #[test]
    fn modified_file_shows_pencil_count() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo(tmp.path());

        let file_path = tmp.path().join("file.txt");
        fs::write(&file_path, "hello").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("file.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = repo.signature().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "add file", &tree, &[&head])
            .unwrap();

        fs::write(&file_path, "modified").unwrap();

        let out = render(tmp.path());
        assert!(out.contains(bg(161)), "expected pink bg(161) in: {out}");
        assert!(out.contains('\u{270E}'), "expected pencil icon in: {out}");
    }

    #[test]
    fn regression_filtered_structural_changes_are_dirty() {
        let tmp = TempDir::new().unwrap();
        let mut repo = init_repo(tmp.path());
        repo.config()
            .unwrap()
            .set_str("filter.demo.clean", "cat")
            .unwrap();
        fs::write(tmp.path().join(".gitattributes"), "sample filter=demo\n").unwrap();
        let file = tmp.path().join("sample");
        fs::write(&file, "data").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("sample")).unwrap();
        index.write().unwrap();
        fs::remove_file(&file).unwrap();
        let deleted = RepoStatus::compute(&mut repo);
        std::os::unix::fs::symlink("other", file).unwrap();
        let changed_type = RepoStatus::compute(&mut repo);
        assert_eq!((deleted.modified, changed_type.modified), (1, 1));
    }

    fn filtered_checkout() -> (TempDir, git2::Repository) {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo(tmp.path());
        let mut config = repo.config().unwrap();
        config.set_bool("core.filemode", true).unwrap();
        config.set_str("filter.demo.clean", "cat").unwrap();
        config.set_str("filter.demo.smudge", "cat").unwrap();
        fs::write(tmp.path().join(".gitattributes"), "sample filter=demo\n").unwrap();
        fs::write(tmp.path().join("sample"), "original").unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_path(std::path::Path::new(".gitattributes"))
            .unwrap();
        index.add_path(std::path::Path::new("sample")).unwrap();
        index.write().unwrap();
        {
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            let sig = repo.signature().unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[&head])
                .unwrap();
        }
        (tmp, repo)
    }

    #[test]
    fn filtered_same_size_edit_is_modified() {
        let (tmp, mut repo) = filtered_checkout();
        let file = tmp.path().join("sample");
        fs::write(&file, "replaced").unwrap();
        // Make this distinct even on filesystems with coarse timestamps.
        fs::File::open(file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100))
            .unwrap();
        assert_eq!(RepoStatus::try_compute(&mut repo).unwrap().modified, 1);
    }

    #[test]
    fn filtered_executable_change_is_modified() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, mut repo) = filtered_checkout();
        fs::set_permissions(tmp.path().join("sample"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(RepoStatus::try_compute(&mut repo).unwrap().modified, 1);
    }

    #[test]
    fn staged_file_shows_checkmark() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo(tmp.path());

        let file_path = tmp.path().join("new.txt");
        fs::write(&file_path, "new").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("new.txt")).unwrap();
        index.write().unwrap();

        let out = render(tmp.path());
        assert!(out.contains('\u{2714}'), "expected checkmark in: {out}");
    }

    #[test]
    fn untracked_file_shows_plus() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());

        fs::write(tmp.path().join("untracked.txt"), "x").unwrap();

        let out = render(tmp.path());
        assert!(out.contains('+'), "expected + for untracked in: {out}");
    }

    #[test]
    fn clean_repo_with_stash_is_green_with_stash_indicator() {
        let tmp = TempDir::new().unwrap();
        let mut repo = init_repo(tmp.path());

        let file_path = tmp.path().join("file.txt");
        fs::write(&file_path, "hello").unwrap();
        let sig = {
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("file.txt")).unwrap();
            index.write().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            let sig = repo.signature().unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "add file", &tree, &[&head])
                .unwrap();
            sig
        };

        fs::write(&file_path, "modified").unwrap();
        repo.stash_save(&sig, "wip", None).unwrap();

        let out = render(tmp.path());
        assert!(out.contains(bg(148)), "expected green bg(148) in: {out}");
        assert!(out.contains('\u{2691}'), "expected stash icon in: {out}");
        assert!(!out.contains(bg(161)), "should not be pink: {out}");
    }

    #[test]
    fn detached_head_shows_short_sha() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo(tmp.path());

        let head_oid = repo.head().unwrap().target().unwrap();
        let short_sha = head_oid.to_string()[..7].to_string();
        repo.set_head_detached(head_oid).unwrap();

        let out = render(tmp.path());
        assert!(
            out.contains(&short_sha),
            "expected short SHA {short_sha} in: {out}"
        );
        assert!(
            out.contains(BRANCH_ICON),
            "expected branch icon in detached state: {out}"
        );
    }

    // ── RepoStatus::compute tests ───────────────────────────────────────

    #[test]
    fn compute_clean_repo() {
        let tmp = TempDir::new().unwrap();
        let mut repo = init_repo(tmp.path());

        let s = RepoStatus::compute(&mut repo);
        assert!(!s.repo_name.is_empty());
        assert!(!s.detached);
        assert_eq!(s.state, None);
        assert_eq!(
            (
                s.staged,
                s.modified,
                s.untracked,
                s.conflicted,
                s.ahead,
                s.behind,
                s.stashed
            ),
            (0, 0, 0, 0, 0, 0, 0)
        );
        assert!(!s.is_dirty());
    }

    #[test]
    fn compute_detached_sets_flag_and_sha_branch() {
        let tmp = TempDir::new().unwrap();
        let mut repo = init_repo(tmp.path());

        let head_oid = repo.head().unwrap().target().unwrap();
        repo.set_head_detached(head_oid).unwrap();

        let s = RepoStatus::compute(&mut repo);
        assert!(s.detached, "detached flag should be set");
        assert_eq!(
            s.branch.len(),
            7,
            "branch should be 7-char SHA: {}",
            s.branch
        );
        assert!(s.branch.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn compute_counts_untracked() {
        let tmp = TempDir::new().unwrap();
        let mut repo = init_repo(tmp.path());
        fs::write(tmp.path().join("a.txt"), "a").unwrap();
        fs::write(tmp.path().join("b.txt"), "b").unwrap();

        let s = RepoStatus::compute(&mut repo);
        assert_eq!(s.untracked, 2);
        assert_eq!(s.staged, 0);
        assert_eq!(s.modified, 0);
        assert!(s.is_dirty());
    }

    #[test]
    fn compute_counts_intent_to_add_as_modified_not_staged() {
        assert_intent_unstaged("content");
    }

    #[test]
    fn regression_empty_intent_is_unstaged() {
        assert_intent_unstaged("");
    }

    fn assert_intent_unstaged(contents: &str) {
        let tmp = TempDir::new().unwrap();
        let mut repo = init_repo(tmp.path());
        fs::write(tmp.path().join("new.txt"), contents).unwrap();

        // Equivalent of `git add -N new.txt`: an index entry for the empty
        // blob carrying the intent-to-add flag.
        let mut index = repo.index().unwrap();
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100_644,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: repo.blob(b"").unwrap(),
                flags: 0,
                flags_extended: git2::IndexEntryExtendedFlag::INTENT_TO_ADD.bits(),
                path: b"new.txt".to_vec(),
            })
            .unwrap();
        index.write().unwrap();
        drop(index);

        let s = RepoStatus::compute(&mut repo);
        assert_eq!((s.staged, s.modified, s.untracked), (0, 1, 0));
    }

    #[test]
    fn is_dirty_excludes_stashes() {
        let s = RepoStatus {
            stashed: 3,
            ..clean_status()
        };
        assert!(!s.is_dirty(), "stashes alone should not flip dirty");
    }

    #[test]
    fn is_dirty_set_by_op_state() {
        let s = RepoStatus {
            state: Some(OpState::Rebasing),
            ..clean_status()
        };
        assert!(s.is_dirty(), "in-flight rebase should flip dirty");
    }

    // ── render_segment tests (pure, no libgit2) ─────────────────────────

    #[test]
    fn render_segment_no_status_emits_closing_arrow() {
        let (out, end_bg) = render_segment(None, Some(240));
        assert!(out.contains(fg(240)), "expected fg(240) in: {out}");
        assert!(out.contains(ARROW));
        assert_eq!(end_bg, Some(236));
    }

    // ── Snapshot tests over hand-crafted RepoStatus values ──────────────
    // These lock down the exact ANSI byte sequence rendered for canonical
    // scenarios. Regenerate with `cargo insta accept` after intentional
    // format changes.

    #[test]
    fn snap_segment_clean_no_stash() {
        let (out, _) = render_segment(Some(&clean_status()), Some(237));
        insta::assert_snapshot!(out);
    }

    #[test]
    fn snap_segment_clean_with_stash() {
        let s = RepoStatus {
            stashed: 2,
            ..clean_status()
        };
        let (out, _) = render_segment(Some(&s), Some(237));
        insta::assert_snapshot!(out);
    }

    #[test]
    fn snap_segment_dirty_just_modified() {
        let s = RepoStatus {
            modified: 3,
            ..clean_status()
        };
        let (out, _) = render_segment(Some(&s), Some(237));
        insta::assert_snapshot!(out);
    }

    #[test]
    fn snap_segment_dirty_all_chips() {
        let s = RepoStatus {
            branch: "feature/foo".to_string(),
            staged: 1,
            modified: 2,
            untracked: 3,
            conflicted: 1,
            ahead: 4,
            behind: 5,
            stashed: 6,
            ..clean_status()
        };
        let (out, _) = render_segment(Some(&s), Some(237));
        insta::assert_snapshot!(out);
    }

    #[test]
    fn snap_segment_rebasing() {
        let s = RepoStatus {
            state: Some(OpState::Rebasing),
            modified: 1,
            ..clean_status()
        };
        let (out, _) = render_segment(Some(&s), Some(237));
        insta::assert_snapshot!(out);
    }

    #[test]
    fn snap_segment_detached_head() {
        let s = RepoStatus {
            branch: "abc1234".to_string(),
            detached: true,
            ..clean_status()
        };
        let (out, _) = render_segment(Some(&s), Some(237));
        insta::assert_snapshot!(out);
    }

    #[test]
    fn snap_segment_no_repo() {
        let (out, _) = render_segment(None, Some(237));
        insta::assert_snapshot!(out);
    }
}
