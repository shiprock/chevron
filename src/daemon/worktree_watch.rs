//! Bounded worktree watches for live shell subscriptions. Directory discovery
//! and watch reconfiguration run outside the prompt cache actor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use notify::{Event, PathOp, RecommendedWatcher, Watcher};

use super::state::{StateMsg, is_fs_change, worktree_watch_dirs_for_repo};

const MAX_LIVE_WORKTREES: usize = 8;
const MAX_DIRS_PER_WORKTREE: usize = 128;

pub(super) struct WorktreeWatches(Sender<Message>);

enum Message {
    Add(u64, PathBuf),
    Remove(u64),
    Changed(PathBuf, u64, Event),
    Stop,
}

struct ActiveWatch {
    _watcher: RecommendedWatcher,
    dirs: HashSet<PathBuf>,
    generation: u64,
}

struct Worktree {
    repo: git2::Repository,
    subscribers: usize,
    watch: Option<ActiveWatch>,
}

impl WorktreeWatches {
    pub(super) fn spawn(state: Sender<StateMsg>) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let events = tx.clone();
        std::thread::Builder::new()
            .name("chevrond-worktree-watches".into())
            .spawn(move || {
                let mut subscriptions = HashMap::new();
                let mut worktrees = BTreeMap::<PathBuf, Worktree>::new();
                let mut next_generation = 0u64;

                while let Ok(message) = rx.recv() {
                    match message {
                        Message::Add(id, cwd) => {
                            let Some((root, repo)) = discover(&cwd) else {
                                continue;
                            };
                            subscriptions.insert(id, root.clone());
                            let tree = worktrees.entry(root).or_insert(Worktree {
                                repo,
                                subscribers: 0,
                                watch: None,
                            });
                            tree.subscribers += 1;
                        }
                        Message::Remove(id) => {
                            let Some(root) = subscriptions.remove(&id) else {
                                continue;
                            };
                            if let Some(tree) = worktrees.get_mut(&root) {
                                tree.subscribers -= 1;
                                if tree.subscribers == 0 {
                                    worktrees.remove(&root);
                                }
                            }
                        }
                        Message::Changed(root, generation, event) => {
                            if let Some(tree) = worktrees.get_mut(&root)
                                && let Some(watch) = tree.watch.as_ref()
                                && watch.generation == generation
                            {
                                let (changed, topology) = classify(&root, tree, watch, &event);
                                if topology {
                                    next_generation = next_generation.wrapping_add(1);
                                    configure(&root, tree, &events, next_generation);
                                }
                                if changed {
                                    let _ = state.send(StateMsg::WorktreeChanged(root));
                                }
                            }
                            continue;
                        }
                        Message::Stop => break,
                    }

                    let mut available = MAX_LIVE_WORKTREES
                        - worktrees
                            .values()
                            .filter(|tree| tree.watch.is_some())
                            .count();
                    for (root, tree) in worktrees
                        .iter_mut()
                        .filter(|(_, tree)| tree.watch.is_none())
                    {
                        if available == 0 {
                            break;
                        }
                        next_generation = next_generation.wrapping_add(1);
                        configure(root, tree, &events, next_generation);
                        if tree.watch.is_some() {
                            available -= 1;
                            // An edit may have landed before registration completed.
                            let _ = state.send(StateMsg::WorktreeChanged(root.clone()));
                        }
                    }
                }
            })
            .ok()?;
        Some(Self(tx))
    }

    pub(super) fn add(&self, id: u64, cwd: PathBuf) {
        let _ = self.0.send(Message::Add(id, cwd));
    }

    pub(super) fn remove(&self, id: u64) {
        let _ = self.0.send(Message::Remove(id));
    }
}

impl Drop for WorktreeWatches {
    fn drop(&mut self) {
        let _ = self.0.send(Message::Stop);
    }
}

fn discover(cwd: &Path) -> Option<(PathBuf, git2::Repository)> {
    if !cwd.is_absolute() {
        return None;
    }
    let repo = git2::Repository::discover(cwd).ok()?;
    Some((repo.workdir()?.canonicalize().ok()?, repo))
}

fn configure(root: &Path, tree: &mut Worktree, events: &Sender<Message>, generation: u64) {
    if let Ok(repo) = git2::Repository::open(root) {
        tree.repo = repo;
    }
    let dirs: HashSet<_> = worktree_watch_dirs_for_repo(&tree.repo, root, MAX_DIRS_PER_WORKTREE)
        .unwrap_or_else(|| vec![root.to_path_buf()])
        .into_iter()
        .collect();
    if tree.watch.as_ref().is_some_and(|watch| watch.dirs == dirs) {
        return;
    }

    // Drop the previous set before starting another so reconfiguration
    // cannot temporarily exceed the directory budget.
    tree.watch = None;
    tree.watch = open_watch(root, dirs, events, generation).or_else(|| {
        open_watch(
            root,
            HashSet::from([root.to_path_buf()]),
            events,
            generation,
        )
    });
}

fn open_watch(
    root: &Path,
    dirs: HashSet<PathBuf>,
    events: &Sender<Message>,
    generation: u64,
) -> Option<ActiveWatch> {
    let event_root = root.to_path_buf();
    let events = events.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        if let Ok(event) = event
            && (event.need_rescan() || is_fs_change(&event))
        {
            let _ = events.send(Message::Changed(event_root.clone(), generation, event));
        }
    })
    .ok()?;
    let paths = dirs.iter().map(PathOp::watch_non_recursive).collect();
    watcher.update_paths(paths).ok()?;
    Some(ActiveWatch {
        _watcher: watcher,
        dirs,
        generation,
    })
}

fn classify(root: &Path, tree: &Worktree, watch: &ActiveWatch, event: &Event) -> (bool, bool) {
    if event.need_rescan() {
        return (true, true);
    }
    let mut changed = false;
    let mut topology = false;
    for path in &event.paths {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        if relative.components().any(|part| part.as_os_str() == ".git") {
            continue;
        }
        let known_dir = watch.dirs.contains(path);
        if !known_dir
            && !path
                .parent()
                .is_some_and(|parent| watch.dirs.contains(parent))
        {
            continue;
        }
        if path.file_name().is_some_and(|name| name == ".gitignore") {
            changed = true;
            topology = true;
            continue;
        }
        let is_dir = path.is_dir();
        if !known_dir && tree.repo.is_path_ignored(relative).unwrap_or(false) {
            let tracked = !is_dir
                && tree
                    .repo
                    .index()
                    .is_ok_and(|index| index.get_path(relative, 0).is_some());
            if !tracked {
                continue;
            }
        }
        changed = true;
        // Directory self notifications can repeat on some backends. Replan
        // only when a directory enters or leaves the known set.
        topology |= is_dir != known_dir;
    }
    (changed, topology)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_live_worktree_falls_back_to_its_root_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = git2::Repository::init(&root).unwrap();
        for i in 0..MAX_DIRS_PER_WORKTREE {
            std::fs::create_dir(root.join(format!("dir-{i}"))).unwrap();
        }
        let (events, _rx) = mpsc::channel();
        let mut tree = Worktree {
            repo,
            subscribers: 1,
            watch: None,
        };
        configure(&root, &mut tree, &events, 1);
        let watch = tree.watch.as_ref().unwrap();
        assert_eq!(watch.dirs, HashSet::from([root.clone()]));
    }
}
