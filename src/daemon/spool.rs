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
//! File names are `<nanos>-<event-id>-<kind>-<pid>.req`, built so plain
//! lexical order is replay order: the zero-padded nanosecond timestamp
//! leads, and the kind words are chosen so `begin` sorts before
//! `finish` — an instant command whose start and end land on the same
//! timestamp still replays in pair order (a ULID prefix flunked this:
//! within one millisecond its tail is random, and an end replayed
//! before its start no-ops against the missing row forever). The event
//! id lets `cmd-end` detect that its `cmd-start` is still queued and
//! follow it into the spool rather than racing ahead over the wire;
//! the pid is a pure uniquifier across concurrent shells.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::time::{SystemTime, UNIX_EPOCH};

use super::state::{HistoryWrite, Intake, LifecycleEvent, StateMsg};
use super::{paths, proto};

/// Upper bound on queued spool entries. A command can use two entries.
/// Once the spool fills, new events are dropped until replay frees space.
const SPOOL_CAP: usize = 1024;

/// Extension for complete, replayable entries. In-flight writes use
/// `.tmp` and are ignored by the reader until renamed.
const ENTRY_EXT: &str = "req";

/// Write `req` to the spool. Returns `true` if the entry was durably
/// queued. `false` means the event is lost, exactly as before the spool
/// existed: the spool is over cap, the request isn't a lifecycle event,
/// or the filesystem said no.
pub fn spool_event(req: &proto::Request) -> bool {
    let (event_id, kind) = match req {
        proto::Request::CmdStart(e) => (&e.id, "begin"),
        proto::Request::CmdEnd(e) => (&e.id, "finish"),
        _ => return false,
    };
    let dir = paths::spool_dir();
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    // Owner-only, like the socket dir: entries carry command lines. A
    // chmod failure means the dir isn't ours (e.g. a squatter
    // pre-created the /tmp fallback socket dir) — drop the event
    // rather than write command lines into a directory we don't
    // control.
    let Ok(meta) = fs::metadata(&dir) else {
        return false;
    };
    let mut perms = meta.permissions();
    perms.set_mode(0o700);
    if fs::set_permissions(&dir, perms).is_err() {
        return false;
    }
    // Replay only removes entries. Writers must hold this lock from the
    // capacity check through publication of the complete entry.
    let lock_path = paths::state_dir().join("spool-write.lock");
    let Ok(_writer) = super::lifecycle::lock_exclusive(&lock_path, libc::LOCK_EX) else {
        return false;
    };
    if entries(&dir).len() >= SPOOL_CAP {
        return false;
    }
    // Defensive: the event id lands in a file name. ULIDs are plain
    // Crockford base32, but a hand-crafted id must not traverse paths.
    let safe_id: String = event_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(
        "{nanos:020}-{safe_id}-{kind}-{}.{ENTRY_EXT}",
        std::process::id()
    );
    let tmp = dir.join(format!("{name}.tmp"));
    let mut line = proto::encode_request(req);
    line.push('\n');
    if fs::write(&tmp, line).is_err() {
        return false;
    }
    fs::rename(&tmp, dir.join(name)).is_ok()
}

/// Whether a `CMD_START` for `event_id` is still queued. `cmd-end`
/// consults this before publishing: an end delivered live while its
/// start sits in the spool would no-op against the missing row, and
/// the pair would never complete once the start replays.
#[must_use]
pub fn has_spooled_start(event_id: &str) -> bool {
    let needle = format!("-{event_id}-begin-");
    entries(&paths::spool_dir()).iter().any(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().contains(&needle))
    })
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
pub fn ingest_from(dir: &std::path::Path, state_tx: &Sender<StateMsg>, intake: &Intake) -> usize {
    let mut sent = 0;
    for path in entries(dir) {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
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

/// Complete spool entries, sorted so lexical (= chronological, thanks
/// to the leading zero-padded timestamp) order drives replay.
fn entries(dir: &std::path::Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == ENTRY_EXT))
        .collect();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::state;
    use serial_test::serial;
    use std::path::Path;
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
            let remaining = entries(&paths::spool_dir());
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
            assert!(entries(&paths::spool_dir()).is_empty());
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
    #[serial]
    fn has_spooled_start_matches_only_its_id() {
        let tmp = TempDir::new().unwrap();
        with_spool_dir(tmp.path(), || {
            assert!(!has_spooled_start("01BX5ZZKBKACTAV9WEVGEMMVRZ"));
            assert!(spool_event(&start_event("01BX5ZZKBKACTAV9WEVGEMMVRZ")));
            assert!(has_spooled_start("01BX5ZZKBKACTAV9WEVGEMMVRZ"));
            assert!(!has_spooled_start("01BX5ZZKBKACTAV9WEVGEMMVRA"));
        });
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
    fn tmp_files_are_invisible_to_reader_and_matcher() {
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
            assert!(!has_spooled_start("id"));
        });
    }
}
