//! Rank startup candidates inside the disposable Git helper. This process
//! has one deadline for both the history query and filesystem discovery.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};

use super::state::WarmRepo;

const DAY_MS: i64 = 86_400_000;
pub(super) const MAX_REPOS: usize = 8;

/// Read only the most recent history window, never the command text.
/// Release `SQLite` before touching any of the recorded directories.
fn directories(db: &Path, host: &str, now: i64) -> rusqlite::Result<Vec<(PathBuf, f64)>> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let mut statement = conn.prepare(
        "SELECT cwd, SUM(1.0 / (1.0 + (?1 - started_at) * 1.0 / ?2)) AS score
         FROM (SELECT cwd, started_at, hostname FROM commands
               WHERE started_at BETWEEN ?3 AND ?1
               ORDER BY started_at DESC LIMIT 4096)
         WHERE hostname = ?4 AND length(CAST(cwd AS BLOB)) BETWEEN 1 AND 4096
         GROUP BY cwd ORDER BY score DESC, cwd LIMIT 32",
    )?;
    let rows = statement.query_map(
        params![now, DAY_MS, now.saturating_sub(30 * DAY_MS), host],
        |row| Ok((PathBuf::from(row.get::<_, String>(0)?), row.get(1)?)),
    )?;
    rows.collect()
}

pub(super) fn rank(db: &Path, host: &str, now: i64) -> rusqlite::Result<Vec<WarmRepo>> {
    let mut worktrees = HashMap::new();
    for (cwd, score) in directories(db, host, now)? {
        let Some(repo) = discover(&cwd) else { continue };
        let entry = worktrees
            .entry(repo.workdir.clone())
            .or_insert((repo, 0.0_f64));
        entry.1 += score;
    }
    let mut ranked: Vec<_> = worktrees.into_values().collect();
    ranked.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.workdir.cmp(&b.workdir)));
    Ok(ranked
        .into_iter()
        .take(MAX_REPOS)
        .map(|(repo, _)| repo)
        .collect())
}

fn discover(cwd: &Path) -> Option<WarmRepo> {
    if !cwd.is_absolute() || !local_filesystem(cwd) {
        return None;
    }
    let repo = git2::Repository::discover(cwd).ok()?;
    let workdir = repo.workdir()?.canonicalize().ok()?;
    // History stores text. Skip unrepresentable paths instead of losing
    // the rest of the batch to JSON serialization.
    for path in [&workdir, repo.path(), repo.commondir()] {
        path.to_str()?;
        if !local_filesystem(path) {
            return None;
        }
    }
    Some(WarmRepo {
        workdir,
        git_dir: repo.path().to_owned(),
        common_dir: repo.commondir().to_owned(),
    })
}

/// Only speculate on known local filesystems. Network and unknown mounts
/// can still be queried normally by an interactive prompt.
fn local_filesystem(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: path is NUL-terminated and stat points to writable storage.
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: a successful statfs initialized the structure.
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_os = "macos")]
    {
        stat.f_flags & u32::try_from(libc::MNT_LOCAL).unwrap_or_default() != 0
    }
    #[cfg(target_os = "linux")]
    {
        matches!(
            stat.f_type,
            libc::EXT4_SUPER_MAGIC
                | libc::BTRFS_SUPER_MAGIC
                | libc::XFS_SUPER_MAGIC
                | libc::TMPFS_MAGIC
                | libc::OVERLAYFS_SUPER_MAGIC
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stat;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR_MS: i64 = 60 * 60 * 1000;

    fn record(conn: &Connection, id: &str, hostname: &str, cwd: &Path, started_at: i64) {
        conn.execute(
            "INSERT INTO commands (id, session_id, hostname, cwd, cmd, started_at)
             VALUES (?1, 's', ?2, ?3, 'true', ?4)",
            params![id, hostname, cwd.to_string_lossy(), started_at],
        )
        .unwrap();
    }

    #[test]
    fn ranking_is_bounded_and_ties_use_the_worktree_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let conn = super::super::state::open_db(&root).unwrap();
        let db = root.join(super::super::paths::DB_FILE);
        for i in (0..=MAX_REPOS).rev() {
            let path = root.join(format!("repo-{i:02}"));
            git2::Repository::init(&path).unwrap();
            record(&conn, &i.to_string(), "here", &path, 100);
        }
        let ranked = rank(&db, "here", 100).unwrap();
        assert_eq!(ranked.len(), MAX_REPOS);
        for (i, repo) in ranked.iter().enumerate() {
            assert_eq!(repo.workdir, root.join(format!("repo-{i:02}")));
        }
    }

    /// Recent use outweighs older use, directories inside one worktree add
    /// up, and other hosts, old history and non-repositories are skipped.
    #[test]
    fn worktrees_rank_by_recency_weighted_use() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (daily, old, other, plain) = (
            root.join("daily"),
            root.join("old"),
            root.join("other"),
            root.join("plain"),
        );
        for repo in [&daily, &old, &other] {
            git2::Repository::init(repo).unwrap();
        }
        std::fs::create_dir_all(daily.join("src")).unwrap();
        std::fs::create_dir(&plain).unwrap();

        let conn = super::super::state::open_db(&root).unwrap();
        let db = root.join(super::super::paths::DB_FILE);
        let now = 100 * 24 * HOUR_MS;
        // Three commands a day old outrank five from three weeks ago.
        for i in 0..3 {
            let cwd = if i == 0 {
                daily.join("src")
            } else {
                daily.clone()
            };
            record(&conn, &format!("d{i}"), "here", &cwd, now - 24 * HOUR_MS);
        }
        for i in 0..5 {
            record(
                &conn,
                &format!("o{i}"),
                "here",
                &old,
                now - 21 * 24 * HOUR_MS,
            );
        }
        record(&conn, "x", "elsewhere", &other, now);
        record(&conn, "y", "here", &other, now - 31 * 24 * HOUR_MS);
        record(&conn, "p", "here", &plain, now);
        record(&conn, "f", "here", &other, now + 1);
        record(&conn, "r", "here", Path::new("."), now);

        let ranked = rank(&db, "here", now).unwrap();
        let workdirs: Vec<&Path> = ranked.iter().map(|repo| repo.workdir.as_path()).collect();
        assert_eq!(workdirs, [daily.as_path(), old.as_path()]);
        assert_eq!(
            ranked[0].git_dir,
            daily.join(".git").canonicalize().unwrap()
        );
    }
}
