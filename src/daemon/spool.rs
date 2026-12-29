//! Client-side event spool — the durability net under the lossy publish.
//!
//! `chevron event` publishes lifecycle events with a deliberately tiny
//! socket budget (see `client`'s `PUBLISH_TIMEOUT`): a shell hook must
//! never stall on a slow daemon, so under load events are DROPPED rather
//! than delivered late. That is the right trade for prompt latency and
//! the wrong one for history — the commands table silently grew holes
//! whenever the machine was busy or the daemon wasn't up yet.
//!
//! The spool closes the gap. A failed publish writes the encoded request
//! to `$state_dir/spool/` as its own file (tmp + rename, so concurrent
//! shells never interleave and the daemon never reads a half-written
//! entry); the daemon drains the directory at startup and on every
//! watchdog tick. Replay is idempotent: `CMD_START` inserts with
//! OR IGNORE and `CMD_END` is a keyed update, so an event that was both
//! delivered and spooled (the ack was lost in flight) lands once.
//!
//! A spooled start occupies one slot for the request and reserves another
//! for its matching end. A reservation is a marker at
//! the same path the queued end will use. Atomic rename replaces it without
//! needing a free slot. A live end releases the marker after its commit ACK.
//! Reservations expire after seven days so abandoned commands release space.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::state::{HistoryWrite, Intake, LifecycleEvent, StateMsg};
use super::{paths, proto};

/// Combined cap on queued requests and reserved ends.
const SPOOL_CAP: usize = 1024;
// Spooling also handles requests larger than the live socket frame.
const RECORD_LIMIT: u64 = 16 * 1024 * 1024;
const ENTRY_EXT: &str = "req";
const SLOT_EXT: &str = "slot";
const RESERVATION_LEASE: Duration = Duration::from_hours(24 * 7);
const SLOT_PREFIX: &str = "reserved-";
const MARKER_PREFIX: &str = "CHEVRON_RESERVED ";

/// Queue a lifecycle request when live delivery fails.
#[must_use]
pub fn spool_event(req: &proto::Request) -> bool {
    spool_event_in(&paths::spool_dir(), req, SPOOL_CAP, SystemTime::now())
}

fn spool_event_in(dir: &Path, req: &proto::Request, cap: usize, now: SystemTime) -> bool {
    let (id, kind) = match req {
        proto::Request::CmdStart(event) => (&event.id, "begin"),
        proto::Request::CmdEnd(event) => (&event.id, "finish"),
        _ => return false,
    };
    // The state directory falls back to the runtime directory, which
    // another user may have created; command lines must not land there.
    let Some(state) = dir.parent() else {
        return false;
    };
    if crate::private_dir::ensure(state).is_err() || crate::private_dir::ensure(dir).is_err() {
        return false;
    }

    // Serialize the capacity check, publication, and reservation changes.
    // Replay can unlink ordinary requests independently after commit.
    let Ok(_writer) = lock_writers(dir) else {
        return false;
    };
    let slot = reservation_path(dir, id);
    let marker = format!("{MARKER_PREFIX}{id}");
    let extra_reservation = match crate::file_io::read_owned(&slot, RECORD_LIMIT) {
        Ok(content) if content == marker => {
            if kind == "finish" {
                return write_event(dir, &slot, req).is_ok();
            }
            false
        }
        Ok(content) => {
            if kind == "begin"
                && !matches!(
                    proto::decode_request(content.lines().next().unwrap_or("")),
                    Ok(proto::Request::CmdEnd(end)) if end.id == *id
                )
            {
                return false;
            }
            false
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => kind == "begin",
        Err(_) => return false,
    };
    let Ok(files) = read_entries(dir) else {
        return false;
    };
    let shortage = slots_to_reclaim(files.len(), cap, extra_reservation);
    let reclaimed = files
        .iter()
        .filter(|&path| path != &slot && expire_reservation(path, now))
        .take(shortage)
        .count();
    if reclaimed < shortage {
        return false;
    }

    // Publish the reservation first. A process crash between renames can
    // leave an orphaned marker, which expires like any abandoned command.
    if extra_reservation && write_record(dir, &slot, &marker).is_err() {
        return false;
    }
    let safe_id: String = id.chars().filter(char::is_ascii_alphanumeric).collect();
    let nanos = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = dir.join(format!(
        "{nanos:020}-{safe_id}-{kind}-{}.{ENTRY_EXT}",
        std::process::id()
    ));
    if write_event(dir, &path, req).is_ok() {
        true
    } else {
        if extra_reservation {
            let _ = fs::remove_file(slot);
        }
        false
    }
}

/// A new request needs one entry, plus a marker for an unreserved start.
/// An end replacing its own marker bypasses the capacity check.
fn slots_to_reclaim(occupied: usize, cap: usize, extra_reservation: bool) -> usize {
    let needed = 1 + usize::from(extra_reservation);
    occupied.saturating_add(needed).saturating_sub(cap)
}

fn reservation_path(dir: &Path, id: &str) -> PathBuf {
    // Hex preserves the exact ID even on a case-insensitive filesystem.
    let mut name = String::from(SLOT_PREFIX);
    for byte in id.bytes() {
        let _ = write!(name, "{byte:02x}");
    }
    dir.join(format!("{name}.{SLOT_EXT}"))
}

fn write_event(dir: &Path, path: &Path, req: &proto::Request) -> io::Result<()> {
    let mut line = proto::encode_request(req);
    line.push('\n');
    if line.len() as u64 > RECORD_LIMIT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    write_record(dir, path, &line)
}

fn write_record(dir: &Path, path: &Path, content: &str) -> io::Result<()> {
    // All writers use the same staging file under the lock. Even repeated
    // crashes can leave only one staging file, invisible to replay.
    let tmp = dir.join(".write.tmp");
    // Discard any abandoned entry without opening it (it could be a FIFO
    // or symlink). Exclusive creation also protects against replacement.
    if let Err(error) = fs::remove_file(&tmp)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut file = File::create_new(&tmp)?;
    let result =
        io::Write::write_all(&mut file, content.as_bytes()).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn lock_writers(dir: &Path) -> io::Result<File> {
    super::lifecycle::lock_exclusive(&dir.with_file_name("spool-write.lock"), libc::LOCK_EX)
}

fn is_reservation_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == SLOT_EXT)
}

fn is_reservation(path: &Path, content: &str) -> bool {
    is_reservation_path(path) && content.starts_with(MARKER_PREFIX)
}

fn lease_elapsed(path: &Path, now: SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= RESERVATION_LEASE)
}

/// Called under the writer lock. A completed request can occupy a former
/// reservation path, so age and the filename alone never justify unlinking.
fn expire_reservation(path: &Path, now: SystemTime) -> bool {
    if !is_reservation_path(path) || !lease_elapsed(path, now) {
        return false;
    }
    crate::file_io::read_owned(path, RECORD_LIMIT)
        .is_ok_and(|content| is_reservation(path, &content) && fs::remove_file(path).is_ok())
}

/// A live end has already been committed. Release only its empty slot,
/// leaving any request that concurrently consumed it available for replay.
pub(super) fn release_reservation(id: &str) {
    release_reservation_in(&paths::spool_dir(), id);
}

fn release_reservation_in(dir: &Path, id: &str) {
    let path = reservation_path(dir, id);
    if path.is_file()
        && let Ok(_writer) = lock_writers(dir)
        && crate::file_io::read_owned(&path, RECORD_LIMIT)
            .is_ok_and(|content| content == format!("{MARKER_PREFIX}{id}"))
    {
        let _ = fs::remove_file(path);
    }
}

/// Drain the spool into the state actor, oldest first. Called by the
/// daemon at startup and on every watchdog tick. Returns the number of
/// events dispatched.
///
/// Keep each entry until the actor confirms its `SQLite` commit. A crash
/// between commit and unlink can replay it safely. Skip rejected entries for
/// this pass, stop if the writer is unavailable, and drop malformed entries.
#[must_use]
pub fn ingest(state_tx: &Sender<StateMsg>, intake: &Intake) -> usize {
    ingest_from(&paths::spool_dir(), state_tx, intake)
}

/// [`ingest`] for a spool at `dir` — the daemon also empties the one a
/// chevron from before the state directory left in the runtime
/// directory.
#[must_use]
pub fn ingest_from(dir: &Path, state_tx: &Sender<StateMsg>, intake: &Intake) -> usize {
    let mut sent = 0;
    let now = SystemTime::now();
    for path in entries(dir) {
        let Ok(content) = crate::file_io::read_owned(&path, RECORD_LIMIT) else {
            continue;
        };
        if is_reservation(&path, &content) {
            if lease_elapsed(&path, now)
                && let Ok(_writer) = lock_writers(dir)
            {
                // A writer may have consumed the marker since it was read.
                expire_reservation(&path, now);
            }
            continue;
        }
        let event = match proto::decode_request(content.lines().next().unwrap_or("")) {
            Ok(proto::Request::CmdStart(e)) => Some(LifecycleEvent::Start(e)),
            Ok(proto::Request::CmdEnd(e)) => Some(LifecycleEvent::End(e)),
            _ => None,
        };
        if let Some(event) = event {
            let (committed, result) = mpsc::channel();
            if !intake.send(
                state_tx,
                StateMsg::Lifecycle {
                    event,
                    committed: Some(committed),
                },
            ) {
                return sent;
            }
            match result.recv() {
                Ok(HistoryWrite::Committed) => {}
                Ok(HistoryWrite::Rejected) => continue,
                Ok(HistoryWrite::Unavailable) | Err(_) => return sent,
            }
            sent += 1;
        }
        let _ = fs::remove_file(&path);
    }
    sent
}

/// Published requests and markers. The timestamped files sort ahead
/// of reserved ends, so old starts retain their replay order.
fn entries(dir: &Path) -> Vec<PathBuf> {
    read_entries(dir).unwrap_or_default()
}

fn read_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == ENTRY_EXT || extension == SLOT_EXT)
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(kani)]
mod proofs {
    use super::slots_to_reclaim;

    #[kani::proof]
    fn reclaim_only_the_slots_needed_for_publication() {
        let occupied: usize = kani::any();
        let cap: usize = kani::any();
        let reclaimable: usize = kani::any();
        let extra_reservation = kani::any();
        // The writer counts entries in a Vec<PathBuf>.
        kani::assume(occupied <= isize::MAX as usize);
        kani::assume(reclaimable <= occupied);

        let shortage = slots_to_reclaim(occupied, cap, extra_reservation);
        let reclaimed = shortage.min(reclaimable);
        let needed = if extra_reservation { 2 } else { 1 };
        let fits = occupied - reclaimable + needed <= cap;
        assert_eq!(reclaimed == shortage, fits);
        if fits {
            let published = occupied - reclaimed + needed;
            assert!(published <= cap);
            // If we removed anything, one fewer removal would overflow.
            assert!(reclaimed == 0 || published == cap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::state;
    use serial_test::serial;
    use std::sync::mpsc;
    use tempfile::TempDir;

    fn with_spool_dir(dir: &Path, f: impl FnOnce()) {
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", dir) };
        f();
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    fn start_event(id: &str) -> proto::Request {
        proto::Request::CmdStart(proto::CmdStartEvent {
            id: id.to_string(),
            session_id: "sess".into(),
            hostname: "host".into(),
            cwd: "/tmp".into(),
            cmd: "echo spooled".into(),
            started_at_ms: 1,
        })
    }

    fn end_event(id: &str) -> proto::Request {
        proto::Request::CmdEnd(proto::CmdEndEvent {
            id: id.to_string(),
            finished_at_ms: 2,
            duration_ms: 1,
            exit_status: 0,
            output_bytes: None,
            output_truncated: None,
        })
    }

    #[test]
    #[serial]
    fn spool_then_ingest_round_trips_through_the_actor() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            assert!(spool_event(&start_event("01ARZ3NDEKTSV4RRFFQ69G5FAA")));
            assert!(spool_event(&end_event("01ARZ3NDEKTSV4RRFFQ69G5FAA")));

            let db = state::open_memory_db().unwrap();
            let (tx, join) = state::spawn_no_watcher(state::TTL, db).unwrap();
            assert_eq!(ingest(&tx, &Intake::default()), 2);
            tx.send(StateMsg::Shutdown).unwrap();
            join.join().unwrap();

            assert!(
                entries(&paths::spool_dir()).is_empty(),
                "ingest must unlink drained entries"
            );
        });
    }

    #[test]
    #[serial]
    fn a_failed_spool_entry_does_not_block_later_commands() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            assert!(spool_event(&start_event("retry")));
            let first = entries(&paths::spool_dir()).pop().unwrap();
            fs::rename(
                first,
                paths::spool_dir().join("00000000000000000000-retry-begin-0.req"),
            )
            .unwrap();
            assert!(spool_event(&start_event("succeeds")));
            let db = state::open_memory_db().unwrap();
            db.execute_batch(
                "CREATE TRIGGER deny_start BEFORE INSERT ON commands
                 WHEN NEW.id = 'retry'
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
            )
            .unwrap();
            let (tx, join) = state::spawn_no_watcher(state::TTL, db).unwrap();
            assert_eq!(ingest(&tx, &Intake::default()), 1);
            let remaining: Vec<_> = entries(&paths::spool_dir())
                .into_iter()
                .filter(|path| !is_reservation_path(path))
                .collect();
            assert_eq!(remaining.len(), 1);
            assert!(
                remaining[0]
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains("-retry-")
            );
            tx.send(StateMsg::Shutdown).unwrap();
            join.join().unwrap();

            let (tx, join) =
                state::spawn_no_watcher(state::TTL, state::open_memory_db().unwrap()).unwrap();
            assert_eq!(ingest(&tx, &Intake::default()), 1);
            assert!(
                entries(&paths::spool_dir())
                    .iter()
                    .all(|path| is_reservation_path(path))
            );
            tx.send(StateMsg::Shutdown).unwrap();
            join.join().unwrap();
        });
    }

    #[test]
    #[serial]
    fn start_replays_before_its_end() {
        // Spooled back to back, the pair can land on the SAME
        // timestamp — the kind words are the tiebreaker (`begin` sorts
        // before `finish`). A ULID-prefixed name flaked exactly here:
        // its sub-millisecond tail is random.
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            for _ in 0..50 {
                assert!(spool_event(&start_event("01BX5ZZKBKACTAV9WEVGEMMVRZ")));
                assert!(spool_event(&end_event("01BX5ZZKBKACTAV9WEVGEMMVRZ")));
                let names = entries(&paths::spool_dir());
                assert_eq!(names.len(), 2);
                let first = names[0].file_name().unwrap().to_string_lossy();
                assert!(
                    first.contains("-begin-"),
                    "lexical order must put the start first, got {first}"
                );
                for p in names {
                    fs::remove_file(p).unwrap();
                }
            }
        });
    }

    #[test]
    fn live_ack_releases_only_the_matching_unconsumed_slot() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("spool");
        let now = SystemTime::now();
        assert!(spool_event_in(&dir, &start_event("a"), 4, now));
        assert!(spool_event_in(
            &dir,
            &start_event("A"),
            4,
            now + Duration::from_nanos(1)
        ));
        release_reservation_in(&dir, "a");
        assert!(!reservation_path(&dir, "a").exists());
        let slot = reservation_path(&dir, "A");
        assert!(slot.exists());
        assert!(spool_event_in(&dir, &end_event("A"), 4, now));
        release_reservation_in(&dir, "A");
        let saved = fs::read_to_string(slot).unwrap();
        assert!(
            matches!(proto::decode_request(saved.trim_end()), Ok(proto::Request::CmdEnd(end)) if end.id == "A")
        );
    }

    #[test]
    #[serial]
    fn spool_refuses_past_the_cap() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            let dir = paths::spool_dir();
            fs::create_dir_all(&dir).unwrap();
            for i in 0..SPOOL_CAP {
                fs::write(dir.join(format!("{i:08}-x-start.req")), "x\n").unwrap();
            }
            assert!(
                !spool_event(&start_event("01BX5ZZKBKACTAV9WEVGEMMVRZ")),
                "a full spool must degrade to the old drop behaviour"
            );
        });
    }

    #[test]
    #[serial]
    fn concurrent_writers_share_the_last_slot() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            let dir = paths::spool_dir();
            fs::create_dir_all(&dir).unwrap();
            for i in 1..SPOOL_CAP {
                fs::write(dir.join(format!("{i:08}-x-start.req")), "x\n").unwrap();
            }
            let start = std::sync::Barrier::new(8);
            let admitted = std::thread::scope(|scope| {
                let writes: Vec<_> = (0..8)
                    .map(|i| {
                        let start = &start;
                        scope.spawn(move || {
                            let event = end_event(&format!("cmd{i}"));
                            start.wait();
                            spool_event(&event)
                        })
                    })
                    .collect();
                writes
                    .into_iter()
                    .map(|writer| writer.join().unwrap())
                    .filter(|&ok| ok)
                    .count()
            });
            assert_eq!(admitted, 1);
            assert_eq!(entries(&dir).len(), SPOOL_CAP);
        });
    }

    #[test]
    fn concurrent_starts_reserve_space_for_the_accepted_command() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("spool");
        let gate = std::sync::Barrier::new(8);
        let winners: Vec<_> = std::thread::scope(|scope| {
            let attempts: Vec<_> = (0..8)
                .map(|i| {
                    let (gate, dir) = (&gate, &dir);
                    scope.spawn(move || {
                        let id = format!("cmd{i}");
                        gate.wait();
                        spool_event_in(dir, &start_event(&id), 3, SystemTime::now()).then_some(id)
                    })
                })
                .collect();
            attempts
                .into_iter()
                .filter_map(|attempt| attempt.join().unwrap())
                .collect()
        });
        assert_eq!(winners.len(), 1);
        assert_eq!(entries(&dir).len(), 2);
        let now = SystemTime::now();
        assert!(spool_event_in(&dir, &end_event("ordinary"), 3, now));
        assert!(!spool_event_in(&dir, &end_event("other"), 3, now));
        assert!(spool_event_in(&dir, &end_event(&winners[0]), 3, now));
        assert_eq!(entries(&dir).len(), 3);
    }

    #[test]
    fn reservation_survives_start_replay_and_restart() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("spool");
        let now = SystemTime::now();
        assert!(spool_event_in(
            &dir,
            &start_event("runs-across-restart"),
            3,
            now
        ));
        let (tx, join) =
            state::spawn_no_watcher(state::TTL, state::open_db(tmp.path()).unwrap()).unwrap();
        assert_eq!(ingest_from(&dir, &tx, &Intake::default()), 1);
        assert_eq!(
            entries(&dir),
            vec![reservation_path(&dir, "runs-across-restart")]
        );
        tx.send(StateMsg::Shutdown).unwrap();
        join.join().unwrap();

        assert!(spool_event_in(&dir, &start_event("newer"), 3, now));
        assert_eq!(entries(&dir).len(), 3);
        assert!(spool_event_in(
            &dir,
            &end_event("runs-across-restart"),
            3,
            now
        ));
        assert_eq!(entries(&dir).len(), 3);
        let (tx, join) =
            state::spawn_no_watcher(state::TTL, state::open_db(tmp.path()).unwrap()).unwrap();
        assert_eq!(ingest_from(&dir, &tx, &Intake::default()), 2);
        tx.send(StateMsg::Shutdown).unwrap();
        join.join().unwrap();

        let db = state::open_db(tmp.path()).unwrap();
        let duration: u64 = db
            .query_row(
                "SELECT duration_ms FROM commands WHERE id = 'runs-across-restart'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(duration, 1);
    }

    #[test]
    fn a_new_start_reclaims_only_two_expired_markers_at_capacity() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("spool");
        let now = SystemTime::now();
        for id in ["a", "b", "c"] {
            assert!(spool_event_in(&dir, &start_event(id), 6, now));
        }
        let later = SystemTime::now() + RESERVATION_LEASE + Duration::from_secs(1);
        assert!(spool_event_in(&dir, &start_event("new"), 6, later));
        let full = entries(&dir);
        assert_eq!(full.len(), 6);
        assert!(full.contains(&reservation_path(&dir, "new")));
        // One more expired marker is available, but the end needs no space.
        assert!(spool_event_in(&dir, &end_event("new"), 6, later));
        assert_eq!(entries(&dir), full);
    }

    #[test]
    fn expired_reservations_free_capacity_without_unlinking_completed_ends() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("spool");
        let now = SystemTime::now();
        assert!(spool_event_in(&dir, &start_event("z-abandoned"), 4, now));
        assert!(spool_event_in(&dir, &start_event("a-finished"), 4, now));
        assert!(spool_event_in(&dir, &end_event("a-finished"), 4, now));
        let abandoned = reservation_path(&dir, "z-abandoned");
        let finished = reservation_path(&dir, "a-finished");
        let old = now - RESERVATION_LEASE - Duration::from_secs(1);
        for path in [&abandoned, &finished] {
            File::open(path).unwrap().set_modified(old).unwrap();
        }
        assert!(spool_event_in(&dir, &end_event("unrelated"), 4, now));
        assert!(!abandoned.exists());
        assert!(finished.exists());
        assert_eq!(entries(&dir).len(), 4);
    }

    #[test]
    fn replay_reclaims_an_expired_marker_left_before_start_publication() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("spool");
        fs::create_dir(&dir).unwrap();
        let marker = reservation_path(&dir, "writer-crashed");
        fs::write(&marker, format!("{MARKER_PREFIX}writer-crashed")).unwrap();
        let old = SystemTime::now() - RESERVATION_LEASE - Duration::from_secs(1);
        File::open(&marker).unwrap().set_modified(old).unwrap();
        let (tx, _rx) = mpsc::channel();
        assert_eq!(ingest_from(&dir, &tx, &Intake::default()), 0);
        assert!(!marker.exists());
    }

    #[test]
    #[serial]
    fn poisoned_entries_are_unlinked_not_replayed() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            let dir = paths::spool_dir();
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("00000000-junk-start.req"), "NOT A REQUEST\n").unwrap();
            let (tx, _rx) = mpsc::channel();
            assert_eq!(ingest(&tx, &Intake::default()), 0);
            assert!(
                entries(&dir).is_empty(),
                "poison must be removed so it can't wedge the drain"
            );
        });
    }

    #[test]
    #[serial]
    fn tmp_files_are_invisible_to_replay() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            let dir = paths::spool_dir();
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("00000000000000000000-id-begin-1.req.tmp"),
                "partial",
            )
            .unwrap();
            let (tx, _rx) = mpsc::channel();
            assert_eq!(ingest(&tx, &Intake::default()), 0);
            assert!(entries(&dir).is_empty());
        });
    }
}
