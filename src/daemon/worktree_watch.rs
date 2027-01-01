//! Bounded worktree watches for cached repositories and live shells. Directory discovery
//! and watch reconfiguration run outside the prompt cache actor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};

use notify::event::Flag;
use notify::{Event, EventKind, PathOp, RecommendedWatcher, Watcher};

use super::state::{
    PendingPaths, StateMsg, excludes_file, has_tracked_descendant, worktree_watch_dirs_for_repo,
};

use super::watch_limits::{Enrollment, Lease, Limits, Side, local_filesystem};

type CachedRoots = Vec<(PathBuf, Enrollment)>;

pub(super) struct WorktreeWatches {
    pub(super) capacity: usize,
    desired: Arc<Mutex<Option<CachedRoots>>>,
    tx: Sender<Message>,
    _worker: super::lifecycle::Worker,
    pub(super) changes: Arc<PendingPaths>,
}

enum Message {
    Add(u64, PathBuf),
    Remove(u64),
    Observe { root: PathBuf, replan: bool },
    Sync,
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
            let (changed, topology) = if let Some(paths) = watch.pending.take() {
                classify(root, tree, watch, &paths)
            } else {
                // A backend error or dropped batch can hide a replaced directory.
                tree.watch = None;
                (true, true)
            };
            if topology {
                configure(root, tree, self);
            }
            if changed {
                edited(root);
            }
        }
    }
}

// Watch the directory containing the file, or the first missing component.
// Identity matters when an atomic replacement keeps the same spelling.
#[derive(Clone, PartialEq, Eq)]
struct IgnoreWatch {
    target: PathBuf,
    directory: (u64, u64),
    missing_parent: bool,
}

impl IgnoreWatch {
    fn resolve(repo: &git2::Repository) -> Option<Self> {
        let file = excludes_file(repo)?;
        let mut target = file.as_path();
        loop {
            let parent = target.parent()?;
            match parent.canonicalize() {
                Ok(dir) => {
                    let meta = dir.metadata().ok()?;
                    return meta.is_dir().then_some(Self {
                        target: dir.join(target.file_name()?),
                        directory: (meta.dev(), meta.ino()),
                        missing_parent: target != file,
                    });
                }
                // A dangling symlink is present. Watching its name would
                // miss creation of its destination elsewhere.
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        && parent.file_name().is_some()
                        && parent
                            .symlink_metadata()
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    target = parent;
                }
                Err(_) => return None,
            }
        }
    }
}

struct ActiveWatch {
    lease: Option<Lease>,
    excludes_watched: bool,
    _watcher: RecommendedWatcher,
    dirs: HashSet<PathBuf>,
    excludes: Option<IgnoreWatch>,
    pending: Arc<PendingPaths>,
}

struct Worktree {
    enrollment: Enrollment,
    repo: git2::Repository,
    recursive: bool,
    limit: usize,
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
        let desired = Arc::new(Mutex::new(None));
        let pending = desired.clone();
        let stop = tx.clone();
        let limits = Limits::current();
        let worker = super::lifecycle::Worker::spawn(
            "chevrond-worktree-watches",
            move || {
                let _ = stop.send(Message::Stop);
            },
            move || {
                let mut pool = Pool::new(limits);
                while let Ok(message) = rx.recv() {
                    match message {
                        Message::Add(id, cwd) => {
                            if let Some(root) = discover(&cwd) {
                                pool.subscriptions.insert(id, root);
                            } else {
                                pool.pending.insert(id, cwd);
                                continue;
                            }
                        }
                        Message::Observe { root, replan } => {
                            if replan && let Some(tree) = pool.trees.get_mut(&root) {
                                configure(&root, tree, &events);
                            }
                            let promote = !pool.trees.contains_key(&root)
                                && promote_cached(&mut pool.cached, &root);
                            if !promote && pool.pending.is_empty() {
                                continue;
                            }
                            pool.pending.retain(|&id, cwd| {
                                if cwd.starts_with(&root)
                                    && let Some(found) = discover(cwd)
                                {
                                    pool.subscriptions.insert(id, found);
                                    return false;
                                }
                                true
                            });
                        }
                        Message::Remove(id) => {
                            pool.pending.remove(&id);
                            if pool.subscriptions.remove(&id).is_none() {
                                continue;
                            }
                        }
                        Message::Sync => {
                            pool.cached = pending
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .take()
                                .unwrap_or_default();
                        }
                        Message::Changed => {
                            events.drain(&mut pool.trees, &edited);
                            continue;
                        }
                        Message::Stop => break,
                    }
                    pool.reconcile(&events, &edited);
                }
            },
        )
        .ok()?;
        Some(Self {
            capacity: limits.instances,
            desired,
            tx,
            _worker: worker,
            changes,
        })
    }

    // A slow directory listing needs only the latest membership snapshot.
    pub(super) fn sync(&self, roots: CachedRoots) {
        if self
            .desired
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(roots)
            .is_none()
        {
            let _ = self.tx.send(Message::Sync);
        }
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

struct Pool {
    limits: Limits,
    subscriptions: BTreeMap<u64, PathBuf>,
    pending: HashMap<u64, PathBuf>,
    cached: CachedRoots,
    trees: BTreeMap<PathBuf, Worktree>,
}

impl Pool {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            subscriptions: BTreeMap::new(),
            pending: HashMap::new(),
            cached: Vec::new(),
            trees: BTreeMap::new(),
        }
    }

    fn reconcile(&mut self, events: &Arc<WatchWake>, edited: impl Fn(&Path)) {
        // Live shells have first claim, then cached roots in recency order.
        let mut wanted = HashSet::new();
        for root in self
            .subscriptions
            .values()
            .chain(self.cached.iter().map(|(root, _)| root))
        {
            if wanted.len() >= self.limits.instances {
                break;
            }
            wanted.insert(root.clone());
        }
        let enrolled: HashMap<_, _> = self.cached.iter().cloned().collect();
        self.trees.retain(|root, tree| {
            wanted.contains(root)
                && enrolled.get(root).map_or_else(
                    || tree.enrollment.strong_count() == 0,
                    |current| tree.enrollment.ptr_eq(current),
                )
        });
        if wanted.is_empty() {
            return;
        }
        let recursive = cfg!(target_os = "macos");
        let limit = if recursive {
            2
        } else {
            self.limits.directories / wanted.len()
        };
        // Shrink old reservations before starting any replacement backend.
        for (root, tree) in &mut self.trees {
            let previous = std::mem::replace(&mut tree.limit, limit);
            if limit != previous
                && tree.watch.as_ref().is_none_or(|watch| {
                    (limit > previous && watch.dirs.len() == 1)
                        || (limit < previous && watch.dirs.len() + 1 > limit)
                })
            {
                if limit == 1 || previous == 1 {
                    // The same root-only plan may gain or lose its external parent.
                    tree.watch = None;
                }
                configure(root, tree, events);
                edited(root);
            }
        }
        for root in wanted {
            if self.trees.contains_key(&root) {
                continue;
            }
            let Ok(repo) = git2::Repository::open(&root) else {
                continue;
            };
            let mut tree = Worktree {
                enrollment: enrolled.get(&root).cloned().unwrap_or_default(),
                repo,
                recursive,
                limit,
                watch: None,
            };
            configure(&root, &mut tree, events);
            if tree.watch.is_some() {
                // Cover edits between discovery and native registration.
                edited(&root);
                self.trees.insert(root, tree);
            }
        }
    }
}

fn promote_cached(cached: &mut [(PathBuf, Enrollment)], root: &Path) -> bool {
    let Some(index) = cached.iter().position(|(path, _)| path == root) else {
        return false;
    };
    cached[..=index].rotate_right(1);
    true
}

fn discover(cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_absolute() {
        return None;
    }
    git2::Repository::discover(cwd)
        .ok()?
        .workdir()?
        .canonicalize()
        .ok()
}

fn configure(root: &Path, tree: &mut Worktree, events: &Arc<WatchWake>) {
    if let Some(watch) = &mut tree.watch {
        watch.lease = None;
    }
    let listed = list_dirs(root, tree);
    let complete = listed.is_some();
    let dirs = listed.unwrap_or_else(|| HashSet::from([root.to_owned()]));
    let excludes = IgnoreWatch::resolve(&tree.repo);
    if tree
        .watch
        .as_ref()
        .is_none_or(|watch| watch.dirs != dirs || watch.excludes != excludes)
        && !replace_watch(root, tree, &dirs, complete, excludes, events)
    {
        return;
    }
    let Some(watch) = &mut tree.watch else { return };
    let Some(rules) = &watch.excludes else { return };
    let covered = complete
        && watch.dirs == dirs
        && watch.excludes_watched
        && !rules.target.is_symlink()
        && rules.target.parent().is_some_and(local_filesystem)
        && local_filesystem(root)
        && local_filesystem(tree.repo.path())
        && local_filesystem(tree.repo.commondir());
    if rules.missing_parent {
        watch.lease = Lease::start(&tree.enrollment, Side::MissingIgnoreParent { covered });
    } else if covered {
        watch.lease = Lease::start(&tree.enrollment, Side::Worktree);
    }
}

fn list_dirs(root: &Path, tree: &mut Worktree) -> Option<HashSet<PathBuf>> {
    tree.repo = git2::Repository::open(root).ok()?;
    if tree.recursive {
        return Some(HashSet::from([root.to_owned()]));
    }
    Some(
        worktree_watch_dirs_for_repo(&tree.repo, root, tree.limit.saturating_sub(1).max(1))?
            .into_iter()
            .collect(),
    )
}

fn replace_watch(
    root: &Path,
    tree: &mut Worktree,
    dirs: &HashSet<PathBuf>,
    complete: bool,
    excludes: Option<IgnoreWatch>,
    events: &Arc<WatchWake>,
) -> bool {
    // Drop the previous set before starting another so reconfiguration
    // cannot temporarily exceed the directory budget.
    tree.watch = None;
    tree.watch = open_watch(root, tree, dirs.clone(), excludes.clone(), events).or_else(|| {
        open_watch(
            root,
            tree,
            HashSet::from([root.to_path_buf()]),
            excludes,
            events,
        )
    });
    // A directory created or removed between the listing and the start of the
    // watch raises no event, so compare again now that the watch is running.
    // Queue the repair instead of looping so that constant directory churn in
    // one worktree cannot hold up the others.
    let stale = !tree.recursive && list_dirs(root, tree).as_ref() != complete.then_some(dirs);
    if let Some(watch) = &tree.watch
        && (stale || watch.excludes != IgnoreWatch::resolve(&tree.repo))
    {
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        events.record(&watch.pending, rescan);
        return false;
    }
    true
}

fn open_watch(
    root: &Path,
    tree: &Worktree,
    dirs: HashSet<PathBuf>,
    excludes: Option<IgnoreWatch>,
    events: &Arc<WatchWake>,
) -> Option<ActiveWatch> {
    let pending = Arc::new(PendingPaths::default());
    let incoming = pending.clone();
    let events = events.clone();
    let git = root.join(".git");
    let workdir = root.to_owned();
    let target = excludes.as_ref().map(|rules| rules.target.clone());
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        let mut event =
            event.unwrap_or_else(|_| Event::new(EventKind::Other).set_flag(Flag::Rescan));
        // A renamed or removed watch root needs a new backend, even
        // when the directory is immediately restored at the same path.
        if let Some(parent) = target.as_deref().and_then(Path::parent)
            && matches!(
                event.kind,
                EventKind::Remove(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
            )
            && event.paths.iter().any(|path| path == parent)
        {
            event = event.set_flag(Flag::Rescan);
        }
        // Ignore unrelated siblings in a potentially busy ancestor such
        // as HOME before they can overflow the bounded worktree batch.
        event.paths.retain(|path| {
            (path.starts_with(&workdir) && !path.starts_with(&git))
                || target.as_ref().is_some_and(|name| path.starts_with(name))
        });
        events.record(&incoming, event);
    })
    .ok()?;
    let paths = dirs
        .iter()
        .map(|dir| {
            if tree.recursive {
                PathOp::watch_recursive(dir)
            } else {
                PathOp::watch_non_recursive(dir)
            }
        })
        .collect();
    watcher.update_paths(paths).ok()?;
    // Watch the parent so renaming a replacement into place keeps working.
    // Failure to watch external rules must not drop the worktree watches.
    let excludes_watched = excludes
        .as_ref()
        .and_then(|rules| rules.target.parent())
        .is_some_and(|parent| {
            dirs.contains(parent)
                || (tree.recursive && parent.starts_with(root))
                || (dirs.len() < tree.limit
                    && watcher
                        .watch(parent, notify::RecursiveMode::NonRecursive)
                        .is_ok())
        });
    Some(ActiveWatch {
        lease: None,
        excludes_watched,
        excludes,
        _watcher: watcher,
        dirs,
        pending,
    })
}

fn classify(root: &Path, tree: &Worktree, watch: &ActiveWatch, paths: &[PathBuf]) -> (bool, bool) {
    let mut changed = false;
    let mut topology = false;
    // Many recursive events can belong to a single ignored build directory.
    // Cache only for this batch so changed ignore rules cannot hide later edits.
    let mut ignored = HashSet::new();
    for path in paths {
        if watch
            .excludes
            .as_ref()
            .is_some_and(|rules| path.starts_with(&rules.target))
        {
            return (true, true);
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        if relative.components().any(|part| part.as_os_str() == ".git") {
            continue;
        }
        let known_dir = watch.dirs.contains(path);
        if !tree.recursive
            && !known_dir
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
        if tree.recursive
            && let Some(first) = relative.components().next()
        {
            let prefix = Path::new(first.as_os_str());
            if ignored.contains(prefix) {
                continue;
            }
            if relative != prefix
                && tree.repo.is_path_ignored(prefix).unwrap_or(false)
                && tree
                    .repo
                    .index()
                    .is_ok_and(|index| !has_tracked_descendant(&index, prefix))
            {
                ignored.insert(prefix);
                continue;
            }
        }
        let is_dir = !tree.recursive && path.is_dir();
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
        topology |= !tree.recursive && is_dir != known_dir;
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
    fn a_live_shell_preempts_an_idle_watch_and_releases_it() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = ["idle", "live"].map(|name| tmp.path().canonicalize().unwrap().join(name));
        for root in &roots {
            git2::Repository::init(root).unwrap();
        }
        let mut pool = Pool::new(Limits {
            instances: 1,
            directories: 2,
            metadata: 1,
            repositories: 2,
        });
        let events = WatchWake::new(mpsc::channel().0);
        pool.cached = roots
            .iter()
            .map(|root| (root.clone(), Enrollment::new()))
            .collect();
        for expected in [0, 1, 0] {
            pool.reconcile(&events, |_| {});
            assert_eq!(pool.trees.len(), 1);
            assert!(pool.trees.contains_key(&roots[expected]));
            if expected == 0 {
                pool.subscriptions.insert(1, roots[1].clone());
            } else {
                pool.subscriptions.clear();
            }
        }
    }

    #[test]
    fn partial_directory_or_excludes_plans_never_grant_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("tree");
        let repo = git2::Repository::init(&root).unwrap();
        let external = root.parent().unwrap().join("ignore");
        repo.config()
            .unwrap()
            .set_str("core.excludesFile", external.to_str().unwrap())
            .unwrap();
        let events = WatchWake::new(mpsc::channel().0);
        let owner = Arc::default();
        let mut tree = Worktree {
            enrollment: Arc::downgrade(&owner),
            repo,
            recursive: false,
            limit: 1,
            watch: None,
        };
        // The root fits, but its external ignore file does not.
        configure(&root, &mut tree, &events);
        assert!(tree.watch.as_ref().unwrap().lease.is_none());
        // An oversized tree has the same root-only plan, this time
        // with space for the ignore file but no watch on the child.
        std::fs::create_dir(root.join("child")).unwrap();
        tree.watch = None;
        tree.limit = 2;
        configure(&root, &mut tree, &events);
        let watch = tree.watch.as_ref().unwrap();
        assert!(watch.excludes_watched);
        assert!(watch.lease.is_none());
        tree.limit = 3;
        configure(&root, &mut tree, &events);
        assert!(tree.watch.as_ref().unwrap().lease.is_some());
        assert!(!local_filesystem(&root.join("missing")));
    }

    #[test]
    fn ancestor_coverage_requires_a_slot_and_expires_on_replacement_or_loss() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("tree");
        let anchor = base.join("config");
        std::fs::create_dir(&anchor).unwrap();
        let repo = git2::Repository::init(&root).unwrap();
        repo.config()
            .unwrap()
            .set_str("core.excludesFile", "../config/git/ignore")
            .unwrap();
        let events = WatchWake::new(mpsc::channel().0);
        let owner = Arc::default();
        let mut tree = Worktree {
            enrollment: Arc::downgrade(&owner),
            repo,
            recursive: false,
            limit: 1,
            watch: None,
        };
        let _metadata = Lease::start(&tree.enrollment, Side::Metadata).unwrap();
        configure(&root, &mut tree, &events);
        assert!(owner.lock().unwrap().missing_ignore_parent);
        assert!(!owner.lock().unwrap().complete());

        tree.watch = None;
        tree.limit = 2;
        configure(&root, &mut tree, &events);
        let started = std::time::Instant::now();
        let waiting = owner.lock().unwrap().before(started).unwrap();
        assert!(owner.lock().unwrap().missing_ignore_parent);
        let old = tree.watch.as_ref().unwrap().pending.clone();
        std::fs::rename(&anchor, base.join("old")).unwrap();
        std::fs::create_dir(&anchor).unwrap();
        configure(&root, &mut tree, &events);
        let current = tree.watch.as_ref().unwrap();
        assert!(!Arc::ptr_eq(&old, &current.pending));
        assert!(waiting.upgrade().is_none());
        assert!(owner.lock().unwrap().before(started).is_none());

        let scan = std::time::Instant::now();
        let waiting = owner.lock().unwrap().before(scan).unwrap();
        events.record(
            &current.pending,
            Event::new(EventKind::Other).set_flag(Flag::Rescan),
        );
        let mut trees = BTreeMap::from([(root.clone(), tree)]);
        let mut edits = Vec::new();
        events.drain(&mut trees, |path| edits.push(path.to_owned()));
        assert_eq!(edits, [root]);
        assert!(waiting.upgrade().is_none());
        assert!(owner.lock().unwrap().before(scan).is_none());
        assert!(owner.lock().unwrap().complete());
        drop(trees);
        assert!(!owner.lock().unwrap().complete());
        assert!(!owner.lock().unwrap().missing_ignore_parent);
    }

    #[test]
    fn ignore_directory_created_during_registration_requires_a_new_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("tree");
        let repo = git2::Repository::init(&root).unwrap();
        repo.config()
            .unwrap()
            .set_str("core.excludesFile", "../config/git/ignore")
            .unwrap();
        let events = WatchWake::new(mpsc::channel().0);
        let owner = Arc::default();
        let mut tree = Worktree {
            enrollment: Arc::downgrade(&owner),
            repo,
            recursive: cfg!(target_os = "macos"),
            limit: 2,
            watch: None,
        };
        let dirs = list_dirs(&root, &mut tree).unwrap();
        let planned = IgnoreWatch::resolve(&tree.repo).unwrap();
        assert_eq!(planned.target, base.join("config"));
        std::fs::create_dir_all(base.join("config/git")).unwrap();
        assert!(!replace_watch(
            &root,
            &mut tree,
            &dirs,
            true,
            Some(planned),
            &events
        ));
        let watch = tree.watch.as_ref().unwrap();
        assert!(watch.lease.is_none());
        assert!(watch.pending.take().is_none());
        configure(&root, &mut tree, &events);
        let rules = tree.watch.as_ref().unwrap().excludes.as_ref().unwrap();
        assert_eq!(rules.target, base.join("config/git/ignore"));
        assert!(!rules.missing_parent);
        std::fs::rename(base.join("config"), base.join("retired")).unwrap();
        std::os::unix::fs::symlink("dangling", base.join("config")).unwrap();
        assert!(IgnoreWatch::resolve(&tree.repo).is_none());
    }

    #[test]
    fn large_tree_gets_nested_coverage_when_capacity_permits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = git2::Repository::init(&root).unwrap();
        for i in 0..130 {
            std::fs::create_dir(root.join(format!("dir-{i}"))).unwrap();
        }
        let (events, _rx) = mpsc::channel();
        let events = WatchWake::new(events);
        let mut tree = Worktree {
            enrollment: Enrollment::new(),
            repo,
            recursive: false,
            limit: 16,
            watch: None,
        };
        configure(&root, &mut tree, &events);
        let watch = tree.watch.as_ref().unwrap();
        assert_eq!(watch.dirs, HashSet::from([root.clone()]));
        tree.limit = 150;
        assert_eq!(list_dirs(&root, &mut tree).unwrap().len(), 131);
        std::fs::write(root.join(".gitignore"), "dir-0/\ndir-1/\n").unwrap();
        std::fs::write(root.join("dir-1/keep"), "tracked").unwrap();
        let mut index = tree.repo.index().unwrap();
        index.add_path(Path::new("dir-1/keep")).unwrap();
        index.write().unwrap();
        tree.recursive = true;
        tree.limit = 2;
        let watch = tree.watch.as_ref().unwrap();
        assert_eq!(
            classify(&root, &tree, watch, &[root.join("dir-129/edit")]),
            (true, false)
        );
        assert_eq!(
            classify(
                &root,
                &tree,
                watch,
                &[root.join("dir-0/edit"), root.join("dir-0/build")]
            ),
            (false, false)
        );
        assert_eq!(
            classify(&root, &tree, watch, &[root.join("dir-1/keep")]),
            (true, false)
        );
    }

    /// Start a watch from a listing that `change` has made stale, then do what
    /// the watch thread does with the rescan. Returns the watched directories.
    fn watched_after_stale_listing(root: &Path, change: impl FnOnce()) -> HashSet<PathBuf> {
        let (events, rx) = mpsc::channel();
        let events = WatchWake::new(events);
        let mut tree = Worktree {
            enrollment: Enrollment::new(),
            repo: git2::Repository::init(root).unwrap(),
            recursive: false,
            limit: 16,
            watch: None,
        };
        let listed = list_dirs(root, &mut tree).unwrap();
        let rules = IgnoreWatch::resolve(&tree.repo);
        change();
        replace_watch(root, &mut tree, &listed, true, rules, &events);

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
