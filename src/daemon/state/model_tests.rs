use super::{MAX_STALE_AGE, MetadataStamp, State, TTL, open_memory_db};
use crate::daemon::proto::Response;
use crate::segments::git::RepoStatus;
use proptest::prelude::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
enum Event {
    Begin { worktree: usize, worker: usize },
    Complete { worker: usize },
    Invalidate { worktree: usize, changes_head: bool },
    CheckoutBeforeWatcher { worktree: usize },
    IgnoreLockfile { worktree: usize },
    MoveGitDir { worktree: usize },
    Read { worktree: usize },
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        3 => (0..2_usize, 0..4_usize).prop_map(|(worktree, worker)| Event::Begin { worktree, worker }),
        3 => (0..4_usize).prop_map(|worker| Event::Complete { worker }),
        2 => (0..2_usize, any::<bool>()).prop_map(|(worktree, changes_head)| Event::Invalidate {
            worktree, changes_head
        }),
        1 => (0..2_usize).prop_map(|worktree| Event::CheckoutBeforeWatcher { worktree }),
        1 => (0..2_usize).prop_map(|worktree| Event::IgnoreLockfile { worktree }),
        1 => (0..2_usize).prop_map(|worktree| Event::MoveGitDir { worktree }),
        2 => (0..2_usize).prop_map(|worktree| Event::Read { worktree }),
    ]
}

#[derive(Clone, Copy, Debug)]
struct Scan {
    worktree: usize,
    git_dir: usize,
    head: bool,
    generation: u32,
    id: u32,
    started: Instant,
}

impl Scan {
    fn status(self) -> RepoStatus {
        RepoStatus {
            repo_name: format!("worktree{}", self.worktree),
            branch: branch(self.head).to_string(),
            // A scan's unique value detects an older scan replacing a newer
            // result even when both ran on the same branch.
            untracked: self.id,
            ..RepoStatus::default()
        }
    }
}

#[derive(Default)]
struct Worktree {
    git_dir: usize,
    head: bool,
    generation: u32,
    cache: Option<(Scan, Instant)>,
}

fn branch(head: bool) -> &'static str {
    if head { "topic" } else { "main" }
}

fn gitdir(worktree: usize, location: usize) -> PathBuf {
    PathBuf::from(format!("/gitdirs/{worktree}/{location}"))
}

fn expected_reply(repo: &Worktree, now: Instant) -> Response {
    let Some((scan, _installed)) = repo.cache else {
        return Response::Refreshing(None);
    };
    // An invalidated snapshot is known to be outdated and is never served.
    if scan.git_dir != repo.git_dir
        || scan.head != repo.head
        || scan.generation != repo.generation
        || now.duration_since(scan.started) >= MAX_STALE_AGE
    {
        return Response::Refreshing(None);
    }
    if now.duration_since(scan.started) < TTL {
        Response::Status(Some(scan.status()))
    } else {
        Response::Recent(scan.status())
    }
}

#[test]
fn a_scan_from_before_eviction_does_not_resurrect_invalidated_counts() {
    let mut state = State::new(None, open_memory_db().unwrap());
    let worktree = PathBuf::from("/worktrees/0");
    let directory = gitdir(0, 0);
    let began = Instant::now();
    let old = Scan {
        worktree: 0,
        git_dir: 0,
        head: false,
        generation: 0,
        id: 1,
        started: began,
    };
    state.register_watch(&directory, &worktree, Instant::now(), &directory);
    state.last_query.insert(worktree.clone(), began);

    state.invalidate_at(&[directory.join("HEAD")], began + Duration::from_nanos(1));
    state.evict_lru();
    assert!(!state.cache.contains_key(&worktree));

    state.insert(&worktree, &directory, old.status(), began);
    assert!(
        !state.cache.contains_key(&worktree),
        "a completion from before eviction installed an invalidated snapshot"
    );
    let evicted = state.last_eviction.unwrap();
    assert!(!state.insert(&worktree, &directory, old.status(), evicted));
    assert!(!state.last_query.contains_key(&worktree));
    assert!(!state.watches.contains_key(&worktree));
    let after_eviction = evicted + Duration::from_nanos(1);
    let new = Scan {
        started: after_eviction,
        id: 2,
        ..old
    };
    assert!(state.insert_at(
        &worktree,
        &directory,
        new.status(),
        after_eviction,
        MetadataStamp::default(),
        after_eviction
    ));
    assert_eq!(state.cache[&worktree].status, new.status());
}

#[test]
fn a_tracked_scan_installs_after_unrelated_evictions() {
    let mut state = State::new(None, open_memory_db().unwrap());
    let quiet = PathBuf::from("/quiet");
    let quiet_git = quiet.join(".git");
    let began = Instant::now();
    state.refreshing.insert(quiet.clone());
    state.register_watch(&quiet_git, &quiet, Instant::now(), &quiet_git);
    state.last_query.insert(quiet.clone(), began);

    for id in 0..3 {
        let other = PathBuf::from(format!("/other/{id}"));
        state.register_watch(
            &other.join(".git"),
            &other,
            Instant::now(),
            &other.join(".git"),
        );
        state.last_query.insert(other.clone(), Instant::now());
        state.evict_lru();
        assert!(!state.last_query.contains_key(&other));
    }

    let status = RepoStatus {
        branch: "main".into(),
        untracked: 42,
        ..RepoStatus::default()
    };
    state.finish_refresh(
        quiet.clone(),
        &quiet_git,
        began,
        MetadataStamp::default(),
        Some(status.clone()),
    );
    assert_eq!(state.cache[&quiet].status, status);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn git_cache_matches_reference_over_message_orderings(
        history in prop::collection::vec(
            (prop::sample::select(vec![1, 99, 100, 101, 1_000, 31_000]), event()),
            1..100,
        )
    ) {
        let mut state = State::new(None, open_memory_db().unwrap());
        let mut worktrees = [Worktree::default(), Worktree::default()];
        let mut workers = [None; 4];
        let paths = [PathBuf::from("/worktrees/0"), PathBuf::from("/worktrees/1")];
        let mut now = Instant::now();
        for (w, path) in paths.iter().enumerate() {
            state.register_watch(&gitdir(w, 0), path, now, &gitdir(w, 0));
        }

        for (step, (elapsed, event)) in history.into_iter().enumerate() {
            now += Duration::from_millis(elapsed);
            match event {
                Event::Begin { worktree, worker } if workers[worker].is_none() => {
                    let repo = &worktrees[worktree];
                    workers[worker] = Some(Scan {
                        worktree,
                        git_dir: repo.git_dir,
                        head: repo.head,
                        generation: repo.generation,
                        id: u32::try_from(step).unwrap() + 1,
                        started: now,
                    });
                }
                Event::Complete { worker } => {
                    if let Some(scan) = workers[worker].take() {
                        let repo = &mut worktrees[scan.worktree];
                        let accepted = scan.generation == repo.generation
                            && repo.cache.is_none_or(|(prior, _)| scan.id >= prior.id);
                        let actual = state.insert_at(&paths[scan.worktree], &gitdir(scan.worktree, scan.git_dir), scan.status(), scan.started, MetadataStamp::default(), now);
                        prop_assert_eq!(actual, accepted, "completion at step {}", step);
                        if accepted {
                            repo.cache = Some((scan, now));
                        }
                    }
                }
                Event::Invalidate { worktree, changes_head } => {
                    let repo = &mut worktrees[worktree];
                    if changes_head {
                        repo.head = !repo.head;
                    }
                    repo.generation += 1;
                    state.invalidate_at(&[gitdir(worktree, repo.git_dir).join("HEAD")], now);
                }
                Event::CheckoutBeforeWatcher { worktree } => {
                    worktrees[worktree].head = !worktrees[worktree].head;
                }
                Event::IgnoreLockfile { worktree } => {
                    let location = worktrees[worktree].git_dir;
                    state.invalidate_at(&[gitdir(worktree, location).join("index.lock")], now);
                }
                Event::MoveGitDir { worktree } => {
                    let repo = &mut worktrees[worktree];
                    // Return to a previously observed path on every second move.
                    repo.git_dir ^= 1;
                    repo.generation += 1;
                    state.register_watch(&gitdir(worktree, repo.git_dir), &paths[worktree], now, &gitdir(worktree, repo.git_dir));
                }
                Event::Read { worktree } => {
                    let repo = &worktrees[worktree];
                    let actual = state.prompt_status_at(
                        &paths[worktree],
                        &gitdir(worktree, repo.git_dir),
                        (branch(repo.head), false),
                        TTL,
                        now,
                    );
                    prop_assert_eq!(actual, expected_reply(repo, now), "read at step {}", step);
                }
                Event::Begin { .. } => {}
            }

            for (worktree, repo) in worktrees.iter().enumerate() {
                let actual = state.prompt_status_at(
                    &paths[worktree],
                    &gitdir(worktree, repo.git_dir),
                    (branch(repo.head), false),
                    TTL,
                    now,
                );
                prop_assert_eq!(actual, expected_reply(repo, now), "worktree {} at step {}", worktree, step);
            }
        }
    }
}
