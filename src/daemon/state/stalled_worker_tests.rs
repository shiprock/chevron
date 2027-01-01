use super::*;
use crate::daemon::listener::{handle_prompt_status, handle_status};

const TEST_WAIT: Duration = Duration::from_secs(5);

struct PausedScan {
    workdir: PathBuf,
    release: Sender<()>,
}

struct Workers {
    tx: Sender<StateMsg>,
    paused: Receiver<PausedScan>,
    actor: Worker,
}

impl Workers {
    fn start(pause_worktrees: HashSet<PathBuf>) -> Self {
        Self::with_scan(pause_worktrees, None)
    }

    fn with_scan(pause_worktrees: HashSet<PathBuf>, scan: Option<GitScan>) -> Self {
        let (tx, rx) = mpsc::channel();
        let (paused_tx, paused) = mpsc::channel();
        let mut state = State::new(None, open_memory_db().unwrap());
        state.events = Some(tx.clone());
        if let Some(scan) = scan {
            state.scan = scan;
        }
        state.after_scan = Some(std::sync::Arc::new(move |workdir, cancel| {
            if pause_worktrees.contains(workdir) {
                let (release, wait) = mpsc::channel();
                let resume = release.clone();
                cancel.on_cancel(move || {
                    let _ = resume.send(());
                });
                if paused_tx
                    .send(PausedScan {
                        workdir: workdir.to_path_buf(),
                        release,
                    })
                    .is_ok()
                {
                    let _ = wait.recv();
                }
            }
        }));
        let actor = spawn_actor(tx.clone(), move || {
            run_inner(rx, Duration::from_mins(1), state);
        })
        .unwrap();
        Self { tx, paused, actor }
    }

    // These tests need a submitted request. Daemon startup's best-effort
    // warmup can exhaust the 10 ms discovery budget before sending one.
    fn warm(&self, workdir: &Path) {
        self.zero_wait(workdir, false);
    }

    fn zero_wait(&self, workdir: &Path, after_command: bool) -> Response {
        let repo = git2::Repository::open(workdir).unwrap();
        let branch = RepoStatus::branch_only(&repo);
        let (reply, response) = mpsc::channel();
        self.tx
            .send(StateMsg::GetPromptStatus {
                workdir: workdir.to_owned(),
                git_dir: repo.path().to_owned(),
                branch: branch.branch,
                detached: branch.detached,
                stamp: MetadataStamp::of(&repo),
                command_end_us: after_command.then_some(0),
                reply,
                snapshot_ready: mpsc::channel().0,
                deadline: Instant::now(),
                tx: self.tx.clone(),
            })
            .unwrap();
        let PromptReply { status, wait, .. } = response.recv_timeout(TEST_WAIT).unwrap();
        assert!(wait.is_none(), "unexpected scan waiter for {workdir:?}");
        status
    }

    #[track_caller]
    fn next_paused(&self) -> PausedScan {
        self.paused
            .recv_timeout(TEST_WAIT)
            .expect("expected a blocked refresh worker")
    }

    fn wait_for_cache(&self, workdir: &Path, git_dir: &Path) -> RepoStatus {
        let deadline = Instant::now() + TEST_WAIT;
        loop {
            if let Some(status) = self.cached(workdir, git_dir) {
                return status;
            }
            assert!(Instant::now() < deadline, "no new snapshot installed");
            std::thread::yield_now();
        }
    }

    fn cached(&self, workdir: &Path, git_dir: &Path) -> Option<RepoStatus> {
        let (reply, result) = mpsc::channel();
        self.tx
            .send(StateMsg::Get {
                stamp: MetadataStamp::at(workdir, git_dir),
                workdir: workdir.to_path_buf(),
                git_dir: git_dir.to_path_buf(),
                reply,
            })
            .unwrap();
        result.recv_timeout(TEST_WAIT).unwrap()
    }
}

fn repo_at(root: &Path, name: &str) -> (PathBuf, git2::Repository) {
    let workdir = root.join(name);
    (
        workdir.clone(),
        crate::segments::testutil::init_repo(&workdir),
    )
}

#[test]
fn actor_shutdown_does_not_wait_for_a_pending_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, _repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let workers = Workers::start(HashSet::from([root.clone()]));
    workers.warm(&root);
    let scan = workers.next_paused();
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel();
        scope.spawn(move || {
            workers.actor.join().unwrap();
            done.send(()).unwrap();
        });
        let stopped = wait.recv_timeout(TEST_WAIT);
        // Release the scan even on timeout so a regression can report failure.
        let released = scan.release.send(());
        stopped.expect("actor waited for a pending refresh");
        assert!(released.is_err(), "paused refresh outlived its actor");
    });
}

#[test]
fn delayed_push_notification_keeps_the_scan_that_saw_the_push() {
    use crate::segments::testutil::{one_ahead_of_upstream, push_to};

    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let (upstream, pushed) = one_ahead_of_upstream(&repo);
    let workers = Workers::start(HashSet::from([root.clone()]));
    assert!(matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.ahead == 1));
    push_to(&repo, &upstream, pushed);
    let tx = workers.tx.clone();
    let cwd = root.clone();
    let caller = std::thread::spawn(move || handle_prompt_status(&cwd, &tx, TEST_WAIT, true));
    let scan = workers.next_paused();
    workers
        .tx
        .send(StateMsg::FsEvent(vec![
            repo.path().join(&upstream),
            repo.path().join("logs").join(&upstream),
        ]))
        .unwrap();
    // The actor has handled the event, but the pre-push entry is still unsafe.
    assert_eq!(workers.cached(&root, repo.path()), None);
    scan.release.send(()).unwrap();
    assert!(matches!(caller.join().unwrap(), Response::Status(Some(s)) if s.ahead == 0));
    assert!(workers.paused.try_recv().is_err(), "unexpected second scan");
}

#[test]
fn a_push_during_the_scan_still_requires_a_new_result() {
    use crate::segments::testutil::{one_ahead_of_upstream, push_to};

    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let (upstream, pushed) = one_ahead_of_upstream(&repo);
    let workers = Workers::start(HashSet::from([root.clone()]));
    let tx = workers.tx.clone();
    let cwd = root.clone();
    let caller = std::thread::spawn(move || handle_prompt_status(&cwd, &tx, TEST_WAIT, true));
    let old = workers.next_paused();
    push_to(&repo, &upstream, pushed);
    workers
        .tx
        .send(StateMsg::FsEvent(vec![repo.path().join(upstream)]))
        .unwrap();
    assert_eq!(workers.cached(&root, repo.path()), None);
    old.release.send(()).unwrap();
    let new = workers.next_paused();
    assert_eq!(workers.cached(&root, repo.path()), None);
    new.release.send(()).unwrap();
    assert!(matches!(caller.join().unwrap(), Response::Status(Some(s)) if s.ahead == 0));
}

#[test]
fn matching_stamp_cannot_clear_an_independent_invalidation() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let head = repo.path().join("HEAD");
    for change in [
        StateMsg::WorktreeChanged(root.clone()),
        StateMsg::FsRescan,
        StateMsg::FsEvent(vec![head.clone(), repo.path().join("shallow")]),
    ] {
        let workers = Workers::start(HashSet::from([root.clone()]));
        let tx = workers.tx.clone();
        let cwd = root.clone();
        let caller = std::thread::spawn(move || handle_prompt_status(&cwd, &tx, TEST_WAIT, true));
        let old = workers.next_paused();
        workers.tx.send(change).unwrap();
        workers
            .tx
            .send(StateMsg::FsEvent(vec![head.clone()]))
            .unwrap();
        assert_eq!(workers.cached(&root, repo.path()), None);
        old.release.send(()).unwrap();
        let new = workers.next_paused();
        assert_eq!(workers.cached(&root, repo.path()), None);
        new.release.send(()).unwrap();
        assert!(matches!(caller.join().unwrap(), Response::Status(Some(_))));
    }
}

#[test]
fn delayed_notification_still_blocks_unverified_standalone_insert() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let mut state = State::new(None, open_memory_db().unwrap());
    let dir = repo.path();
    state.ensure_watch(dir, &root, Instant::now(), dir);
    state.scan_started.insert(root.clone(), ScanStart::now());
    let started = Instant::now();
    state.invalidate_for_event_paths(&[dir.join("HEAD")]);
    assert!(state.scan_started[&root].recheck.load(Ordering::Acquire));
    assert!(!state.insert(&root, dir, RepoStatus::default(), started));
}

#[test]
fn startup_yields_to_prompts_and_skips_worktrees_they_already_scanned() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (first, a) = repo_at(&root, "first");
    let (foreground, b) = repo_at(&root, "foreground");
    let (last, c) = repo_at(&root, "last");
    let workers = Workers::start(HashSet::from([
        first.clone(),
        foreground.clone(),
        last.clone(),
    ]));
    let ranked = [&a, &b, &c].map(|repo| WarmRepo {
        workdir: repo.workdir().unwrap().to_path_buf(),
        git_dir: repo.path().to_path_buf(),
        common_dir: repo.commondir().to_path_buf(),
    });
    workers.tx.send(StateMsg::Prewarm(ranked.into())).unwrap();
    let initial = workers.next_paused();
    assert_eq!(initial.workdir, first);
    // No second speculative job may be running. The prompt for B must
    // still start before A finishes, without duplicating B later.
    workers.warm(&foreground);
    let interactive = workers.next_paused();
    assert_eq!(interactive.workdir, foreground);
    initial.release.send(()).unwrap();
    workers.wait_for_cache(&first, a.path());
    assert!(workers.paused.try_recv().is_err());
    interactive.release.send(()).unwrap();
    let final_scan = workers.next_paused();
    assert_eq!(final_scan.workdir, last);
    workers.wait_for_cache(&foreground, b.path());
    // A command invalidating C mid-scan must win over speculative counts.
    std::fs::write(last.join("edit"), "new").unwrap();
    assert_eq!(workers.zero_wait(&last, true), Response::Refreshing(None));
    final_scan.release.send(()).unwrap();
    let replacement = workers.next_paused();
    assert_eq!(replacement.workdir, last);
    assert!(workers.cached(&last, c.path()).is_none());
    replacement.release.send(()).unwrap();
    assert_eq!(workers.wait_for_cache(&last, c.path()).untracked, 1);
}

#[test]
fn startup_never_evicts_active_worktrees_and_unused_results_leave_first() {
    let mut state = State::new(None, open_memory_db().unwrap());
    state.events = Some(mpsc::channel().0);
    let candidate = |name: &str| WarmRepo {
        workdir: name.into(),
        git_dir: Path::new(name).join(".git"),
        common_dir: Path::new(name).join(".git"),
    };
    let add = |state: &mut State, name: &str| {
        let repo = candidate(name);
        state.ensure_watch(
            &repo.git_dir,
            &repo.workdir,
            Instant::now(),
            &repo.common_dir,
        );
    };
    add(&mut state, "visited");
    state.startup.push_back(candidate("spare"));
    state.next_refresh().unwrap();
    state.evict_lru();
    assert!(state.watches.contains_key(Path::new("visited")));
    assert!(!state.watches.contains_key(Path::new("spare")));
    for i in 1..MAX_WATCHES / 2 {
        add(&mut state, &format!("active-{i}"));
    }
    state.startup.push_back(candidate("over-limit"));
    assert!(state.next_refresh().is_none());
    assert!(state.startup.is_empty());
    assert_eq!(state.watches.len(), MAX_WATCHES / 2);
}

#[test]
fn enter_cannot_revive_counts_while_the_command_scan_is_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let workers = Workers::start(HashSet::from([root.clone()]));
    assert!(matches!(
        handle_status(&root, &workers.tx),
        Response::Status(Some(_))
    ));
    std::fs::write(root.join("new"), "edit").unwrap();
    // The listener renders Refreshing(None) as branch-only. Check
    // the actor's actual answer to both requests, even on a busy host.
    assert_eq!(workers.zero_wait(&root, true), Response::Refreshing(None));
    let scan = workers.next_paused();
    assert_eq!(workers.zero_wait(&root, false), Response::Refreshing(None));
    assert_eq!(workers.cached(&root, repo.path()), None);
    scan.release.send(()).unwrap();
    assert_eq!(workers.wait_for_cache(&root, repo.path()).untracked, 1);
}

#[test]
fn command_during_an_older_scan_still_warms_the_next_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let workers = Workers::start(HashSet::from([root.clone()]));
    workers.warm(&root);
    let old = workers.next_paused();
    std::fs::write(root.join("new"), "edit").unwrap();
    assert_eq!(workers.zero_wait(&root, true), Response::Refreshing(None));
    old.release.send(()).unwrap();
    // A zero-wait caller has no waiter to schedule a retry for it.
    let fresh = workers.next_paused();
    assert_eq!(workers.cached(&root, repo.path()), None);
    fresh.release.send(()).unwrap();
    assert_eq!(workers.wait_for_cache(&root, repo.path()).untracked, 1);
}

#[test]
fn pending_fallback_cannot_outlive_an_observed_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    repo.branch(
        "other",
        &repo.head().unwrap().peel_to_commit().unwrap(),
        false,
    )
    .unwrap();
    // A failed scan immediately releases a waiting listener to its fallback.
    let workers = Workers::with_scan(
        HashSet::from([root.clone()]),
        Some(Arc::new(|_, _, _, _| None)),
    );
    assert!(matches!(
        handle_status(&root, &workers.tx),
        Response::Status(Some(_))
    ));
    workers
        .tx
        .send(StateMsg::WorktreeChanged(root.clone()))
        .unwrap();
    let caller = {
        let tx = workers.tx.clone();
        let path = root.clone();
        std::thread::spawn(move || handle_prompt_status(&path, &tx, TEST_WAIT, false))
    };
    let scan = workers.next_paused();
    repo.set_head("refs/heads/other").unwrap();
    assert_eq!(workers.cached(&root, repo.path()), None);
    scan.release.send(()).unwrap();
    assert_eq!(
        caller.join().unwrap(),
        Response::Branch(RepoStatus::branch_only(&repo))
    );
}

#[test]
fn regression_included_upstream_change_invalidates_cached_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let (_, local) = crate::segments::testutil::one_ahead_of_upstream(&repo);
    repo.reference("refs/remotes/origin/matching", local, true, "fetch")
        .unwrap();
    let head = repo.head().unwrap();
    let branch = head.shorthand().unwrap();
    let included = tmp.path().join("branch-config");
    let select = |upstream: &str| {
        std::fs::write(
            &included,
            format!("[branch \"{branch}\"]\nmerge = refs/heads/{upstream}\n"),
        )
        .unwrap();
    };
    select("matching");
    let mut config = repo.config().unwrap();
    config.remove(&format!("branch.{branch}.merge")).unwrap();
    config
        .set_str("include.path", included.to_str().unwrap())
        .unwrap();
    let workers = Workers::start(HashSet::new());
    assert!(matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.ahead == 0));
    select(branch);
    assert_eq!(workers.cached(&root, repo.path()), None);
    assert!(matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.ahead == 1));
}

#[test]
fn regression_included_filemode_invalidates_warm_counts() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let file = root.join("script");
    std::fs::write(&file, "echo hello\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("script")).unwrap();
    index.write().unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let included = tmp.path().join("included");
    let select = |mode| std::fs::write(&included, format!("[core]\nfilemode = {mode}\n")).unwrap();
    select("false");
    repo.config()
        .unwrap()
        .set_str("include.path", included.to_str().unwrap())
        .unwrap();
    let workers = Workers::start(HashSet::new());
    let check = |n| {
        assert!(
            matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.modified == n)
        );
    };
    check(0);
    select("off");
    assert_eq!(workers.cached(&root, repo.path()).unwrap().modified, 0);
    for (mode, expected) in [("true", 1), ("false", 0)] {
        select(mode);
        assert_eq!(workers.cached(&root, repo.path()), None);
        check(expected);
    }
}

#[test]
fn regression_default_ignore_invalidates_warm_counts() {
    // libgit2 captures its XDG search path at process initialization.
    // Exercise both defaults without changing the test runner's environment.
    let Some(base) = std::env::var_os("CHEVRON_TEST_CONFIG_HOME") else {
        for xdg in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().join(if xdg { "xdg" } else { ".config" });
            std::fs::create_dir(&base).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("HOME", tmp.path())
                .env_remove("XDG_CONFIG_HOME")
                .env("CHEVRON_TEST_CONFIG_HOME", &base);
            if xdg {
                child.env("XDG_CONFIG_HOME", &base);
            }
            let result = child.output().unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(base.join("git/ignore").is_file(), "{result:?}");
        }
        return;
    };
    let git = PathBuf::from(base).join("git");
    std::fs::create_dir(&git).unwrap();
    let rules = git.join("ignore");
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    std::fs::write(root.join("sample"), "x").unwrap();
    let workers = Workers::start(HashSet::new());
    let check = |n| {
        assert!(
            matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.untracked == n)
        );
    };
    check(1);
    std::fs::write(&rules, "sample\n").unwrap();
    assert_eq!(workers.cached(&root, repo.path()), None);
    check(0);
    let replacement = rules.with_file_name("new");
    std::fs::write(&replacement, "other\n").unwrap();
    std::fs::rename(replacement, &rules).unwrap();
    assert_eq!(workers.cached(&root, repo.path()), None);
    check(1);
    std::fs::remove_file(&rules).unwrap();
    assert_eq!(workers.cached(&root, repo.path()), None);
    check(1);

    repo.config()
        .unwrap()
        .set_str(
            "core.excludesFile",
            tmp.path().join("explicit").to_str().unwrap(),
        )
        .unwrap();
    check(1);
    std::fs::write(&rules, "sample\n").unwrap();
    assert_eq!(workers.cached(&root, repo.path()).unwrap().untracked, 1);
}

#[test]
fn regression_external_excludes_invalidate_without_a_watcher() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let exclude = tmp.path().join("ignored");
    std::fs::write(&exclude, "hidden\n").unwrap();
    repo.config()
        .unwrap()
        .set_str("core.excludesFile", exclude.to_str().unwrap())
        .unwrap();
    std::fs::write(root.join("hidden"), "x").unwrap();
    let workers = Workers::start(HashSet::new());
    assert!(
        matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.untracked == 0)
    );
    std::fs::remove_file(&exclude).unwrap();
    assert_eq!(workers.cached(&root, repo.path()), None);
    assert!(
        matches!(handle_status(&root, &workers.tx), Response::Status(Some(s)) if s.untracked == 1)
    );
}

#[test]
fn linked_excludes_invalidate_with_or_without_a_watcher() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, repo) = repo_at(&tmp.path().canonicalize().unwrap(), "main");
    let linked = main.with_file_name("linked");
    repo.worktree("linked", &linked, None).unwrap();
    let linked_repo = git2::Repository::open(&linked).unwrap();
    let exclude = repo.path().join("info/exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(linked.join("scratch"), "x").unwrap();
    let workers = Workers::start(HashSet::new());
    assert!(
        matches!(handle_status(&linked, &workers.tx), Response::Status(Some(s)) if s.untracked == 1)
    );
    std::fs::write(&exclude, "scratch\n").unwrap();
    assert_eq!(workers.cached(&linked, linked_repo.path()), None);
    assert!(
        matches!(handle_status(&linked, &workers.tx), Response::Status(Some(s)) if s.untracked == 0)
    );
    // Keep the stamp unchanged to check event routing independently.
    workers.tx.send(StateMsg::FsEvent(vec![exclude])).unwrap();
    assert_eq!(workers.cached(&linked, linked_repo.path()), None);
}

#[test]
fn cold_prompts_progress_while_metadata_registration_is_stalled() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (first, repo) = repo_at(&root, "first");
    let (second, other) = repo_at(&root, "second");
    let (tx, rx) = mpsc::channel();
    let mut watcher = make_watcher(&tx).unwrap();
    let installed = Arc::clone(&watcher.installed);
    // Hold the first wake. The second request must still reach a scanner
    // with the registration queue full.
    let (wake, pending) = mpsc::sync_channel(1);
    let resume = std::mem::replace(&mut watcher.wake, wake);
    let state = State::new(Some(watcher), open_memory_db().unwrap());
    let actor = spawn_actor(tx.clone(), move || {
        run_inner(rx, Duration::from_mins(1), state);
    })
    .unwrap();
    // Disconnect before joining the actor if a blocking send regresses.
    let queued = pending;
    let check = |path: &Path, untracked| {
        let reply = handle_prompt_status(path, &tx, Duration::from_secs(1), false);
        assert!(
            matches!(&reply, Response::Status(Some(s)) if s.untracked == untracked),
            "{path:?}: {reply:?}"
        );
    };
    check(&first, 0);
    std::fs::write(second.join("a"), "new").unwrap();
    check(&second, 1);
    assert!(installed.read().unwrap().is_empty());

    // Registration must also invalidate a snapshot that missed an edit
    // during the gap, even though the snapshot is still inside its TTL.
    std::fs::write(first.join("b"), "new").unwrap();
    queued.try_recv().unwrap();
    resume.send(()).unwrap();
    let roots = HashSet::from([repo.path().to_owned(), other.path().to_owned()]);
    let deadline = Instant::now() + TEST_WAIT;
    while *installed.read().unwrap() != roots {
        assert!(
            Instant::now() < deadline,
            "metadata watches never installed"
        );
        std::thread::yield_now();
    }
    check(&first, 1);
    actor.join().unwrap();
}

#[test]
fn one_stalled_worker_leaves_capacity_for_a_quiet_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (slow, _) = repo_at(&root, "slow");
    let (noisy, _) = repo_at(&root, "noisy");
    let (quiet, _) = repo_at(&root, "quiet");
    let workers = Workers::start(HashSet::from([slow.clone()]));
    workers.warm(&slow);
    let stalled = workers.next_paused();
    assert_eq!(stalled.workdir, slow);

    // Place a burst of duplicate requests into the real state actor while
    // one worker remains blocked. A second repo must still get a scan.
    for _ in 0..64 {
        workers.warm(&noisy);
    }
    let reply = handle_prompt_status(&quiet, &workers.tx, TEST_WAIT, false);
    assert!(matches!(reply, Response::Status(Some(status)) if status.repo_name == "quiet"));
    stalled.release.send(()).unwrap();
}

#[test]
fn saturated_queue_rejects_new_work_without_losing_fifo_or_duplicate_waiters() {
    let mut state = State::new(None, open_memory_db().unwrap());
    state
        .refreshing
        .extend((0..MAX_REFRESHES).map(|i| PathBuf::from(format!("/busy-{i}"))));
    let (tx, _rx) = mpsc::channel();
    let job = |i| {
        let root = PathBuf::from(format!("/pending-{i}"));
        GitRefresh {
            git_dir: root.join(".git"),
            common_dir: root.join(".git"),
            workdir: root,
            tx: tx.clone(),
        }
    };
    for i in 0..MAX_WATCHES {
        state.queue_refresh(job(i), None);
    }
    let (reply, _result) = mpsc::channel();
    state.queue_refresh(
        job(0),
        Some(ColdWaiter {
            requested: Instant::now(),
            deadline: Instant::now() + TEST_WAIT,
            join_stamp: None,
            reply,
        }),
    );
    for i in MAX_WATCHES..(MAX_WATCHES * 2) {
        state.queue_refresh(job(i), None);
    }
    assert_eq!(state.refresh_queue.len(), MAX_WATCHES);
    assert_eq!(state.refresh_waiters.len(), MAX_WATCHES);
    assert_eq!(state.refresh_waiters[&job(0).workdir].len(), 1);
    for (i, queued) in state.refresh_queue.iter().enumerate() {
        assert_eq!(queued.workdir, job(i).workdir);
    }
}

#[test]
fn saturated_workers_fall_back_then_resume_fifo_without_overwriting_newer_status() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let blockers: Vec<_> = (0..MAX_REFRESHES)
        .map(|id| repo_at(&root, &format!("blocked-{id}")))
        .collect();
    let (quiet, quiet_repo) = repo_at(&root, "quiet");
    let (trailing, _) = repo_at(&root, "trailing");
    let pause_worktrees = blockers
        .iter()
        .map(|(workdir, _)| workdir.clone())
        .chain([quiet.clone(), trailing.clone()])
        .collect();
    let workers = Workers::start(pause_worktrees);
    for (workdir, _) in &blockers {
        workers.warm(workdir);
    }
    let mut stalled: Vec<_> = (0..MAX_REFRESHES).map(|_| workers.next_paused()).collect();
    assert_eq!(
        stalled
            .iter()
            .map(|scan| &scan.workdir)
            .collect::<HashSet<_>>(),
        blockers.iter().map(|(path, _)| path).collect()
    );
    let (reply, answers) = mpsc::channel();
    let prompt_dir = quiet.clone();
    let prompt_tx = workers.tx.clone();
    let budgets = [
        Duration::ZERO,
        super::super::LEGACY_PROMPT_WAIT,
        super::super::DEFAULT_PROMPT_WAIT,
    ];
    let caller = std::thread::spawn(move || {
        for wait in budgets {
            let answer = handle_prompt_status(&prompt_dir, &prompt_tx, wait, false);
            if reply.send(answer).is_err() {
                break;
            }
        }
    });
    for wait in budgets {
        assert_eq!(
            answers
                .recv_timeout(TEST_WAIT)
                .expect("prompt waited on a stalled worker"),
            Response::Branch(RepoStatus::branch_only(&quiet_repo)),
            "expected fallback while all slots are retained, wait={wait:?}",
        );
        assert_eq!(workers.cached(&quiet, quiet_repo.path()), None);
    }
    caller.join().unwrap();
    workers.warm(&trailing);
    assert!(
        workers.paused.try_recv().is_err(),
        "started work with no free slot"
    );

    // The blocked worker has a clean result. A newer standalone request
    // can still find and cache a change while all background slots are busy.
    let older = stalled.pop().unwrap();
    let git_dir = older.workdir.join(".git");
    std::fs::write(older.workdir.join("new-file"), "new contents").unwrap();
    let Response::Status(Some(newer)) = handle_status(&older.workdir, &workers.tx) else {
        panic!("expected standalone status while the pool is stalled");
    };
    assert_eq!(newer.untracked, 1);
    assert_eq!(
        workers.cached(&older.workdir, &git_dir),
        Some(newer.clone())
    );

    older.release.send(()).unwrap();
    // Starting the queued quiet repo proves the actor processed the old
    // completion. The other three workers are still blocked.
    let quiet_scan = workers.next_paused();
    assert_eq!(quiet_scan.workdir, quiet);
    assert_eq!(workers.cached(&older.workdir, &git_dir), Some(newer));
    quiet_scan.release.send(()).unwrap();
    let trailing_scan = workers.next_paused();
    assert_eq!(
        trailing_scan.workdir, trailing,
        "quiet was queued more than once"
    );
    assert!(workers.cached(&quiet, quiet_repo.path()).is_some());
    trailing_scan.release.send(()).unwrap();
    for scan in stalled {
        scan.release.send(()).unwrap();
    }
}

#[test]
fn shutdown_reaps_a_blocked_scanner_before_returning() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, _repo) = repo_at(&tmp.path().canonicalize().unwrap(), "work");
    let workers = Workers::with_scan(
        HashSet::new(),
        Some(Arc::new(|workdir, _, cancel, budget| {
            let mut command = std::process::Command::new("/bin/sh");
            command
                .args(["-c", r#"echo "$$" > "$1"; exec sleep 30"#, "scanner"])
                .arg(workdir.join("scanner.pid"));
            git_scan::supervise(command, budget, cancel)
        })),
    );
    workers.warm(&root);
    let deadline = Instant::now() + TEST_WAIT;
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(root.join("scanner.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "scanner never started");
        std::thread::sleep(Duration::from_millis(5));
    };
    let start = Instant::now();
    workers.actor.join().unwrap();
    let elapsed = start.elapsed();
    // SAFETY: signal zero only checks the fixture child's existence.
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "scanner outlived its owner"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "shutdown waited for scan timeout: {elapsed:?}"
    );
}

#[test]
fn timed_out_processes_are_reaped_and_queued_scan_recovers_without_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let blockers: HashSet<_> = (0..MAX_REFRESHES)
        .map(|id| repo_at(&root, &format!("blocked-{id}")).0)
        .collect();
    let (quiet, quiet_repo) = repo_at(&root, "quiet");
    let scan_blockers = blockers.clone();
    let workers = Workers::with_scan(
        HashSet::new(),
        Some(Arc::new(move |workdir, git_dir, cancel, _| {
            if !scan_blockers.contains(workdir) {
                return git_scan::compute(workdir, git_dir);
            }
            let status = Response::Status(Some(RepoStatus::compute(
                &mut git2::Repository::open(workdir).unwrap(),
            )));
            // Emit a valid snapshot and then stop, without closing stdout
            // or exiting. The supervisor must discard the buffered snapshot.
            let mut command = std::process::Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    r#"echo "$$" > "$1"; printf '%s\n' "$2"; kill -STOP "$$""#,
                    "scan",
                ])
                .arg(workdir.join("scanner.pid"))
                .arg(crate::daemon::proto::encode_response(&status));
            // The deadline includes process startup. Leave a loaded build
            // time to run the shell before the timeout kills it.
            git_scan::supervise(command, Deadline::after(Duration::from_secs(2)), cancel)
        })),
    );
    for blocked in &blockers {
        workers.warm(blocked);
    }
    let started = Instant::now() + TEST_WAIT;
    for blocked in &blockers {
        while !blocked.join("scanner.pid").exists() {
            assert!(
                Instant::now() < started,
                "scanner for {blocked:?} never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let branch = handle_prompt_status(&quiet, &workers.tx, super::super::LEGACY_PROMPT_WAIT, false);
    assert_eq!(
        branch,
        Response::Branch(RepoStatus::branch_only(&quiet_repo))
    );

    let recovered = handle_prompt_status(&quiet, &workers.tx, TEST_WAIT, false);
    assert!(matches!(recovered, Response::Status(Some(status)) if status.repo_name == "quiet"));
    // The healthy scan only needs one slot. Wait until every supervisor
    // has reaped its own child, then verify no timeout installed a result.
    let deadline = Instant::now() + TEST_WAIT;
    for blocked in blockers {
        let pid: libc::pid_t = std::fs::read_to_string(blocked.join("scanner.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: Signal 0 only checks whether the fixture PID exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(Instant::now() < deadline, "scanner {pid} was not reaped");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(workers.cached(&blocked, &blocked.join(".git")), None);
    }
}

#[test]
fn dispatch_restores_an_evicted_watch_before_the_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workdir, repo) = repo_at(&root, "queued");
    let git_dir = repo.path().to_path_buf();
    let mut state = State::new(None, open_memory_db().unwrap());
    let occupied: Vec<_> = (0..MAX_REFRESHES)
        .map(|id| root.join(format!("held-{id}")))
        .collect();
    state.refreshing.extend(occupied.iter().cloned());
    let (tx, rx) = mpsc::channel();
    state.queue_refresh(
        GitRefresh {
            workdir: workdir.clone(),
            common_dir: git_dir.clone(),
            git_dir: git_dir.clone(),
            tx,
        },
        None,
    );
    state.evict_lru();
    assert!(!state.watches.contains_key(&workdir));

    state.refreshing.remove(&occupied[0]);
    state.start_refreshes();
    assert!(state.watches.contains_key(&workdir));
    let StateMsg::PromptRefreshDone {
        computed_at,
        status,
        ..
    } = rx.recv_timeout(TEST_WAIT).unwrap()
    else {
        panic!("expected a scan result");
    };
    assert!(status.is_some());
    state.invalidate_for_event_paths(&[git_dir.join("HEAD")]);
    state.finish_refresh(
        workdir.clone(),
        &git_dir,
        computed_at,
        MetadataStamp::default(),
        status,
    );
    assert!(!state.cache.contains_key(&workdir));
}

#[test]
fn queued_scan_keeps_the_new_git_directory_after_another_eviction() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workdir, repo) = repo_at(&root, "queued");
    let old_dir = workdir.join(".git");
    let new_dir = root.join("relocated.git");
    repo.config()
        .unwrap()
        .set_str("core.worktree", workdir.to_str().unwrap())
        .unwrap();
    let mut state = State::new(None, open_memory_db().unwrap());
    let occupied: Vec<_> = (0..MAX_REFRESHES)
        .map(|id| root.join(format!("held-{id}")))
        .collect();
    state.refreshing.extend(occupied.iter().cloned());
    let (tx, rx) = mpsc::channel();
    state.queue_refresh(
        GitRefresh {
            workdir: workdir.clone(),
            common_dir: old_dir.clone(),
            git_dir: old_dir.clone(),
            tx,
        },
        None,
    );

    std::fs::rename(&old_dir, &new_dir).unwrap();
    std::fs::write(&old_dir, format!("gitdir: {}\n", new_dir.display())).unwrap();
    let discovered = git2::Repository::open(&workdir).unwrap();
    assert_eq!(discovered.path(), new_dir);
    state.observe_git_dir(
        discovered.path(),
        &workdir,
        Instant::now(),
        discovered.path(),
    );
    state.evict_lru();
    assert!(!state.watches.contains_key(&workdir));
    state.refreshing.remove(&occupied[0]);
    state.start_refreshes();
    let StateMsg::PromptRefreshDone {
        git_dir, status, ..
    } = rx.recv_timeout(TEST_WAIT).unwrap()
    else {
        panic!("expected a scan result from the relocated Git directory");
    };
    assert_eq!(git_dir, new_dir);
    assert!(status.is_some());
}

#[test]
fn unwinding_scans_return_every_slot_and_resume_the_queue() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut state = State::new(None, open_memory_db().unwrap());
    state.after_scan = Some(Arc::new(|_, _| panic!("injected after scan")));
    for i in 0..=MAX_REFRESHES {
        let (workdir, repo) = repo_at(&root, &i.to_string());
        state.queue_refresh(
            GitRefresh {
                workdir,
                git_dir: repo.path().to_owned(),
                common_dir: repo.path().to_owned(),
                tx: tx.clone(),
            },
            None,
        );
    }
    assert_eq!(state.refresh_queue.len(), 1);
    state.after_scan = None;
    let healthy = root.join(MAX_REFRESHES.to_string());
    for _ in 0..=MAX_REFRESHES {
        let StateMsg::PromptRefreshDone {
            workdir,
            git_dir,
            computed_at,
            stamp,
            status,
            tx,
        } = rx
            .recv_timeout(TEST_WAIT)
            .expect("worker lost its completion")
        else {
            panic!("expected completion")
        };
        assert_eq!(status.is_some(), workdir == healthy);
        state.complete_refresh(workdir, git_dir, computed_at, stamp, status, tx);
    }
    drop(std::mem::take(&mut state.refresh_jobs));
    assert!(rx.try_recv().is_err());
    assert!(state.refreshing.is_empty());
    assert!(state.scan_started.is_empty());
    assert!(state.refresh_waiters.is_empty());
    assert!(state.refresh_queue.is_empty());
    assert_eq!(state.cache.len(), 1);
    assert!(state.cache.contains_key(&healthy));
}
