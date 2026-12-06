use super::*;
use crate::daemon::listener::{handle_prompt_status, handle_status, warm_worktree};

const TEST_WAIT: Duration = Duration::from_secs(5);

struct PausedScan {
    workdir: PathBuf,
    release: Sender<()>,
}

struct Workers {
    tx: Sender<StateMsg>,
    paused: Receiver<PausedScan>,
    actor: Option<JoinHandle<()>>,
}

impl Workers {
    fn start(pause_worktrees: HashSet<PathBuf>) -> Self {
        let (tx, rx) = mpsc::channel();
        let (paused_tx, paused) = mpsc::channel();
        let mut state = State::new(None, open_memory_db().unwrap());
        state.after_scan = Some(std::sync::Arc::new(move |workdir| {
            if pause_worktrees.contains(workdir) {
                let (release, wait) = mpsc::channel();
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
        let actor = std::thread::spawn(move || run_inner(rx, Duration::from_mins(1), state));
        Self {
            tx,
            paused,
            actor: Some(actor),
        }
    }

    fn next_paused(&self) -> PausedScan {
        self.paused
            .recv_timeout(TEST_WAIT)
            .expect("expected a blocked refresh worker")
    }

    fn cached(&self, workdir: &Path, git_dir: &Path) -> Option<RepoStatus> {
        let (reply, result) = mpsc::channel();
        self.tx
            .send(StateMsg::Get {
                workdir: workdir.to_path_buf(),
                git_dir: git_dir.to_path_buf(),
                reply,
            })
            .unwrap();
        result.recv_timeout(TEST_WAIT).unwrap()
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        let _ = self.tx.send(StateMsg::Shutdown);
        self.actor.take().unwrap().join().unwrap();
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
fn one_stalled_worker_leaves_capacity_for_a_quiet_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (slow, _) = repo_at(&root, "slow");
    let (noisy, _) = repo_at(&root, "noisy");
    let (quiet, _) = repo_at(&root, "quiet");
    let workers = Workers::start(HashSet::from([slow.clone()]));
    warm_worktree(&slow, &workers.tx);
    let stalled = workers.next_paused();
    assert_eq!(stalled.workdir, slow);

    // Place a burst of duplicate requests into the real state actor while
    // one worker remains blocked. A second repo must still get a scan.
    for _ in 0..64 {
        warm_worktree(&noisy, &workers.tx);
    }
    let reply = handle_prompt_status(&quiet, &workers.tx, TEST_WAIT);
    assert!(matches!(reply, Response::Status(Some(status)) if status.repo_name == "quiet"));
    stalled.release.send(()).unwrap();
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
        warm_worktree(workdir, &workers.tx);
    }
    let mut stalled: Vec<_> = (0..MAX_REFRESHES).map(|_| workers.next_paused()).collect();
    let (reply, answers) = mpsc::channel();
    let prompt_dir = quiet.clone();
    let prompt_tx = workers.tx.clone();
    let caller = std::thread::spawn(move || {
        for _ in 0..3 {
            let answer =
                handle_prompt_status(&prompt_dir, &prompt_tx, super::super::PROMPT_COLD_WAIT);
            if reply.send(answer).is_err() {
                break;
            }
        }
    });
    for _ in 0..3 {
        assert_eq!(
            answers
                .recv_timeout(TEST_WAIT)
                .expect("prompt waited on a stalled worker"),
            Response::Branch(RepoStatus::branch_only(&quiet_repo)),
        );
    }
    caller.join().unwrap();
    warm_worktree(&trailing, &workers.tx);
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
            git_dir: git_dir.clone(),
            repo: Some(repo),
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
    state.finish_refresh(workdir.clone(), &git_dir, computed_at, status);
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
            git_dir: old_dir.clone(),
            repo: Some(repo),
            tx,
        },
        None,
    );

    std::fs::rename(&old_dir, &new_dir).unwrap();
    std::fs::write(&old_dir, format!("gitdir: {}\n", new_dir.display())).unwrap();
    let discovered = git2::Repository::open(&workdir).unwrap();
    assert_eq!(discovered.path(), new_dir);
    state.observe_git_dir(discovered.path(), &workdir, Instant::now());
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
