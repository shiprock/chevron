//! Bounded worktree watches for live shell subscriptions. Directory discovery
//! and watch reconfiguration run outside the prompt cache actor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};

use notify::event::Flag;
use notify::{Event, EventKind, PathOp, RecommendedWatcher, Watcher};

use super::state::{PendingPaths, StateMsg, excludes_file, worktree_watch_dirs_for_repo};

const MAX_LIVE_WORKTREES: usize = 8;
const MAX_DIRS_PER_WORKTREE: usize = 128;

pub(super) struct WorktreeWatches {
    tx: Sender<Message>,
    _worker: super::lifecycle::Worker,
    pub(super) changes: Arc<PendingPaths>,
}

enum Message {
    Add(u64, PathBuf),
    Remove(u64),
    Observe { root: PathBuf, replan: bool },
    Changed,
    Stop,
}

// Each registration owns its own batch, so a callback from a replaced
// watcher can only cause a harmless wake. The wake is shared across all
// registrations, even during repeated reconfiguration.
struct WatchWake {
    tx: Sender<Message>,
    queued: AtomicBool,
}

impl WatchWake {
    fn new(tx: Sender<Message>) -> Arc<Self> {
        Arc::new(Self {
            tx,
            queued: AtomicBool::new(false),
        })
    }

    fn record(&self, pending: &PendingPaths, event: Event) {
        if pending.event(event) && !self.queued.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Message::Changed);
        }
    }

    fn drain(
        self: &Arc<Self>,
        worktrees: &mut BTreeMap<PathBuf, Worktree>,
        mut edited: impl FnMut(&Path),
    ) {
        // Rearm before draining. A concurrent edit either joins
        // this pass or queues another wake after the reset.
        self.queued.store(false, Ordering::Release);
        for (root, tree) in worktrees {
            let Some(watch) = &tree.watch else { continue };
            let (changed, topology) = watch
                .pending
                .take()
                .map_or((true, true), |paths| classify(root, tree, watch, &paths));
            if topology {
                configure(root, tree, self);
            }
            if changed {
                edited(root);
            }
        }
    }
}

struct ActiveWatch {
    _watcher: RecommendedWatcher,
    dirs: HashSet<PathBuf>,
    excludes: Option<PathBuf>,
    pending: Arc<PendingPaths>,
}

struct Worktree {
    repo: git2::Repository,
    subscribers: usize,
    watch: Option<ActiveWatch>,
}

impl WorktreeWatches {
    pub(super) fn spawn(state: Sender<StateMsg>) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let events = WatchWake::new(tx.clone());
        let changes = Arc::new(PendingPaths::default());
        let roots = changes.clone();
        let edited = move |root: &Path| {
            if roots.record([root.to_path_buf()]) {
                let _ = state.send(StateMsg::WorktreesReady);
            }
        };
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
                                configure(&root, tree, &events);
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
                        Message::Changed => {
                            events.drain(&mut worktrees, &edited);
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
                        configure(root, tree, &events);
                        if tree.watch.is_some() {
                            available -= 1;
                            // An edit may have landed before registration completed.
                            edited(root);
                        }
                    }
                }
            },
        )
        .ok()?;
        Some(Self {
            tx,
            _worker: worker,
            changes,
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

fn configure(root: &Path, tree: &mut Worktree, events: &Arc<WatchWake>) {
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
        replace_watch(root, tree, &dirs, excludes, events);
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
    events: &Arc<WatchWake>,
) {
    // Drop the previous set before starting another so reconfiguration
    // cannot temporarily exceed the directory budget.
    tree.watch = None;
    tree.watch = open_watch(dirs.clone(), excludes.clone(), events)
        .or_else(|| open_watch(HashSet::from([root.to_path_buf()]), excludes, events));
    // A directory created or removed between the listing and the start of the
    // watch raises no event, so compare again now that the watch is running.
    // Queue the repair instead of looping so that constant directory churn in
    // one worktree cannot hold up the others.
    if list_dirs(root, tree) != *dirs
        && let Some(watch) = &tree.watch
    {
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        events.record(&watch.pending, rescan);
    }
}

fn open_watch(
    dirs: HashSet<PathBuf>,
    excludes: Option<PathBuf>,
    events: &Arc<WatchWake>,
) -> Option<ActiveWatch> {
    let pending = Arc::new(PendingPaths::default());
    let incoming = pending.clone();
    let events = events.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        if let Ok(event) = event {
            events.record(&incoming, event);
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
        pending,
    })
}

fn classify(root: &Path, tree: &Worktree, watch: &ActiveWatch, paths: &[PathBuf]) -> (bool, bool) {
    let mut changed = false;
    let mut topology = false;
    for path in paths {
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
    fn slow_worker_shares_one_wake_and_rearms_during_drain() {
        let (tx, rx) = mpsc::channel();
        let events = WatchWake::new(tx.clone());
        let first = PendingPaths::default();
        let second = PendingPaths::default();
        let edit = |name: &str| Event::new(EventKind::Any).add_path(name.into());
        for i in 0..10_000 {
            events.record(&first, edit(&format!("/first/{i}")));
            events.record(&second, edit("/second/edit"));
        }
        tx.send(Message::Remove(1)).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Message::Changed)));
        events.queued.store(false, Ordering::Release);
        assert_eq!(first.take(), None);
        events.record(&first, edit("/first/late"));
        events.record(&second, edit("/second/late"));
        let mut paths = second.take().unwrap();
        paths.sort();
        assert_eq!(
            paths,
            [PathBuf::from("/second/edit"), PathBuf::from("/second/late")]
        );
        tx.send(Message::Stop).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Message::Remove(1))));
        assert!(matches!(rx.try_recv(), Ok(Message::Changed)));
        assert_eq!(first.take().unwrap(), [PathBuf::from("/first/late")]);
        assert!(matches!(rx.try_recv(), Ok(Message::Stop)));
    }

    #[test]
    fn large_live_worktree_falls_back_to_its_root_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = git2::Repository::init(&root).unwrap();
        for i in 0..MAX_DIRS_PER_WORKTREE {
            std::fs::create_dir(root.join(format!("dir-{i}"))).unwrap();
        }
        let (events, _rx) = mpsc::channel();
        let events = WatchWake::new(events);
        let mut tree = Worktree {
            repo,
            subscribers: 1,
            watch: None,
        };
        configure(&root, &mut tree, &events);
        let watch = tree.watch.as_ref().unwrap();
        assert_eq!(watch.dirs, HashSet::from([root.clone()]));
    }

    /// Start a watch from a listing that `change` has made stale, then do what
    /// the watch thread does with the rescan. Returns the watched directories.
    fn watched_after_stale_listing(root: &Path, change: impl FnOnce()) -> HashSet<PathBuf> {
        let (events, rx) = mpsc::channel();
        let events = WatchWake::new(events);
        let mut tree = Worktree {
            repo: git2::Repository::init(root).unwrap(),
            subscribers: 1,
            watch: None,
        };
        let listed = list_dirs(root, &mut tree);
        change();
        replace_watch(root, &mut tree, &listed, None, &events);

        assert!(matches!(rx.try_recv(), Ok(Message::Changed)));
        let retired = tree.watch.as_ref().unwrap().pending.clone();
        let mut trees = BTreeMap::from([(root.to_path_buf(), tree)]);
        let mut edits = Vec::new();
        events.drain(&mut trees, |path| {
            edits.push(path.to_owned());
            // The old backend finishes a callback during the drain.
            // It can wake the worker but cannot mark the new watch dirty.
            events.record(
                &retired,
                Event::new(EventKind::Other).set_flag(Flag::Rescan),
            );
        });
        assert_eq!(edits, [root]);
        assert!(matches!(rx.try_recv(), Ok(Message::Changed)));
        let tree = trees.remove(root).unwrap();
        assert!(
            tree.watch.as_ref().unwrap().pending.take().is_some(),
            "a listing that held was repeated"
        );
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
