//! Best-effort service diagnostics. Only log server-generated metadata.
//! File access and serialization stay off the prompt's critical path.
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(serde::Serialize)]
struct Record {
    timestamp_ms: u128,
    request_id: String,
    op: &'static str,
    outcome: String,
    latency_us: u128,
}

pub(super) fn record(request_id: String, op: &'static str, outcome: &str, elapsed: Duration) {
    static LOG: OnceLock<Option<mpsc::SyncSender<Record>>> = OnceLock::new();
    let Some(tx) = LOG.get_or_init(|| {
        crate::config::env_dir("CHEVRON_LOG_DIR")?;
        let (tx, rx) = mpsc::sync_channel(256);
        super::lifecycle::spawn_detached(
            "service-log",
            "one process-wide writer owned by the static LOG channel",
            move || {
                write_log(&super::paths::log_path(), &rx);
            },
        )
        .ok()?;
        Some(tx)
    }) else {
        return;
    };
    let _ = tx.try_send(Record {
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        request_id,
        op,
        outcome: outcome.into(),
        latency_us: elapsed.as_micros(),
    });
}

fn write_log(path: &std::path::Path, rx: &mpsc::Receiver<Record>) -> Option<()> {
    let _dir = crate::private_dir::open(path.parent()?).ok()?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != crate::private_dir::effective_uid()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return None;
    }
    let mut size = meta.len();
    for record in rx {
        let mut bytes = serde_json::to_vec(&record).ok()?;
        bytes.push(b'\n');
        size += bytes.len() as u64;
        if size > 4 * 1024 * 1024 {
            break;
        }
        file.write_all(&bytes).ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn refuses_links_shared_files_and_writes_past_limit() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.path().join("service");
        let link = dir.path().join("link");
        let append = |path: &std::path::Path| {
            let (tx, rx) = mpsc::channel();
            tx.send(Record {
                timestamp_ms: 0,
                request_id: "test".into(),
                op: "VERSION",
                outcome: "ok".into(),
                latency_us: 1,
            })
            .unwrap();
            drop(tx);
            write_log(path, &rx)
        };
        assert!(append(&file).is_some());
        let original = fs::read(&file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        symlink(&file, &link).unwrap();
        assert!(append(&link).is_none());
        let hard = dir.path().join("hard");
        fs::hard_link(&file, &hard).unwrap();
        assert!(append(&hard).is_none());
        fs::remove_file(hard).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(append(&file).is_none());
        assert_eq!(original, fs::read(&file).unwrap());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let cap = 4 * 1024 * 1024 - 1;
        OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(cap)
            .unwrap();
        append(&file);
        assert_eq!(fs::metadata(&file).unwrap().len(), cap);
    }
}
