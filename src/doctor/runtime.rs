//! Live settings and a read-only, time-bounded daemon handshake.
use std::path::Path;

use crate::config::{Config, ShellConfig};
use crate::health::Check;

pub(super) fn section() -> Vec<Check> {
    let (config, config_check) = match crate::config::config_path() {
        Some(path) => load_shell_config(&path),
        None => (
            ShellConfig::default(),
            Check::info(
                "live_config",
                "live config",
                "no config location (HOME is not set); built-in defaults",
            ),
        ),
    };
    let live_env = std::env::var("CHEVRON_LIVE").ok();
    let scope = std::env::var("CHEVRON_LIVE_SCOPE").ok();
    let shell = std::env::var("SHELL").unwrap_or_default();
    let zsh = Path::new(&shell).file_name().is_some_and(|s| s == "zsh");
    let enabled = live_enabled(&config, live_env.as_deref());
    let disabled = std::env::var_os("CHEVRON_NO_DAEMON").is_some();
    let mut checks = vec![
        config_check,
        live_check(&config, live_env.as_deref(), zsh),
        scope_check(scope.as_deref()),
    ];
    if disabled {
        checks.push(Check::info_hint(
            "daemon_connection",
            "daemon connection",
            "daemon access disabled by CHEVRON_NO_DAEMON",
            "unset CHEVRON_NO_DAEMON to use daemon caching and live updates",
        ));
    } else {
        #[cfg(feature = "daemon")]
        {
            use crate::daemon::paths;
            let runtime = paths::socket_dir();
            let state = paths::state_dir();
            let runtime_check =
                private_dir_check("daemon_runtime_dir", "daemon runtime dir", &runtime);
            // Never probe a socket in a directory another user controls.
            let probe = runtime_check.is_none();
            checks.extend(runtime_check);
            if state != runtime {
                checks.extend(private_dir_check(
                    "daemon_state_dir",
                    "daemon state dir",
                    &state,
                ));
            }
            if probe {
                checks.push(daemon_check(&paths::socket_path(), enabled && zsh));
            }
        }
        #[cfg(not(feature = "daemon"))]
        {
            let _ = enabled;
            checks.push(Check::info(
                "daemon_connection",
                "daemon connection",
                "not compiled in",
            ));
        }
    }
    checks
}

fn load_shell_config(path: &Path) -> (ShellConfig, Check) {
    match crate::file_io::read_text(path, crate::file_io::CONFIG_LIMIT) {
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(config) => (
                config.shell,
                Check::info("live_config", "live config", path.display().to_string()),
            ),
            Err(_) => (
                ShellConfig::default(),
                Check::warn(
                    "live_config",
                    "live config",
                    format!("invalid config at {}; using defaults", path.display()),
                    "fix the TOML configuration; environment overrides still take precedence",
                ),
            ),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            ShellConfig::default(),
            Check::info(
                "live_config",
                "live config",
                format!("{} not present; built-in defaults", path.display()),
            ),
        ),
        Err(_) => (
            ShellConfig::default(),
            Check::warn(
                "live_config",
                "live config",
                format!("cannot read {}; using defaults", path.display()),
                "check the configuration file permissions",
            ),
        ),
    }
}

fn live_enabled(config: &ShellConfig, value: Option<&str>) -> bool {
    value.map_or(config.live, |v| !v.is_empty() && v != "0")
}

fn live_check(config: &ShellConfig, value: Option<&str>, zsh: bool) -> Check {
    let enabled = live_enabled(config, value);
    let state = if enabled { "enabled" } else { "disabled" };
    let source = if value.is_some() {
        "inherited CHEVRON_LIVE"
    } else {
        "config/default for the next shell initialization"
    };
    let summary = format!("{state} ({source})");
    if !zsh {
        return Check::info_hint(
            "live_prompt",
            "live prompt",
            summary,
            "live redraws are implemented for zsh; SHELL identifies the login shell, not necessarily the current process",
        );
    }
    if value.is_some_and(|v| v != "0" && v != "1") {
        return Check::warn(
            "live_prompt",
            "live prompt",
            summary,
            "use CHEVRON_LIVE=0 or 1; an empty value also disables live redraws",
        );
    }
    let hint = if enabled {
        "configuration only: this does not prove a subscriber is attached; inspect daemon connection below"
    } else {
        "live redraws are intentionally off; normal prompt rendering still works"
    };
    Check::info_hint("live_prompt", "live prompt", summary, hint)
}

fn scope_check(scope: Option<&str>) -> Check {
    match scope {
        None | Some("cwd") => Check::info(
            "live_scope",
            "live scope",
            "cwd: events from the current directory/repository",
        ),
        Some("all") => Check::info_hint(
            "live_scope",
            "live scope",
            "all: events from every repository",
            "use CHEVRON_LIVE_SCOPE=cwd to avoid unrelated repository redraws",
        ),
        Some(_) => Check::warn(
            "live_scope",
            "live scope",
            "unrecognized scope; shell uses cwd behavior",
            "set CHEVRON_LIVE_SCOPE to cwd or all",
        ),
    }
}

#[cfg(feature = "daemon")]
mod probe {
    use crate::daemon::client;
    use crate::daemon::proto::{self, DaemonVersion, Request, Response};
    use crate::process::{Deadline, Supervisor};
    use std::io::ErrorKind;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    pub(super) const CAPACITY: usize = 4;
    static PROBES: Supervisor = Supervisor::new("doctor-daemon-probe", CAPACITY);

    #[derive(Debug)]
    pub(super) enum Failure {
        Io(ErrorKind),
        Protocol,
        InvalidReply,
        Busy,
    }

    /// A blocked connect retains its slot even after the caller times out.
    /// No daemon spawn, restart or subscription.
    pub(super) fn version(
        path: &Path,
        budget: Duration,
    ) -> Result<(DaemonVersion, Duration), Failure> {
        let started = Instant::now();
        let deadline = started + budget;
        let path = path.to_owned();
        PROBES
            .run(Deadline::until(deadline), move || exchange(&path, deadline))
            .map_err(|e| match e.kind() {
                ErrorKind::WouldBlock => Failure::Busy,
                kind => Failure::Io(kind),
            })?
            .map(|version| (version, started.elapsed()))
    }

    fn exchange(path: &Path, deadline: Instant) -> Result<DaemonVersion, Failure> {
        let conn = UnixStream::connect(path).map_err(|e| Failure::Io(e.kind()))?;
        let mut reader = client::request_reader(
            &conn,
            deadline.saturating_duration_since(Instant::now()),
            Some(deadline),
        );
        let mut request = |req| {
            let text = client::exchange_frame(&mut reader, &proto::encode_request(&req), 4096)
                .map_err(|e| match e.kind() {
                    ErrorKind::InvalidData => Failure::InvalidReply,
                    kind => Failure::Io(kind),
                })?;
            proto::decode_response(&text).map_err(|_| Failure::InvalidReply)
        };
        match request(Request::Hello(proto::PROTO_VERSION))? {
            Response::Hello(v) if v == proto::PROTO_VERSION => {}
            Response::Hello(_) => return Err(Failure::Protocol),
            Response::Err(reason) if reason == proto::UNSUPPORTED_VERSION => {
                return Err(Failure::Protocol);
            }
            _ => return Err(Failure::InvalidReply),
        }
        match request(Request::Version)? {
            Response::Version(version) => Ok(version),
            _ => Err(Failure::InvalidReply),
        }
    }
}

#[cfg(feature = "daemon")]
/// A finding when the daemon directory `dir` exists but is not this user's
/// alone; `None` when it is private or not created yet. Clients will not
/// connect, spawn or spool there and the daemon refuses to serve from it.
#[cfg(feature = "daemon")]
fn private_dir_check(name: &'static str, label: &'static str, dir: &Path) -> Option<Check> {
    use crate::private_dir::Refusal;
    match crate::private_dir::open(dir) {
        Ok(_) | Err(Refusal::Absent) => None,
        Err(Refusal::Unsafe(reason)) => Some(Check::critical(
            name,
            label,
            reason,
            "security finding: another user may have created this directory to receive your \
             command history. The daemon will not start while it exists. Remove it if it is \
             not yours, or `chmod 700` it if it is; on multi-user hosts set XDG_RUNTIME_DIR to \
             a private directory",
        )),
        Err(Refusal::Failed(reason)) => Some(Check::warn(
            name,
            label,
            reason,
            "check the directory's permissions and CHEVRON_SOCKET_DIR",
        )),
    }
}

#[cfg(feature = "daemon")]
fn daemon_check(path: &Path, expected: bool) -> Check {
    use crate::daemon::{proto, state};
    use probe::Failure;
    use std::io::ErrorKind;
    use std::time::Duration;
    let restart =
        "run `chevron daemon stop`, then `chevron daemon start` to use the installed binary";
    match probe::version(path, Duration::from_millis(500)) {
        Ok((version, elapsed)) => {
            let restart = crate::daemon::client::restart_advice(&version.binary);
            let value = format!(
                "{}: binary {}, protocol {}, schema {}; {:.1} ms",
                path.display(),
                version.binary,
                version.proto,
                version.schema,
                elapsed.as_secs_f64() * 1000.0
            );
            if version.proto != proto::PROTO_VERSION
                || version.schema != state::CURRENT_SCHEMA_VERSION
            {
                Check::critical("daemon_connection", "daemon connection", value, restart)
            } else if version.binary != env!("CARGO_PKG_VERSION") {
                Check::warn(
                    "daemon_connection",
                    "daemon connection",
                    value,
                    format!("CLI is {}; {restart}", env!("CARGO_PKG_VERSION")),
                )
            } else {
                Check::ok("daemon_connection", "daemon connection", value)
            }
        }
        Err(Failure::Io(ErrorKind::NotFound)) if !expected => Check::info(
            "daemon_connection",
            "daemon connection",
            format!("not running ({} missing)", path.display()),
        ),
        Err(Failure::Io(ErrorKind::NotFound)) => Check::warn(
            "daemon_connection",
            "daemon connection",
            format!("not running ({} missing)", path.display()),
            "start it with `chevron daemon start` to receive live events",
        ),
        Err(Failure::Io(ErrorKind::ConnectionRefused)) => Check::warn(
            "daemon_connection",
            "daemon connection",
            format!("stale socket or no listener at {}", path.display()),
            restart,
        ),
        Err(Failure::Protocol) => Check::critical(
            "daemon_connection",
            "daemon connection",
            "protocol mismatch",
            restart,
        ),
        Err(Failure::Busy) => Check::warn(
            "daemon_connection",
            "daemon connection",
            "all local daemon probes are busy",
            "retry when an earlier check finishes",
        ),
        Err(Failure::Io(ErrorKind::TimedOut | ErrorKind::WouldBlock)) => Check::warn(
            "daemon_connection",
            "daemon connection",
            "no complete response within 500 ms",
            "daemon may be overloaded or stuck; check `chevron daemon status`",
        ),
        Err(Failure::InvalidReply) => Check::warn(
            "daemon_connection",
            "daemon connection",
            "invalid daemon response",
            restart,
        ),
        Err(Failure::Io(kind)) => Check::warn(
            "daemon_connection",
            "daemon connection",
            format!("cannot query {}: {kind:?}", path.display()),
            "check socket directory permissions and CHEVRON_SOCKET_DIR",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Severity;

    #[cfg(feature = "daemon")]
    fn peer(
        replies: Vec<crate::daemon::proto::Response>,
    ) -> (tempfile::TempDir, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Write};
        let tmp = tempfile::tempdir().unwrap();
        let listener =
            std::os::unix::net::UnixListener::bind(tmp.path().join("daemon.sock")).unwrap();
        let join = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut requests = Vec::new();
            for reply in replies {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                requests.push(line.trim().to_string());
                writeln!(stream, "{}", crate::daemon::proto::encode_response(&reply)).unwrap();
            }
            requests
        });
        (tmp, join)
    }

    #[test]
    #[cfg(feature = "daemon")]
    fn daemon_probe_is_read_only_and_reports_version_drift() {
        use crate::daemon::{
            proto::{DaemonVersion, PROTO_VERSION, Response},
            state,
        };
        for (binary, schema, expected) in [
            (
                env!("CARGO_PKG_VERSION"),
                state::CURRENT_SCHEMA_VERSION.to_string(),
                Severity::Ok,
            ),
            (
                "old-version",
                state::CURRENT_SCHEMA_VERSION.to_string(),
                Severity::Warn,
            ),
            (
                env!("CARGO_PKG_VERSION"),
                "unsupported".into(),
                Severity::Critical,
            ),
        ] {
            let (tmp, join) = peer(vec![
                Response::Hello(PROTO_VERSION),
                Response::Version(DaemonVersion {
                    binary: binary.into(),
                    proto: PROTO_VERSION,
                    schema,
                    build: env!("CHEVRON_BUILD_ID").into(),
                }),
            ]);
            let check = daemon_check(&tmp.path().join("daemon.sock"), true);
            assert_eq!(check.severity, expected, "{}", check.value);
            assert!(check.value.contains("ms"));
            assert_eq!(
                join.join().unwrap(),
                vec![format!("HELLO {PROTO_VERSION}"), "VERSION".into()]
            );
        }
    }

    #[test]
    #[cfg(feature = "daemon")]
    fn daemon_probe_distinguishes_missing_stale_and_invalid_protocol() {
        use crate::daemon::proto::{PROTO_VERSION, Response};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.sock");
        assert_eq!(daemon_check(&path, false).severity, Severity::Info);
        assert_eq!(daemon_check(&path, true).severity, Severity::Warn);
        assert!(!path.exists(), "doctor must not start or create a daemon");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(daemon_check(&path, true).value.contains("stale socket"));
        let (tmp, join) = peer(vec![Response::Hello(PROTO_VERSION + 1)]);
        assert_eq!(
            daemon_check(&tmp.path().join("daemon.sock"), true).severity,
            Severity::Critical
        );
        join.join().unwrap();
        let (tmp, join) = peer(vec![Response::Err("unsupported version".into())]);
        let check = daemon_check(&tmp.path().join("daemon.sock"), true);
        assert_eq!(check.severity, Severity::Critical, "{}", check.value);
        assert_eq!(check.value, "protocol mismatch");
        join.join().unwrap();
        let (tmp, join) = peer(vec![Response::Ack]);
        assert!(
            daemon_check(&tmp.path().join("daemon.sock"), true)
                .value
                .contains("invalid")
        );
        join.join().unwrap();
    }

    #[test]
    #[cfg(feature = "daemon")]
    fn unresponsive_daemon_cannot_stall_doctor() {
        use std::time::{Duration, Instant};
        if crate::process::run_isolated_test(
            "doctor::runtime::tests::unresponsive_daemon_cannot_stall_doctor",
            Duration::from_secs(10),
        ) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let join = std::thread::spawn(move || {
            use std::io::Write;
            let (mut stream, _) = listener.accept().unwrap();
            // Each byte arrives within the per-read timeout, but the frame never ends.
            let start = Instant::now();
            while stream.write_all(b"x").is_ok() {
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "probe still reading after timeout"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let start = Instant::now();
        let result = probe::version(&path, Duration::from_millis(200));
        assert!(
            matches!(
                result,
                Err(probe::Failure::Io(
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ))
            ),
            "{result:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        join.join().unwrap();
    }

    #[test]
    #[cfg(feature = "daemon")]
    fn stalled_probes_limit_connections_until_workers_exit() {
        use crate::daemon::proto::{PROTO_VERSION, Response};
        use std::io::ErrorKind;
        use std::time::Duration;

        // Isolate the process-wide slots from other doctor tests.
        if crate::process::run_isolated_test(
            "doctor::runtime::tests::stalled_probes_limit_connections_until_workers_exit",
            Duration::from_secs(10),
        ) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::scope(|scope| {
            let mut peers = Vec::new();
            for _ in 0..probe::CAPACITY {
                scope.spawn(|| {
                    assert!(probe::version(&path, Duration::from_secs(5)).is_err());
                });
                peers.push(listener.accept().unwrap().0);
            }
            for _ in 0..32 {
                let check = daemon_check(&path, true);
                assert_eq!(check.severity, Severity::Warn);
                assert!(check.value.contains("busy"), "{}", check.value);
            }
            listener.set_nonblocking(true).unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            drop(peers);
        });

        let (tmp, join) = peer(vec![Response::Hello(PROTO_VERSION + 1)]);
        let path = tmp.path().join("daemon.sock");
        loop {
            match probe::version(&path, Duration::from_secs(1)) {
                Err(probe::Failure::Busy) => std::thread::yield_now(),
                Err(probe::Failure::Protocol) => break,
                result => panic!("unexpected probe result: {result:?}"),
            }
        }
        assert_eq!(join.join().unwrap(), [format!("HELLO {PROTO_VERSION}")]);
    }

    #[test]
    fn inherited_disable_wins_over_config_and_is_not_an_error() {
        let enabled = ShellConfig {
            live: true,
            ..ShellConfig::default()
        };
        let check = live_check(&enabled, Some("0"), true);
        assert_eq!(check.severity, Severity::Info);
        assert!(check.value.starts_with("disabled"));
        assert!(check.value.contains("inherited CHEVRON_LIVE"));
        let cfg = ShellConfig::default();
        assert!(
            live_check(&cfg, Some("1"), true)
                .value
                .starts_with("enabled")
        );
        assert!(
            live_check(&cfg, None, true)
                .value
                .contains("next shell initialization")
        );
    }

    #[test]
    fn nonstandard_values_match_shell_semantics_but_warn() {
        assert_eq!(
            live_check(&ShellConfig::default(), Some("false"), true).severity,
            Severity::Warn
        );
        assert!(
            live_check(&ShellConfig::default(), Some(""), true)
                .value
                .starts_with("disabled")
        );
        assert_eq!(scope_check(Some("bogus")).severity, Severity::Warn);
        assert!(scope_check(Some("all")).hint.is_some());
    }

    #[test]
    fn invalid_config_does_not_echo_secret_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "password = SUPER_SECRET invalid toml").unwrap();
        let (_, check) = load_shell_config(&path);
        assert_eq!(check.severity, Severity::Warn);
        assert!(!check.value.contains("SUPER_SECRET"));
        assert!(!check.hint.unwrap().contains("SUPER_SECRET"));
        std::fs::write(&path, "[shell]\nlive = false\n").unwrap();
        assert!(!load_shell_config(&path).0.live);
    }
}
