//! Bounded worktree watches for live shell subscriptions. Directory discovery
//! and watch reconfiguration run outside the prompt cache actor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use notify::event::Flag;
use notify::{Event, EventKind, PathOp, RecommendedWatcher, Watcher};

use super::state::{StateMsg, excludes_file, is_fs_change, worktree_watch_dirs_for_repo};

const MAX_LIVE_WORKTREES: usize = 8;
const MAX_DIRS_PER_WORKTREE: usize = 128;

pub(super) struct WorktreeWatches {
    tx: Sender<Message>,
    _worker: super::lifecycle::Worker,
}

enum Message {
    Add(u64, PathBuf),
    Remove(u64),
    Observe { root: PathBuf, replan: bool },
    Changed(PathBuf, u64, Event),
    Stop,
}

struct ActiveWatch {
    _watcher: RecommendedWatcher,
    dirs: HashSet<PathBuf>,
    excludes: Option<PathBuf>,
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
        let stop = tx.clone();
        let worker = super::lifecycle::Worker::spawn(
            "chevrond-worktree-watches",
            move || {
                let _ = stop.send(Message::Stop);
            },
            move || {
                let mut subscriptions = HashMap::new();
                let mut pending = HashMap::new();
                let mut worktrees = BTreeMap::<PathBuf, Worktree>::new();
                let mut next_generation = 0u64;

                while let Ok(message) = rx.recv() {
                    match message {
                        Message::Add(id, cwd) => {
                            if let Some((root, repo)) = discover(&cwd) {
                                subscriptions.insert(id, root.clone());
                                attach(&mut worktrees, root, repo);
                            } else {
                                pending.insert(id, cwd);
                                continue;
                            }
                        }
                        Message::Observe { root, replan } => {
                            if replan
                                && let Some(tree) = worktrees.get_mut(&root)
                                && tree.watch.is_some()
                            {
                                next_generation = next_generation.wrapping_add(1);
                                configure(&root, tree, &events, next_generation);
                            }
                            if pending.is_empty() {
                                continue;
                            }
                            pending.retain(|&id, cwd| {
                                if cwd.starts_with(&root)
                                    && let Some((found, repo)) = discover(cwd)
                                {
                                    subscriptions.insert(id, found.clone());
                                    attach(&mut worktrees, found, repo);
                                    return false;
                                }
                                true
                            });
                        }
                        Message::Remove(id) => {
                            pending.remove(&id);
                            let Some(root) = subscriptions.remove(&id) else {
                                continue;
                            };
                            detach(&mut worktrees, &root);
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
            },
        )
        .ok()?;
        Some(Self {
            tx,
            _worker: worker,
        })
    }

    pub(super) fn add(&self, id: u64, cwd: PathBuf) {
        let _ = self.tx.send(Message::Add(id, cwd));
    }

    pub(super) fn observe(&self, root: PathBuf, replan: bool) {
        let _ = self.tx.send(Message::Observe { root, replan });
    }

    pub(super) fn remove(&self, id: u64) {
        let _ = self.tx.send(Message::Remove(id));
    }
}

fn detach(worktrees: &mut BTreeMap<PathBuf, Worktree>, root: &Path) {
    if let Some(tree) = worktrees.get_mut(root) {
        tree.subscribers -= 1;
        if tree.subscribers == 0 {
            worktrees.remove(root);
        }
    }
}

fn attach(worktrees: &mut BTreeMap<PathBuf, Worktree>, root: PathBuf, repo: git2::Repository) {
    let tree = worktrees.entry(root).or_insert(Worktree {
        repo,
        subscribers: 0,
        watch: None,
    });
    tree.subscribers += 1;
}

fn discover(cwd: &Path) -> Option<(PathBuf, git2::Repository)> {
    if !cwd.is_absolute() {
        return None;
    }
    let repo = git2::Repository::discover(cwd).ok()?;
    Some((repo.workdir()?.canonicalize().ok()?, repo))
}

fn configure(root: &Path, tree: &mut Worktree, events: &Sender<Message>, generation: u64) {
    let dirs = list_dirs(root, tree);
    // Keep the filename intact across atomic replacements. Filesystem
    // notifications use the physical spelling of the parent directory.
    let excludes = excludes_file(&tree.repo)
        .and_then(|path| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)));
    if tree
        .watch
        .as_ref()
        .is_none_or(|watch| watch.dirs != dirs || watch.excludes != excludes)
    {
        replace_watch(root, tree, &dirs, excludes, events, generation);
    }
}

fn list_dirs(root: &Path, tree: &mut Worktree) -> HashSet<PathBuf> {
    if let Ok(repo) = git2::Repository::open(root) {
        tree.repo = repo;
    }
    worktree_watch_dirs_for_repo(&tree.repo, root, MAX_DIRS_PER_WORKTREE)
        .unwrap_or_else(|| vec![root.to_path_buf()])
        .into_iter()
        .collect()
}

fn replace_watch(
    root: &Path,
    tree: &mut Worktree,
    dirs: &HashSet<PathBuf>,
    excludes: Option<PathBuf>,
    events: &Sender<Message>,
    generation: u64,
) {
    // Drop the previous set before starting another so reconfiguration
    // cannot temporarily exceed the directory budget.
    tree.watch = None;
    tree.watch =
        open_watch(root, dirs.clone(), excludes.clone(), events, generation).or_else(|| {
            open_watch(
                root,
                HashSet::from([root.to_path_buf()]),
                excludes,
                events,
                generation,
            )
        });
    // A directory created or removed between the listing and the start of the
    // watch raises no event, so compare again now that the watch is running.
    // Queue the repair instead of looping so that constant directory churn in
    // one worktree cannot hold up the others.
    if list_dirs(root, tree) != *dirs {
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        let _ = events.send(Message::Changed(root.to_path_buf(), generation, rescan));
    }
}

fn open_watch(
    root: &Path,
    dirs: HashSet<PathBuf>,
    excludes: Option<PathBuf>,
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
    // Watch the parent so renaming a replacement into place keeps working.
    // Failure to watch external rules must not drop the worktree watches.
    if let Some(parent) = excludes.as_deref().and_then(Path::parent)
        && !dirs.contains(parent)
        && dirs.len() < MAX_DIRS_PER_WORKTREE
    {
        let _ = watcher.watch(parent, notify::RecursiveMode::NonRecursive);
    }
    Some(ActiveWatch {
        excludes,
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
        if watch.excludes.as_ref() == Some(path) {
            return (true, true);
        }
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

    /// Start a watch from a listing that `change` has made stale, then do what
    /// the watch thread does with the rescan. Returns the watched directories.
    fn watched_after_stale_listing(root: &Path, change: impl FnOnce()) -> HashSet<PathBuf> {
        let (events, rx) = mpsc::channel();
        let mut tree = Worktree {
            repo: git2::Repository::init(root).unwrap(),
            subscribers: 1,
            watch: None,
        };
        let rescan = || {
            rx.try_iter().find_map(|message| match message {
                Message::Changed(_, generation, event) if event.need_rescan() => {
                    Some((generation, event))
                }
                _ => None,
            })
        };

        let listed = list_dirs(root, &mut tree);
        change();
        replace_watch(root, &mut tree, &listed, None, &events, 1);

        let (generation, event) = rescan().expect("the stale listing went unnoticed");
        let watch = tree.watch.as_ref().unwrap();
        assert_eq!(generation, watch.generation);
        assert_eq!(classify(root, &tree, watch, &event), (true, true));
        configure(root, &mut tree, &events, 2);
        assert!(rescan().is_none(), "a listing that held was repeated");
        tree.watch.unwrap().dirs
    }

    #[test]
    fn directory_created_while_the_watch_starts_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let late = root.join("late");
        let dirs = watched_after_stale_listing(&root, || std::fs::create_dir(&late).unwrap());
        assert_eq!(dirs, HashSet::from([root, late]));
    }

    #[test]
    fn directory_removed_while_the_watch_starts_leaves_the_rest_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (kept, gone) = (root.join("kept"), root.join("gone"));
        std::fs::create_dir(&kept).unwrap();
        std::fs::create_dir(&gone).unwrap();
        let dirs = watched_after_stale_listing(&root, || std::fs::remove_dir(&gone).unwrap());
        assert_eq!(dirs, HashSet::from([root, kept]));
    }
}
