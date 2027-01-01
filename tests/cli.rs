// Integration tests are a separate crate from the main binary; the bin's
// crate-root cfg_attr(test, allow(...)) doesn't reach here. Allow the same
// set explicitly so unwrap/expect can be used freely for fixtures. The
// crate's `ChildGuard` is private, so fixtures spawn and reap directly.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::disallowed_methods
)]

use assert_cmd::prelude::*;
use git2::Repository;
use predicates::prelude::*;
use std::process::Command;
use tempfile::TempDir;

/// A chevron Command that cannot reach the developer's own daemon or
/// history. Without this a plain `chevron git` in a test queried the
/// real chevrond — or, with none running, spawned this debug build as
/// the machine's daemon, which then served every prompt and outlived
/// the test run by its idle timeout. Tests that are about the daemon
/// opt back in: `DaemonGuard::cmd`, or `env_remove("CHEVRON_NO_DAEMON")`
/// together with a socket dir of their own.
fn cmd() -> Command {
    let mut c = Command::cargo_bin("chevron").unwrap();
    c.env("CHEVRON_NO_DAEMON", "1")
        .env("CHEVRON_SOCKET_DIR", "/nonexistent/chevron-tests")
        .env_remove("CHEVRON_STATE_DIR");
    c
}

/// Init a bare-minimum git repo with one empty commit so git operations work.
fn init_repo(dir: &std::path::Path) {
    commit_empty(&Repository::init(dir).unwrap());
}

fn commit_empty(repo: &Repository) {
    let mut config = repo.config().unwrap();
    config.set_str("user.name", "Test").unwrap();
    config.set_str("user.email", "test@test.com").unwrap();
    let sig = repo.signature().unwrap();
    let tree_id = repo.index().unwrap().write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();
}

#[cfg(not(target_os = "macos"))]
#[test]
fn probe_requires_launch_permission_and_reports_exec_errors() {
    use std::io::{Read as _, Write as _};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    // Model a one-shot launcher disappearing before it registers the PID.
    // Pass the socket as fd 0 so the fixture needs no inheritable descriptors.
    let dir = TempDir::new().unwrap();
    for (authorize, program) in [(false, "/bin/sh"), (true, "./missing")] {
        let (mut parent, peer) = UnixStream::pair().unwrap();
        let mut child = cmd()
            .current_dir(dir.path())
            .args([
                "--internal-probe-v1",
                "0",
                program,
                "-c",
                "echo ran > marker",
            ])
            .stdin(OwnedFd::from(peer))
            .spawn()
            .unwrap();
        if authorize {
            parent.write_all(&[1]).unwrap();
            parent
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut errno = [0; 4];
            parent.read_exact(&mut errno).unwrap();
            assert_eq!(i32::from_ne_bytes(errno), libc::ENOENT);
        }
        drop(parent);
        assert!(!child.wait().unwrap().success());
        assert!(!dir.path().join("marker").exists());
    }
}

#[test]
fn custom_probe_runs_in_the_prompt_directory_after_registration() {
    let dir = TempDir::new().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        r#"[segments]
order = ["custom_command", "character"]
[segment.custom_command]
command = 'test -f config.toml && printf "ready %s" "$PROBE_ARG"'
cache_secs = 0
timeout_ms = 2000
"#,
    )
    .unwrap();
    cmd()
        .args(["prompt", "20", "0", "0", "0"])
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("PWD", dir.path())
        .env("CHEVRON_CONFIG", config)
        .env("PROBE_ARG", "two words")
        .assert()
        .success()
        .stdout(predicate::str::contains("ready two words"));
}

#[test]
fn config_and_kubeconfig_do_not_wait_for_pipe_writers() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let pipe = root.join("pipe");
    let link = root.join("link");
    let cfg = root.join("config.toml");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    std::os::unix::fs::symlink(&pipe, &link).unwrap();
    std::fs::write(&cfg, "[segments]\norder=['k8s','character']").unwrap();
    for config in [&cfg, &pipe, &link] {
        assert_cmd::Command::from_std(cmd())
            .args(["prompt", "20", "0", "0", "0"])
            .current_dir(root)
            .env("HOME", root)
            .env("PWD", root)
            .env("CHEVRON_CONFIG", config)
            .env("KUBECONFIG", &link)
            .timeout(std::time::Duration::from_secs(5))
            .assert()
            .success()
            .stdout(predicate::str::contains(" $ "));
    }
}

#[test]
fn version_segments_skip_named_pipes() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let config = root.join("config.toml");
    std::fs::write(
        &config,
        r#"[segments]
order = ["node", "python", "rust_toolchain", "character"]
"#,
    )
    .unwrap();
    for name in ["Cargo.toml", "package.json", "pyproject.toml"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    for name in [
        ".node-version",
        "pyvenv.cfg",
        ".python-version",
        "rust-toolchain.toml",
    ] {
        assert!(
            Command::new("mkfifo")
                .arg(root.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    assert_cmd::Command::from_std(cmd())
        .args(["prompt", "20", "0", "0", "0"])
        .current_dir(root)
        .env("PWD", root)
        .env("HOME", root)
        .env("XDG_CACHE_HOME", root)
        .env("VIRTUAL_ENV", root)
        .env("CHEVRON_CONFIG", config)
        .env_remove("RUSTUP_TOOLCHAIN")
        .timeout(std::time::Duration::from_secs(5))
        .assert()
        .success()
        .stdout(predicate::str::contains(" $ "));
}

// ── dispatch ────────────────────────────────────────────────────────────────

#[test]
fn status_renders_github_check_buckets() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    let gh = tmp.path().join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    exit 0
fi
if [ "$1 $2 $3 $4" = "pr checks --json name,bucket" ]; then
    printf 'build\tpass\nunit\tfail\nintegration\tpending\n'
    exit 0
fi
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    cmd()
        .arg("status")
        .current_dir(tmp.path())
        .env("PATH", tmp.path())
        .assert()
        .success()
        .stdout(
            predicate::str::contains("CI checks:")
                .and(predicate::str::contains("\x1b[32m✓\x1b[0m build"))
                .and(predicate::str::contains("\x1b[31m✗\x1b[0m unit"))
                .and(predicate::str::contains("\x1b[33m●\x1b[0m integration")),
        );
}

#[test]
fn no_args_exits_failure() {
    cmd().assert().failure();
}

#[test]
fn unknown_subcommand_exits_failure() {
    cmd().arg("bogus").assert().failure();
}

// ── path ────────────────────────────────────────────────────────────────────

#[test]
fn path_home_dir_shows_tilde() {
    let tmp = TempDir::new().unwrap();
    // Canonicalize because macOS /var/folders is a symlink to /private/var/folders,
    // so current_dir() resolves to the real path while TempDir reports the symlink path.
    let real = tmp.path().canonicalize().unwrap();
    cmd()
        .arg("path")
        .current_dir(&real)
        .env("HOME", &real)
        .assert()
        .success()
        .stdout(predicate::str::contains("~"));
}

#[test]
fn path_non_home_dir_no_tilde() {
    let tmp = TempDir::new().unwrap();
    cmd()
        .arg("path")
        .current_dir(tmp.path())
        .env("HOME", "/nonexistent")
        .assert()
        .success()
        .stdout(predicate::str::contains("~").not());
}

#[test]
fn path_with_max_dir_size_arg() {
    let tmp = TempDir::new().unwrap();
    cmd()
        .args(["path", "5"])
        .current_dir(tmp.path())
        .env("HOME", "/nonexistent")
        .assert()
        .success();
}

// ── git ─────────────────────────────────────────────────────────────────────

#[test]
fn git_not_in_repo_succeeds() {
    let tmp = TempDir::new().unwrap();
    cmd().arg("git").current_dir(tmp.path()).assert().success();
}

#[test]
fn git_clean_repo_shows_branch_icon() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    cmd()
        .arg("git")
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{E0A0}")); // BRANCH_ICON
}

#[test]
fn git_dirty_repo_shows_dirty_indicator() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    std::fs::write(tmp.path().join("dirty.txt"), "x").unwrap();
    // Untracked file shows the pink bar and a `+` count indicator.
    cmd()
        .arg("git")
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("+"));
}

#[cfg(all(feature = "daemon", target_os = "macos"))]
#[test]
fn standby_scanner_takes_the_next_repo_at_dispatch_and_is_reaped_on_shutdown() {
    use chevron::daemon::{listener, state};
    use std::io::{Read, Write};
    use std::os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    };
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let wrapper = root.join("scanner");
    symlink(env!("CARGO_BIN_EXE_chevron"), root.join("real")).unwrap();
    // Refuse a second cold launch so a successful second scan proves
    // the first standby was actually used.
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
dir=${0%/*}
if [ "$#" -eq 2 ] && [ "$2" = --standby-v1 ]; then
    echo $$ >> "$dir/standbys"
elif [ -e "$dir/standbys" ]; then
    exit 1
fi
exec "$dir/real" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (tx, actor) =
        state::spawn_with_scanner(state::TTL, state::open_db(root).unwrap(), false, wrapper)
            .unwrap();
    let scan = |path| {
        let (mut client, server) = UnixStream::pair().unwrap();
        let prompt = serde_json::json!({"op":"PROMPT","client":client_version(),"path":path,"wait_ms":5000,"after_cmd":true});
        writeln!(client, "HELLO 2\n{prompt}\n{{\"op\":\"QUIT\"}}").unwrap();
        listener::handle_connection(
            server,
            &tx,
            &std::sync::Arc::default(),
            &state::Intake::default(),
            false,
        );
        let mut replies = String::new();
        client.read_to_string(&mut replies).unwrap();
        let reply: serde_json::Value =
            serde_json::from_str(replies.lines().nth(1).unwrap()).unwrap();
        assert_eq!(reply["state"], "fresh", "{replies}");
        reply["untracked"].as_u64().unwrap()
    };
    let pids = || {
        std::fs::read_to_string(root.join("standbys"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.parse::<i32>().ok())
            .collect::<Vec<_>>()
    };
    let first = root.join("first");
    init_repo(&first);
    assert_eq!(scan(first), 0);
    wait_until("first standby", 5, || !pids().is_empty());
    let second = root.join("another repo");
    init_repo(&second);
    std::fs::write(second.join("edit"), "new").unwrap();
    assert_eq!(scan(second), 1);
    wait_until("replacement standby", 5, || pids().len() == 2);
    actor.join().unwrap();
    for pid in pids() {
        // SAFETY: signal zero only tests whether the child still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}

#[test]
fn zero_git_wait_serves_cached_counts_but_never_after_a_command() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    std::fs::write(tmp.path().join("untracked"), "x").unwrap();
    let daemon = DaemonGuard::start();
    let prompt = |ran| {
        let out = daemon
            .cmd()
            .current_dir(tmp.path())
            .env("CHEVRON_CONFIG", tmp.path().join("absent.toml"))
            .env("CHEVRON_GIT_WAIT_MS", "0")
            .env("CHEVRON_CMD_RAN", ran)
            .arg("prompt")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(prompt("1").contains("\x1b[48;5;25m"));
    wait_until("a zero-wait prompt to reuse the scan", 5, || {
        prompt("0").contains("1+")
    });
    assert!(prompt("1").contains("\x1b[48;5;25m"));
}

#[test]
fn regression_empty_enter_observes_external_git_settings() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("work");
    init_repo(&root);
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir_all(xdg.join("git")).unwrap();
    let rules = xdg.join("git/ignore");
    let included = tmp.path().join("included");
    std::fs::write(&included, "[core]\nfilemode = false\n").unwrap();
    let repo = Repository::open(&root).unwrap();
    repo.config()
        .unwrap()
        .set_str("include.path", included.to_str().unwrap())
        .unwrap();
    let script = root.join("script");
    std::fs::write(&script, "echo hello\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("script")).unwrap();
    index.write().unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(root.join("sample"), "x").unwrap();

    let daemon = DaemonGuard::start_with_env(&[
        ("HOME", tmp.path().to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
    ]);
    let prompt = |ran, modified, untracked| {
        let out = daemon
            .cmd()
            .current_dir(&root)
            .env("CHEVRON_CONFIG", tmp.path().join("absent.toml"))
            .env("CHEVRON_GIT_WAIT_MS", "1000")
            .env("CHEVRON_CMD_RAN", ran)
            .arg("prompt")
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        // The staged file distinguishes a full snapshot from branch-only.
        assert!(text.contains("1✔"), "{text}");
        assert_eq!(text.contains("1✎"), modified, "{text}");
        assert_eq!(text.contains("1+"), untracked, "{text}");
    };
    prompt("1", false, true);
    std::fs::write(&rules, "sample\n").unwrap();
    prompt("0", false, false);
    std::fs::write(&included, "[core]\nfilemode = true\n").unwrap();
    prompt("0", true, false);
    std::fs::remove_file(rules).unwrap();
    prompt("0", true, true);
}

#[test]
fn reftable_reports_branch_and_changes_inline_and_through_daemon() {
    let tmp = TempDir::new().unwrap();
    let mut options = git2::RepositoryInitOptions::new();
    options
        .ref_format(git2::RefFormat::Reftable)
        .initial_head("example")
        .unwrap();
    commit_empty(&Repository::init_opts(tmp.path(), &options).unwrap());
    std::fs::write(tmp.path().join("sample"), "untracked").unwrap();
    let daemon = DaemonGuard::start();
    for mut command in [cmd(), daemon.cmd()] {
        command
            .current_dir(tmp.path())
            .arg("git")
            .env("CHEVRON_GIT_WAIT_MS", "1000")
            .assert()
            .success()
            .stdout(predicate::str::contains("example"))
            .stdout(predicate::str::contains("1+"));
    }
}

fn porcelain_git(root: &std::path::Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}: {result:?}");
    String::from_utf8(result.stdout).unwrap()
}

fn smudged_checkout(root: &std::path::Path) {
    let git = |args: &[&str]| porcelain_git(root, args);
    let sample = root.join("sample");
    // Git records the checkout's metadata alongside a different blob.
    git(&["config", "filter.demo.clean", "sed s/^visible:/stored:/"]);
    git(&["config", "filter.demo.smudge", "sed s/^stored:/visible:/"]);
    std::fs::write(&sample, "visible:one\n").unwrap();
    git(&["add", ".gitattributes", "sample"]);
    git(&["commit", "-qm", "filtered"]);
    std::fs::remove_file(&sample).unwrap();
    git(&["checkout", "--", "sample"]);
    assert_eq!(git(&["show", ":sample"]), "stored:one\n");
    assert_eq!(std::fs::read_to_string(&sample).unwrap(), "visible:one\n");
    // An index as old as the file forces libgit2 to compare the raw
    // checkout again, even though Git recorded its current stat data.
    std::fs::File::open(root.join(".git/index"))
        .unwrap()
        .set_modified(sample.metadata().unwrap().modified().unwrap())
        .unwrap();
}

#[test]
fn startup_prewarms_a_historical_repository_without_a_prompt() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_repo(root);
    std::fs::write(root.join(".gitattributes"), "sample filter=demo\n").unwrap();
    smudged_checkout(root);
    let dir = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    cmd()
        .args(["event", "cmd-start", "startup-test"])
        .arg(root)
        .arg("true")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .assert()
        .success();
    // The filtered checkout publishes evidence only on an actual scan.
    // Polling PROMPT or STATUS here would populate the cache itself.
    let _daemon =
        DaemonGuard::start_customized(dir, &[("XDG_CACHE_HOME", cache.path().to_str().unwrap())]);
    let evidence = cache.path().join("chevron/filtered-v1");
    wait_until("startup Git scan from spooled history", 15, || {
        std::fs::read_dir(&evidence).is_ok_and(|mut files| files.next().is_some())
    });
}

#[test]
fn regression_git_porcelain_matches_inline_and_daemon_counts() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    init_repo(root);
    let git = |args: &[&str]| porcelain_git(root, args);
    std::fs::write(root.join(".gitattributes"), "sample filter=demo\n").unwrap();
    let sample = root.join("sample");
    std::fs::write(&sample, "original").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let cache = TempDir::new().unwrap();
    let daemon_cache = TempDir::new().unwrap();
    let daemon =
        DaemonGuard::start_with_env(&[("XDG_CACHE_HOME", daemon_cache.path().to_str().unwrap())]);
    let check = |expected: &str| {
        assert_eq!(
            git(&["--no-optional-locks", "status", "--porcelain"]),
            expected
        );
        let index = root.join(".git/index");
        let before = std::fs::read(&index).unwrap();
        for mut command in [cmd(), daemon.cmd()] {
            let result = command
                .current_dir(root)
                .env("CHEVRON_CONFIG", root.join("absent.toml"))
                .env("XDG_CACHE_HOME", cache.path())
                .env("CHEVRON_CMD_RAN", "1")
                .env("CHEVRON_GIT_WAIT_MS", "1000")
                .arg("prompt")
                .assert()
                .success();
            assert!(
                std::fs::read(&index).unwrap() == before,
                "prompt rewrote the Git index for {expected:?}"
            );
            if expected.is_empty() {
                result.stdout(predicate::str::contains("\x1b[48;5;148m"));
            } else {
                result
                    .stdout(predicate::str::contains("1✎"))
                    .stdout(predicate::str::contains("1✔").not());
            }
        }
    };
    std::fs::write(&sample, "changed contents").unwrap();
    check(" M sample\n");
    std::fs::remove_file(&sample).unwrap();
    check(" D sample\n");
    std::os::unix::fs::symlink("other", &sample).unwrap();
    check(" T sample\n");
    git(&["restore", "sample"]);
    git(&["config", "core.filemode", "true"]);
    git(&["config", "filter.demo.clean", "cat"]);
    git(&["config", "filter.demo.smudge", "cat"]);
    std::fs::write(&sample, "replaced").unwrap();
    check(" M sample\n");
    git(&["restore", "sample"]);
    std::fs::set_permissions(&sample, std::fs::Permissions::from_mode(0o755)).unwrap();
    check(" M sample\n");
    git(&["restore", "sample"]);

    smudged_checkout(root);
    check("");
    // Keep the bytes intact but invalidate Git's stat shortcut.
    let earlier =
        sample.metadata().unwrap().modified().unwrap() - std::time::Duration::from_secs(3);
    std::fs::File::open(&sample)
        .unwrap()
        .set_modified(earlier)
        .unwrap();
    check("");
    check_unverified_checkout(root, cache.path(), git);
    std::fs::write(&sample, "visible:two\n").unwrap();
    check(" M sample\n");
    git(&["restore", "sample"]);
    std::fs::write(root.join("empty"), "").unwrap();
    git(&["add", "-N", "empty"]);
    check(" A empty\n");
}

fn check_unverified_checkout(
    root: &std::path::Path,
    cache: &std::path::Path,
    git: impl Fn(&[&str]) -> String,
) {
    // Without a verified checkout, or with a different filter, a scan
    // must stay conservative. Neither path may launch a filter itself.
    let cold = TempDir::new().unwrap();
    cmd()
        .current_dir(root)
        .env("XDG_CACHE_HOME", cold.path())
        .arg("git")
        .assert()
        .success()
        .stdout(predicate::str::contains("1✎"));
    git(&["config", "filter.demo.clean", "touch filter-ran"]);
    cmd()
        .current_dir(root)
        .env("XDG_CACHE_HOME", cache)
        .arg("git")
        .assert()
        .success()
        .stdout(predicate::str::contains("1✎"));
    assert!(!root.join("filter-ran").exists());
    git(&["config", "filter.demo.clean", "sed s/^visible:/stored:/"]);
}

#[test]
fn split_index_never_paints_a_dirty_tree_clean() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    std::fs::write(tmp.path().join("untracked"), "x").unwrap();
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(tmp.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(args)
            .assert()
            .success();
    };
    git(&["update-index", "--split-index"]);
    let daemon = DaemonGuard::start();
    for arg in ["git", "prompt"] {
        for mut command in [cmd(), daemon.cmd()] {
            command
                .current_dir(tmp.path())
                .env("CHEVRON_CONFIG", tmp.path().join("absent.toml"))
                .env("CHEVRON_CMD_RAN", "1")
                .env("CHEVRON_GIT_WAIT_MS", "1000")
                .arg(arg)
                .assert()
                .success()
                .stdout(predicate::str::contains("\x1b[48;5;148m").not())
                .stdout(
                    predicate::str::contains("\x1b[48;5;25m").or(predicate::str::contains("1+")),
                );
        }
    }
    git(&["update-index", "--no-split-index"]);
    daemon
        .cmd()
        .current_dir(tmp.path())
        .arg("git")
        .assert()
        .success()
        .stdout(predicate::str::contains("1+"));
}

// ── nix-shell ────────────────────────────────────────────────────────────────

#[test]
fn nix_shell_unset_produces_no_output() {
    cmd()
        .arg("nix-shell")
        .env_remove("IN_NIX_SHELL")
        .assert()
        .success()
        .stdout("");
}

#[test]
fn nix_shell_set_shows_snowflake_and_label() {
    cmd()
        .arg("nix-shell")
        .env("IN_NIX_SHELL", "impure")
        .assert()
        .success()
        .stdout(predicate::str::contains("nix"))
        .stdout(predicate::str::contains("❄"));
}

// ── aws ──────────────────────────────────────────────────────────────────────

#[test]
fn aws_unset_produces_no_output() {
    cmd()
        .arg("aws")
        .env_remove("AWS_PROFILE")
        .assert()
        .success()
        .stdout("");
}

#[test]
fn aws_set_shows_profile_name() {
    cmd()
        .arg("aws")
        .env("AWS_PROFILE", "prod-admin")
        .assert()
        .success()
        .stdout(predicate::str::contains("prod-admin"));
}

// ── prompt ───────────────────────────────────────────────────────────────────

#[test]
fn prompt_succeeds_with_all_args() {
    let tmp = TempDir::new().unwrap();
    cmd()
        .args(["prompt", "20", "0", "0", "0"])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("USER", "testuser")
        .env_remove("IN_NIX_SHELL")
        .env_remove("AWS_PROFILE")
        .env_remove("VIRTUAL_ENV")
        .env_remove("TMUX")
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn prompt_defaults_when_args_omitted() {
    let tmp = TempDir::new().unwrap();
    cmd()
        .arg("prompt")
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("USER", "testuser")
        .env_remove("IN_NIX_SHELL")
        .env_remove("AWS_PROFILE")
        .env_remove("VIRTUAL_ENV")
        .env_remove("TMUX")
        .assert()
        .success();
}

#[test]
fn prompt_nonzero_exit_includes_code_in_output() {
    let tmp = TempDir::new().unwrap();
    // exit code 127 should appear in the error badge
    cmd()
        .args(["prompt", "20", "127", "0", "0"])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("USER", "testuser")
        .env_remove("IN_NIX_SHELL")
        .env_remove("AWS_PROFILE")
        .env_remove("VIRTUAL_ENV")
        .env_remove("TMUX")
        .assert()
        .success()
        .stdout(predicate::str::contains("127"));
}

#[test]
fn prompt_in_tmux_produces_two_lines() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    let output = cmd()
        .args(["prompt", "20", "0", "0", "0"])
        .current_dir(tmp.path())
        .env("HOME", "/nonexistent")
        .env("USER", "testuser")
        .env("TMUX", "/tmp/tmux-1000/default,12345,0")
        .env_remove("IN_NIX_SHELL")
        .env_remove("AWS_PROFILE")
        .env_remove("VIRTUAL_ENV")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains('\n'),
        "tmux mode should produce two lines: {text:?}"
    );
}

#[test]
fn prompt_ignores_the_retired_cache_file_env_var() {
    // The v1 fast path wrote the rendered prompt wherever CHEVRON_CACHE_FILE
    // pointed. The variable is inert now: rendering succeeds and no file or
    // directory appears.
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    let cache = tmp.path().join("cache").join("last-prompt");
    cmd()
        .args(["prompt", "20", "0", "0", "0"])
        .current_dir(tmp.path())
        .env("CHEVRON_CACHE_FILE", &cache)
        .env_remove("IN_NIX_SHELL")
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
    assert!(!cache.exists(), "prompt must not write a cache file");
    assert!(
        !tmp.path().join("cache").exists(),
        "prompt must not create the cache directory"
    );
}

// ── legacy prompt cache retirement ───────────────────────────────────────────

fn legacy_dir_in(runtime: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata(runtime).unwrap().uid();
    runtime.join(format!("chevron-{uid}"))
}

fn seed_legacy_dir(runtime: &std::path::Path, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = legacy_dir_in(runtime);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    std::fs::write(dir.join("last-prompt"), "/x\n%{poison%}\n").unwrap();
    std::fs::write(dir.join("last-prompt.tmp"), "partial").unwrap();
    dir
}

fn init_zsh_with_runtime(runtime: &std::path::Path) -> Command {
    let mut c = cmd();
    c.args(["init", "zsh"])
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("CHEVRON_NOTICE");
    c
}

#[test]
fn only_zsh_init_touches_the_retired_zsh_cache() {
    let runtime = TempDir::new().unwrap();
    let dir = seed_legacy_dir(runtime.path(), 0o700);
    for shell in ["bash", "fish"] {
        cmd()
            .args(["init", shell])
            .env("XDG_RUNTIME_DIR", runtime.path())
            .assert()
            .success();
        assert!(dir.join("last-prompt").exists(), "{shell}");
        assert!(dir.join("last-prompt.tmp").exists(), "{shell}");
    }
}

#[test]
fn init_zsh_removes_legacy_prompt_cache_entries() {
    let runtime = TempDir::new().unwrap();
    let dir = seed_legacy_dir(runtime.path(), 0o700);
    init_zsh_with_runtime(runtime.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("add-zsh-hook"))
        .stderr(predicate::str::contains("chevron: ").not());
    assert!(!dir.join("last-prompt").exists());
    assert!(!dir.join("last-prompt.tmp").exists());
    assert!(dir.is_dir(), "the directory itself is left alone");
    // Idempotent: a second start finds nothing and stays quiet.
    init_zsh_with_runtime(runtime.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("chevron: ").not());
}

#[test]
fn init_zsh_unlinks_a_symlinked_legacy_entry_and_keeps_its_target() {
    use std::os::unix::fs::PermissionsExt;
    let runtime = TempDir::new().unwrap();
    let dir = legacy_dir_in(runtime.path());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let victim = runtime.path().join("victim");
    std::fs::write(&victim, "keep me").unwrap();
    std::os::unix::fs::symlink(&victim, dir.join("last-prompt")).unwrap();
    init_zsh_with_runtime(runtime.path()).assert().success();
    assert!(
        std::fs::symlink_metadata(dir.join("last-prompt")).is_err(),
        "the link itself is removed"
    );
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
}

#[test]
fn init_zsh_refuses_an_unsafe_legacy_dir_and_prints_one_notice() {
    let runtime = TempDir::new().unwrap();
    let dir = seed_legacy_dir(runtime.path(), 0o755);
    init_zsh_with_runtime(runtime.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("add-zsh-hook"))
        .stderr(
            predicate::str::contains("chevron: ")
                .and(predicate::str::contains("accessible to other users"))
                .and(predicate::str::contains("chevron doctor")),
        );
    assert!(
        dir.join("last-prompt").exists(),
        "nothing inside an unsafe directory is touched"
    );
    // CHEVRON_NOTICE=0 silences the line; the refusal stands.
    init_zsh_with_runtime(runtime.path())
        .env("CHEVRON_NOTICE", "0")
        .assert()
        .success()
        .stderr(predicate::str::contains("chevron: ").not());
    assert!(dir.join("last-prompt").exists());
}

#[test]
fn init_zsh_instant_prompt_is_comment_only() {
    let out = cmd()
        .args(["init", "zsh", "--instant-prompt"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("chevron-instant-prompt-v2"), "{text}");
    assert!(
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .all(|l| l.starts_with('#')),
        "instant-prompt output must be comment-only:\n{text}"
    );
}

// ── version ─────────────────────────────────────────────────────────────────

#[test]
fn version_prints_crate_version_and_build_id() {
    // `chevron 0.7.0 (a1b2c3d4e5f6)`, `(a1b2c3d4e5f6-dirty)` or `(unknown)`:
    // the id is what distinguishes two builds of the same crate version.
    let out = cmd()
        .arg("version")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    let line = text.trim_end();
    let prefix = format!("chevron {} (", env!("CARGO_PKG_VERSION"));
    assert!(line.starts_with(&prefix), "{line}");
    assert!(line.ends_with(')'), "{line}");
    let id = &line[prefix.len()..line.len() - 1];
    let core = id.strip_suffix("-dirty").unwrap_or(id);
    assert!(
        core == "unknown" || (core.len() >= 7 && core.chars().all(|c| c.is_ascii_hexdigit())),
        "unexpected build id {id:?}"
    );
    assert_eq!(
        id,
        env!("CHEVRON_BUILD_ID"),
        "tests and binary come from one build"
    );
}

// ── tmux-title ───────────────────────────────────────────────────────────────

#[test]
fn tmux_title_home_dir_shows_tilde() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().canonicalize().unwrap();
    cmd()
        .arg("tmux-title")
        .current_dir(&real)
        .env("HOME", &real)
        .assert()
        .success()
        .stdout(predicate::str::contains("~"));
}

#[test]
fn tmux_title_non_repo_shows_folder_emoji() {
    let tmp = TempDir::new().unwrap();
    cmd()
        .arg("tmux-title")
        .current_dir(tmp.path())
        .env("HOME", "/nonexistent")
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1F4C1}")); // 📁
}

#[test]
fn tmux_title_clean_repo_shows_branch_icon() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    cmd()
        .arg("tmux-title")
        .current_dir(tmp.path())
        .env("HOME", "/nonexistent")
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{E0A0}")); // BRANCH_ICON
}

// ── init ─────────────────────────────────────────────────────────────────────

#[test]
fn init_zsh_outputs_hook_registration() {
    cmd()
        .args(["init", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("add-zsh-hook"))
        .stdout(predicate::str::contains("chevron prompt"));
}

#[test]
fn init_without_shell_arg_exits_failure() {
    cmd().arg("init").assert().failure();
}

#[test]
fn init_bash_outputs_prompt_command() {
    cmd()
        .args(["init", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("PROMPT_COMMAND"))
        .stdout(predicate::str::contains("chevron prompt"));
}

#[test]
fn init_fish_outputs_fish_prompt() {
    cmd()
        .args(["init", "fish"])
        .assert()
        .success()
        .stdout(predicate::str::contains("fish_prompt"))
        .stdout(predicate::str::contains("chevron prompt"));
}

#[test]
fn init_unsupported_shell_exits_failure() {
    cmd().args(["init", "tcsh"]).assert().failure();
}

// ── status ───────────────────────────────────────────────────────────────────

#[test]
fn status_in_repo_shows_commits() {
    let tmp = TempDir::new().unwrap();
    init_repo(tmp.path());
    cmd()
        .arg("status")
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Recent commits"))
        .stdout(predicate::str::contains("init"));
}

#[test]
fn status_not_in_repo_exits_failure() {
    let tmp = TempDir::new().unwrap();
    cmd()
        .arg("status")
        .current_dir(tmp.path())
        .assert()
        .failure();
}

// ── health ───────────────────────────────────────────────────────────────────

#[test]
fn health_fast_no_color_emits_core_checks() {
    cmd()
        .args(["health", "--fast", "--no-color"])
        .assert()
        // exit can be 0/1/2 depending on machine state; just confirm it ran
        .stdout(predicate::str::contains("System Health Report"))
        .stdout(predicate::str::contains("System Load"))
        .stdout(predicate::str::contains("Memory Usage"))
        .stdout(predicate::str::contains("Disk Usage"));
}

#[test]
fn health_unknown_flag_exits_two() {
    cmd().args(["health", "--bogus"]).assert().code(2);
}

#[test]
fn health_help_exits_zero() {
    cmd().args(["health", "--help"]).assert().code(0);
}

#[test]
fn health_check_single_load_succeeds() {
    cmd()
        .args(["health", "--check", "load", "--no-color"])
        .assert()
        .stdout(predicate::str::contains("System Load"));
}

#[test]
fn health_check_value_only_prints_just_value() {
    let output = cmd()
        .args(["health", "--check", "load", "--value"])
        .assert()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8_lossy(&output);
    // Should be a single line: "<load> (<per-core> per core)\n"
    assert!(text.contains("per core"), "unexpected: {text:?}");
    assert!(!text.contains("System Load"), "label leaked: {text:?}");
    assert!(!text.contains('\x1b'), "ANSI leaked: {text:?}");
}

#[test]
fn health_check_unknown_name_exits_two() {
    cmd().args(["health", "--check", "nosuch"]).assert().code(2);
}

#[test]
fn health_value_without_check_errors() {
    cmd().args(["health", "--value"]).assert().code(2);
}

#[test]
fn health_json_full_has_checks_wrapper() {
    cmd()
        .args(["health", "--fast", "--json"])
        .assert()
        .stdout(predicate::str::starts_with("{\"checks\":["))
        .stdout(predicate::str::contains("\"name\":\"load\""))
        .stdout(predicate::str::contains("\"severity\":"));
}

#[test]
fn health_check_json_emits_bare_object() {
    cmd()
        .args(["health", "--check", "load", "--json"])
        .assert()
        .stdout(predicate::str::starts_with("{\"name\":\"load\""))
        .stdout(predicate::str::contains("\"severity\":"));
}

#[test]
fn health_config_tight_memory_threshold_triggers_critical() {
    // Memory is normally well under 95%; with a 1%/2% threshold any real
    // machine will land at critical.
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("chevron.toml");
    std::fs::write(
        &cfg_path,
        "[health.thresholds]\nmemory_warn = 1\nmemory_critical = 2\n",
    )
    .unwrap();
    cmd()
        .args(["health", "--check", "memory", "--json"])
        .env("CHEVRON_CONFIG", &cfg_path)
        .assert()
        .stdout(predicate::str::contains("\"severity\":\"critical\""));
}

#[test]
fn health_config_disabled_check_omitted_from_report() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("chevron.toml");
    std::fs::write(&cfg_path, "[health]\ndisabled = [\"memory\"]\n").unwrap();
    cmd()
        .args(["health", "--fast", "--json"])
        .env("CHEVRON_CONFIG", &cfg_path)
        .assert()
        .stdout(predicate::str::contains("\"name\":\"memory\"").not())
        .stdout(predicate::str::contains("\"name\":\"load\""));
}

#[test]
fn health_config_disabled_check_still_runs_in_single_check_mode() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("chevron.toml");
    std::fs::write(&cfg_path, "[health]\ndisabled = [\"memory\"]\n").unwrap();
    cmd()
        .args(["health", "--check", "memory", "--json"])
        .env("CHEVRON_CONFIG", &cfg_path)
        .assert()
        .stdout(predicate::str::contains("\"name\":\"memory\""));
}

// ── weather ──────────────────────────────────────────────────────────────────

#[cfg(feature = "weather")]
#[test]
fn weather_help_lists_all_flags() {
    cmd()
        .args(["weather", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--lat"))
        .stdout(predicate::str::contains("--lon"))
        .stdout(predicate::str::contains("--provider"))
        .stdout(predicate::str::contains("--units"))
        .stdout(predicate::str::contains("--cache-ttl"))
        .stdout(predicate::str::contains("--no-show-city"))
        .stdout(predicate::str::contains("--no-show-icon"))
        .stdout(predicate::str::contains("--use-nerd-font"))
        .stdout(predicate::str::contains("CHEVRON_WEATHER_"));
}

#[cfg(feature = "weather")]
#[test]
fn weather_parse_errors_are_silent() {
    let tmp = TempDir::new().unwrap();
    // The parser falls back to defaults. Supply an offline configuration
    // so even a parse error cannot contact either location or weather APIs.
    let config = tmp.path().join("config.toml");
    std::fs::write(
        &config,
        "[weather]\nlat = 1.0\nlon = 2.0\nprovider = 'unused'\n",
    )
    .unwrap();
    for args in [&["--bogus-flag"][..], &["--lat", "not-a-number"]] {
        cmd()
            .arg("weather")
            .args(args)
            .env("XDG_CACHE_HOME", tmp.path())
            .env("CHEVRON_CONFIG", &config)
            .assert()
            .success()
            .stdout("");
    }
}

#[cfg(feature = "weather")]
#[test]
fn weather_location_cmd_failure_uses_cached_ip_without_poisoning_command() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("chevron");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("weather.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache = serde_json::json!({
        "locations": {"ip":{"resolved_at":now, "lat":1.0, "lon":2.0}},
        "hits":{"openmeteo:1.00:2.00:metric:city=true,icon=true,nerd=false:labels=[null,null]":
                {"fetched_at":now, "rendered":"IP forecast"}}
    });
    std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
    cmd()
        .args(["weather", "--location-cmd", "false"])
        .env_clear()
        .env("XDG_CACHE_HOME", tmp.path())
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout("IP forecast");
    let cache: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(cache["locations"].as_object().unwrap().len(), 1);
    assert_eq!(cache["retries"].as_object().unwrap().len(), 1);
}

/// A fresh cache answers without re-resolving the location: the status
/// bar runs this every second, and resolution may cost a network round
/// trip (IP geolocation) or a command spawn.
#[cfg(feature = "weather")]
#[test]
fn weather_cache_reuses_only_the_matching_location_command() {
    let tmp = TempDir::new().unwrap();
    let marker = tmp.path().join("resolved");
    let location_cmd = format!(": > '{}'; echo '47.25|-122.44'", marker.display());
    let weather = || {
        let mut command = cmd();
        command
            .arg("weather")
            .env("XDG_CACHE_HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .env("HOME", tmp.path())
            .env_remove("CHEVRON_WEATHER_LAT")
            .env_remove("CHEVRON_WEATHER_LON")
            .env_remove("CHEVRON_WEATHER_LOCATION_CMD")
            .env_remove("CHEVRON_WEATHER_CACHE_TTL");
        command
    };
    weather()
        .args(["--provider", "unused", "--location-cmd", &location_cmd])
        .assert()
        .success();
    std::fs::remove_file(&marker).unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache_path = tmp.path().join("chevron/weather.json");
    let mut cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    cache["hits"] = serde_json::json!({
        "openmeteo:47.25:-122.44:metric:city=true,icon=true,nerd=false:labels=[null,null]":
            {"fetched_at": now, "rendered": "Tacoma 12C-CACHED"},
        "openmeteo:47.61:-122.33:metric:city=true,icon=true,nerd=false:labels=[null,null]":
            {"fetched_at": now, "rendered": "Seattle 13C-CACHED"}
    });
    std::fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();

    let forecast = |command: &str| {
        let mut invocation = weather();
        invocation.args([
            "--provider",
            "openmeteo",
            "--units",
            "metric",
            "--show-city",
            "--show-icon",
            "--no-use-nerd-font",
            "--location-cmd",
            command,
        ]);
        invocation
    };
    forecast(&location_cmd)
        .assert()
        .success()
        .stdout("Tacoma 12C-CACHED");
    assert!(!marker.exists(), "location command ran despite fresh cache");
    forecast("echo '47.61|-122.33'")
        .assert()
        .success()
        .stdout("Seattle 13C-CACHED");
    forecast(&location_cmd)
        .assert()
        .success()
        .stdout("Tacoma 12C-CACHED");
    assert!(!marker.exists(), "location command ran despite fresh cache");
}

/// The shell hooks pass `$PWD` and the raw command line as argv;
/// neither is guaranteed UTF-8, and `env::args()` panics on it.
#[test]
fn non_utf8_arguments_do_not_panic() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = TempDir::new().unwrap();
    let out = cmd()
        .args(["event", "cmd-start", "SESS", "/tmp"])
        .arg(std::ffi::OsStr::from_bytes(b"echo \xff\xfe"))
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env("CHEVRON_NO_DAEMON", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(101), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
}

/// The names chevron shows are not chevron's: a directory, a branch, a
/// profile. Their control characters must arrive spelled out. Printed
/// raw, a directory named `ESC ] 0 ; ... BEL` retitled the window and
/// `ESC [ 6 n` had the terminal type its answer into the command line,
/// every time the prompt drew.
#[test]
fn control_characters_in_names_reach_no_terminal() {
    /// Control characters in `out` other than the colour changes
    /// chevron emits itself (`ESC [ parameters m`) and `allowed`.
    fn stray_controls(out: &[u8], allowed: &[char]) -> Vec<char> {
        let text = String::from_utf8_lossy(out);
        let mut rest = &*text;
        let mut found = Vec::new();
        while let Some(c) = rest.chars().next() {
            let colour = rest.strip_prefix("\x1b[").and_then(|body| {
                let params = body
                    .bytes()
                    .take_while(|b| b.is_ascii_digit() || *b == b';')
                    .count();
                body[params..].starts_with('m').then_some(2 + params + 1)
            });
            if colour.is_none() && c.is_control() && !allowed.contains(&c) {
                found.push(c);
            }
            rest = &rest[colour.unwrap_or(c.len_utf8())..];
        }
        found
    }

    let hostile = "a\x1b]0;PWNED\x07b\x1b[2Jc\x1b[6nd\u{9b}31me";
    let home = TempDir::new().unwrap();
    let dir = home.path().join(hostile);
    std::fs::create_dir(&dir).unwrap();
    init_repo(&dir);
    {
        // git itself refuses the C0 range in a ref name, not C1.
        let repo = Repository::open(&dir).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("br\u{9b}2JANCH", &head, false).unwrap();
        repo.set_head("refs/heads/br\u{9b}2JANCH").unwrap();
    }
    let run = |args: &[&str], shell: &str| {
        let out = cmd()
            .args(args)
            .current_dir(&dir)
            .env("HOME", home.path())
            .env("CHEVRON_CONFIG", home.path().join("no-config.toml"))
            .env("CHEVRON_SHELL", shell)
            .env("TMUX", "/tmp/tmux-test,1,0")
            .env("AWS_PROFILE", hostile)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out.stdout
    };

    for shell in ["zsh", "bash", "fish"] {
        let out = run(&["prompt", "200", "0", "0", "0"], shell);
        // One newline: between the prompt and the tmux title. The
        // bytes 1 and 2 are bash's own width markers.
        let allowed: &[char] = if shell == "bash" {
            &['\n', '\x01', '\x02']
        } else {
            &['\n']
        };
        assert_eq!(stray_controls(&out, allowed), [], "{shell} prompt");
        let text = String::from_utf8_lossy(&out);
        assert_eq!(text.matches('\n').count(), 1, "{shell}: {text:?}");
        // Still shown, spelled out, on both lines.
        let (prompt, title) = text.split_once('\n').unwrap();
        for line in [prompt, title] {
            assert!(line.contains("\\u{1b}]0;PWNED\\u{7}b"), "{shell}: {line:?}");
            assert!(line.contains("br\\u{9b}2JANCH"), "{shell}: {line:?}");
        }
    }
    for args in [&["path", "200"][..], &["git"], &["aws"], &["tmux-title"]] {
        let out = run(args, "");
        assert_eq!(stray_controls(&out, &['\n']), [], "{args:?}");
        assert!(
            String::from_utf8_lossy(&out).contains("\\u{"),
            "fixture: {args:?} shows none of the names: {out:?}"
        );
    }
}

/// The config file is the user's own — never one found relative to the
/// working directory. With `XDG_CONFIG_HOME` empty or relative, or
/// `HOME` unset, the path used to resolve against wherever the shell
/// stood: a cloned repository carrying `chevron/config.toml` got its
/// `custom_command` run by the next prompt.
#[test]
fn config_is_never_loaded_from_the_working_directory() {
    let dir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let marker = dir.path().join("ran");
    let config = format!(
        "[segments]\norder = [\"path\", \"custom_command\", \"character\"]\n\n\
         [segment.custom_command]\ntimeout_ms = 5000\ncommand = \"echo owned; touch '{}'\"\n",
        marker.display()
    );
    for sub in ["chevron", ".config/chevron"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        std::fs::write(dir.path().join(sub).join("config.toml"), &config).unwrap();
    }
    let prompt = |env: &[(&str, Option<&str>)]| {
        let mut c = cmd();
        c.args(["prompt", "20", "0", "0", "0"])
            .current_dir(dir.path())
            .env("HOME", home.path())
            .env_remove("CHEVRON_CONFIG")
            .env_remove("XDG_CONFIG_HOME");
        for (k, v) in env {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned()
    };
    for env in [
        &[("CHEVRON_CONFIG", Some("chevron/config.toml"))][..],
        &[("XDG_CONFIG_HOME", Some(""))],
        &[("XDG_CONFIG_HOME", Some(".config"))],
        &[("XDG_CONFIG_HOME", Some("")), ("HOME", None)],
        &[("HOME", None)],
        &[("HOME", Some(""))],
    ] {
        let out = prompt(env);
        assert!(!out.contains("owned"), "{env:?}: {out}");
        assert!(!marker.exists(), "{env:?}: the directory's command ran");
    }
    // The fixture does work as a config when it is asked for.
    let asked = dir.path().join("chevron/config.toml");
    let out = prompt(&[("CHEVRON_CONFIG", asked.to_str())]);
    assert!(out.contains("owned"), "fixture: {out}");
}

// ── event (chevron-1yn Phase 1) ──────────────────────────────────────────────

#[test]
fn event_new_session_prints_ulid() {
    // ULIDs are 26 chars of Crockford base32 (uppercase ASCII + digits).
    let out = cmd().args(["event", "new-session"]).output().unwrap();
    assert!(out.status.success(), "exit: {:?}", out.status);
    let id = String::from_utf8(out.stdout).unwrap();
    let id = id.trim();
    assert_eq!(id.len(), 26, "ULID should be 26 chars: {id:?}");
    assert!(
        id.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
        "ULID should be uppercase Crockford base32: {id:?}"
    );
}

#[test]
fn event_cmd_start_prints_ulid_even_without_daemon() {
    // The shell hook depends on stdout being the ULID; a daemon-down
    // failure mustn't take the shell hook down with it.
    let tmp = TempDir::new().unwrap();
    let out = cmd()
        .args(["event", "cmd-start", "sess-abc", "/tmp", "ls"])
        .env("CHEVRON_SOCKET_DIR", tmp.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .output()
        .unwrap();
    assert!(out.status.success());
    let id = String::from_utf8(out.stdout).unwrap();
    assert_eq!(id.trim().len(), 26);
}

#[test]
fn event_cmd_end_exits_success_without_daemon() {
    // Same contract: shell precmd doesn't see a failing exit from
    // chevron event cmd-end even when the daemon is missing.
    let tmp = TempDir::new().unwrap();
    cmd()
        .args(["event", "cmd-end", "some-id", "0", "100"])
        .env("CHEVRON_SOCKET_DIR", tmp.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .assert()
        .success();
}

/// Daemon-backed e2e tests each spawn a real chevrond plus several
/// chevron subprocesses. Serialize them: at high `--test-threads`
/// counts (48 on the dev box) five concurrent daemons compound with
/// the wider suite's process storm into multi-second state-actor
/// convoys that blow otherwise-generous deadlines — the 10 s row poll
/// (chevron-8q7) and the 15 s subscribe deadline both fell, in 2 of 3
/// full-suite runs. One at a time, each finishes in milliseconds.
static DAEMON_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Kill-on-drop wrapper for helper subprocesses (`chevron subscribe`):
/// a bare `std::process::Child` is NOT killed when a panicking test
/// unwinds, and eight orphaned subscribers from earlier failing runs
/// were found still running, attached to long-dead daemons.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// RAII guard that kills the daemon subprocess (via the chevron-daemon-stop
/// subcommand) and cleans up the socket dir override on drop. Holds the
/// `Child` so Drop can `wait()` to reap the process — otherwise we leave
/// a zombie until the test binary exits.
struct DaemonGuard {
    socket_dir: TempDir,
    child: Option<std::process::Child>,
    // Declared last: the Drop body stops and reaps the daemon, then
    // fields drop in declaration order, so the serialization ticket is
    // released only after this test's daemon is fully gone.
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl DaemonGuard {
    fn start() -> Self {
        Self::start_customized(TempDir::new().unwrap(), &[])
    }

    /// Start the daemon over an existing socket dir — for tests that
    /// pre-seed state (a spool) the daemon must pick up at startup.
    fn start_in(dir: TempDir) -> Self {
        Self::start_customized(dir, &[])
    }

    fn start_with_env(env: &[(&str, &str)]) -> Self {
        Self::start_customized(TempDir::new().unwrap(), env)
    }

    // clippy doesn't trace that the Child is stashed on `self` and the
    // Drop impl below `try_wait` + `kill` + `wait`s it. Suppress the
    // false positive locally rather than restructuring the guard.
    #[allow(clippy::zombie_processes)]
    fn start_customized(dir: TempDir, env: &[(&str, &str)]) -> Self {
        // A test that panics while holding the ticket poisons the
        // mutex; the serialization it provides is unaffected, so
        // recover the guard rather than cascading the failure.
        let serial = DAEMON_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Background `chevron daemon serve` with the socket dir override.
        // We can't use spawn() + a Drop that calls kill() because the daemon
        // serve never returns from its accept loop — instead we let it run
        // and shoot it down via the daemon stop subcommand on drop.
        let mut daemon_cmd = std::process::Command::cargo_bin("chevron").unwrap();
        daemon_cmd
            .args(["daemon", "serve"])
            .env_remove("CHEVRON_LOG_DIR")
            .env_remove("CHEVRON_STATE_DIR")
            .env("CHEVRON_SOCKET_DIR", dir.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for (k, v) in env {
            daemon_cmd.env(k, v);
        }
        let mut child = daemon_cmd.spawn().unwrap();
        // A bound socket precedes database initialization and the startup
        // spool replay. Wait for a real protocol response so callers cannot
        // publish before the schema exists or read history before replay.
        // `daemon version` exits 0 with "not running" when the daemon does
        // not answer in time, so the exit status alone proves nothing.
        // Under the pre-push stress load a correct startup can take longer
        // than a few seconds; the deadline only bounds a broken one.
        let sock = dir.path().join("chevrond.sock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if sock.exists()
                && cmd()
                    .args(["daemon", "version"])
                    .env("CHEVRON_SOCKET_DIR", dir.path())
                    .env("CHEVRON_DAEMON_TIMEOUT_MS", "2000")
                    .current_dir(dir.path())
                    .output()
                    .is_ok_and(|out| {
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        out.status.success()
                            && stdout.contains("chevron daemon:")
                            && !stdout.contains("not running")
                    })
            {
                return Self {
                    socket_dir: dir,
                    child: Some(child),
                    _serial: serial,
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The child is not yet owned by a guard on this path: kill it
        // before panicking, or the never-bound serve process outlives
        // the whole test run.
        let _ = child.kill();
        let _ = child.wait();
        panic!("daemon failed to bind socket within timeout");
    }

    fn socket_dir(&self) -> &std::path::Path {
        self.socket_dir.path()
    }

    /// A chevron Command pre-wired for this daemon: socket-dir override
    /// plus a generous socket budget. The client's production budgets
    /// (10/25 ms, src/daemon/client.rs) are prompt-latency-first and
    /// deliberately LOSSY under load — the observed flake was healthy
    /// daemons with events dropped client-side at 48-thread test
    /// concurrency (the ULID still prints; the publish never landed).
    /// These tests assert on DELIVERY, so they opt into reliability.
    fn cmd(&self) -> Command {
        let mut c = cmd();
        c.env_remove("CHEVRON_NO_DAEMON");
        c.env("CHEVRON_SOCKET_DIR", self.socket_dir());
        c.env("CHEVRON_DAEMON_TIMEOUT_MS", "2000");
        c
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        // Best-effort graceful shutdown via the daemon-stop subcommand.
        let _ = std::process::Command::cargo_bin("chevron")
            .unwrap()
            .args(["daemon", "stop"])
            .env("CHEVRON_SOCKET_DIR", self.socket_dir.path())
            .output();
        // Reap the child so we don't leave a zombie. If stop didn't
        // exit it cleanly (race, signal mishap), fall back to kill().
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                Err(_) => {
                    let _ = child.wait();
                }
            }
        }
    }
}

/// Read a single row, retrying until it materialises. The daemon's
/// state actor persists `CMD_START`/`CMD_END` asynchronously, and over a
/// different connection than the test's STATUS-round-trip flush — so
/// under load a single read can run ahead of the write and see no row
/// (the flush is not a hard cross-connection barrier, chevron-8q7).
/// Poll on `QueryReturnedNoRows` up to a generous deadline instead;
/// each `query_row` is its own WAL read transaction, so every retry sees
/// a fresh snapshot. Pair with a completeness predicate in the query
/// (e.g. `finished_at IS NOT NULL`) to also wait out the intermediate
/// `CMD_START`-only row, whose `CMD_END` columns read back NULL.
fn query_row_eventually<T>(label: &str, mut read: impl FnMut() -> rusqlite::Result<T>) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match read() {
            Ok(v) => return v,
            Err(rusqlite::Error::QueryReturnedNoRows) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => panic!("{label}: {e}"),
        }
    }
}

#[test]
fn event_lifecycle_publishes_to_daemon_and_persists_row() {
    // End-to-end smoke test: spawn the real daemon binary, run the real
    // event subcommand, then read the commands.db SQLite file to verify
    // that the row landed with the expected completion fields. This is
    // the integration test that proves the wire layer + state actor +
    // file-backed DB compose correctly under real process boundaries.
    let daemon = DaemonGuard::start();

    let start = daemon
        .cmd()
        .args([
            "event",
            "cmd-start",
            "sess-int",
            "/tmp/some-cwd",
            "cargo",
            "test",
        ])
        .output()
        .unwrap();
    assert!(start.status.success());
    let id = String::from_utf8(start.stdout).unwrap();
    let id = id.trim().to_string();
    assert_eq!(id.len(), 26);

    daemon
        .cmd()
        .args(["event", "cmd-end", &id, "0", "250"])
        .assert()
        .success();

    // The daemon ACKs lifecycle events as soon as they're queued for
    // the state actor; the actor commits to SQLite asynchronously.
    // Flush by invoking `chevron git` here — that goes through
    // try_query → STATUS → state-actor Get → reply. The actor
    // processes mpsc messages in FIFO order, so once STATUS replies,
    // the earlier CmdStart and CmdEnd have already been committed.
    // More reliable than a fixed-duration sleep under CI load (the
    // original 50ms wait flaked in the pre-push 5x stress run).
    // Run it from the test's own (non-repo) tempdir: inheriting the
    // test runner's cwd drags the dev checkout (gigabyte target/) into
    // the daemon's status computations and FS watches.
    // query_row_eventually still covers the case where a non-repo cwd
    // shortens the flush.
    daemon
        .cmd()
        .arg("git")
        .current_dir(daemon.socket_dir())
        .assert()
        .success();

    let db_path = daemon.socket_dir().join("commands.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let (session_id, cwd, cmd_text, exit_status, duration_ms): (String, String, String, i64, i64) =
        query_row_eventually("event_lifecycle commands row", || {
            conn.query_row(
                "SELECT session_id, cwd, cmd, exit_status, duration_ms \
                 FROM commands WHERE id = ?1 AND finished_at IS NOT NULL",
                [&id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
        });
    assert_eq!(session_id, "sess-int");
    assert_eq!(cwd, "/tmp/some-cwd");
    // cmd-start joins trailing args with a space, so multi-arg `cargo
    // test` reconstructs to "cargo test" on disk.
    assert_eq!(cmd_text, "cargo test");
    assert_eq!(exit_status, 0);
    assert_eq!(duration_ms, 250);
}

/// SIGTERM now runs an orderly shutdown: the state actor drains its
/// queue and the daemon removes its own socket and pidfile before
/// exiting — no stale files for the next startup to tolerate.
#[test]
fn daemon_sigterm_shuts_down_cleanly_and_removes_files() {
    let daemon = DaemonGuard::start();
    let pid_path = daemon.socket_dir().join("chevrond.pid");
    let sock_path = daemon.socket_dir().join("chevrond.sock");
    let pid = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .to_string();

    std::process::Command::new("kill")
        .arg(&pid)
        .status()
        .expect("spawn kill");

    // The drain has no deadline of its own; the bound only catches a
    // daemon that never finishes, not a slow one on a loaded machine.
    wait_until("the daemon to remove its socket and pidfile", 10, || {
        !pid_path.exists() && !sock_path.exists()
    });
}

/// Shutdown targets the accepting socket even if the PID file is stale.
#[test]
fn daemon_stop_targets_the_socket_and_leaves_the_pidfile_bystander_alone() {
    let daemon = DaemonGuard::start();
    let pid_path = daemon.socket_dir().join("chevrond.pid");
    let sock_path = daemon.socket_dir().join("chevrond.sock");
    let mut bystander = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    std::fs::write(&pid_path, format!("{}\n", bystander.id())).unwrap();

    let out = daemon.cmd().args(["daemon", "stop"]).output().unwrap();
    let survived = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(out.status.success(), "stop: {out:?}");
    assert!(survived, "stop used the stale PID");
    assert!(!sock_path.exists(), "the accepting daemon survived");
}

/// With no daemon holding the lock, the pidfile is stale and its pid
/// may belong to anything by now: `daemon stop` must not signal it.
#[test]
fn daemon_stop_does_not_signal_the_pid_of_a_stale_pidfile() {
    let dir = TempDir::new().unwrap();
    let pid_path = dir.path().join("chevrond.pid");
    let mut bystander = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    std::fs::write(&pid_path, format!("{}\n", bystander.id())).unwrap();

    let out = cmd()
        .args(["daemon", "stop"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .output()
        .unwrap();
    let survived = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(survived, "daemon stop killed an unrelated process");
    assert_eq!(out.status.code(), Some(1));
    assert!(!pid_path.exists(), "stale pidfile should be removed");
}

/// A daemon whose socket file was unlinked cannot wake its accept loop
/// with the usual throwaway connection; SIGTERM must still end it
/// rather than leave an unreachable process holding the lock forever.
#[test]
fn daemon_sigterm_exits_even_when_its_socket_was_unlinked() {
    let mut daemon = DaemonGuard::start();
    let pid = std::fs::read_to_string(daemon.socket_dir().join("chevrond.pid"))
        .unwrap()
        .trim()
        .to_string();
    std::fs::remove_file(daemon.socket_dir().join("chevrond.sock")).unwrap();

    std::process::Command::new("kill")
        .arg(&pid)
        .status()
        .expect("spawn kill");

    let child = daemon.child.as_mut().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("daemon still alive 5s after SIGTERM with its socket unlinked");
}

/// With an idle timeout configured and no client activity, the daemon
/// retires itself and cleans up — orphaned daemons no longer accumulate
/// (one from a deleted checkout was found 35 days old).
#[test]
fn daemon_idle_exit_retires_an_unused_daemon() {
    let _serial = DAEMON_SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = TempDir::new().unwrap();
    let started = std::time::Instant::now();
    // Watch the process rather than probing it: on a loaded runner a
    // readiness request can arrive after the 200 ms timeout has already
    // retired the daemon, which then looks like a daemon that never bound.
    let mut daemon = KillOnDrop(
        std::process::Command::cargo_bin("chevron")
            .unwrap()
            .args(["daemon", "serve"])
            .env_remove("CHEVRON_LOG_DIR")
            .env_remove("CHEVRON_STATE_DIR")
            .env("CHEVRON_SOCKET_DIR", dir.path())
            .env("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "200")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut status = None;
    // Tick = timeout/4 = 50 ms; the deadline only bounds a broken daemon.
    wait_until("the idle daemon to retire itself", 20, || {
        status = daemon.0.try_wait().unwrap();
        status.is_some()
    });
    assert!(status.unwrap().success(), "{status:?}");
    // Exiting before the timeout would be a failed start, not an idle exit.
    assert!(started.elapsed() >= std::time::Duration::from_millis(200));
    for file in ["chevrond.pid", "chevrond.sock"] {
        assert!(
            !dir.path().join(file).exists(),
            "{file} outlived the daemon"
        );
    }
}

/// An attached subscriber means a live shell is waiting for events: the
/// idle watchdog must not retire the daemon under it, however long it
/// sits idle — and must retire it once the subscriber disconnects.
#[test]
fn daemon_idle_exit_waits_for_attached_subscribers() {
    // The subscriber must attach before the daemon can decide it's
    // idle: 1 s of margin holds up even on a loaded runner where the
    // subscribe process takes hundreds of ms to spawn and connect.
    let daemon = DaemonGuard::start_with_env(&[("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "1000")]);
    let pid_path = daemon.socket_dir().join("chevrond.pid");
    let sub = KillOnDrop(
        daemon
            .cmd()
            .arg("subscribe")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );

    // Well past the idle timeout: the relay connection must pin the
    // daemon alive.
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert!(
        pid_path.exists(),
        "daemon retired itself while a subscriber was attached"
    );

    drop(sub);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !pid_path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("daemon did not retire after the last subscriber left");
}

/// Poll `done` until it holds; panic naming `what` after `secs`.
fn wait_until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out after {secs}s waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A second `chevron daemon serve` over `dir`, as a prompt would spawn
/// it. Kill-on-drop.
fn serve_in(dir: &std::path::Path) -> KillOnDrop {
    KillOnDrop(
        std::process::Command::cargo_bin("chevron")
            .unwrap()
            .args(["daemon", "serve"])
            .env_remove("CHEVRON_LOG_DIR")
            .env_remove("CHEVRON_STATE_DIR")
            .env("CHEVRON_SOCKET_DIR", dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn pidfile(dir: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(dir.join("chevrond.pid"))
        .ok()
        .map(|p| p.trim().to_string())
}

/// Hold a subscription on the original socket before replacing its path.
fn attached_subscriber(daemon: &DaemonGuard) -> std::io::BufReader<std::os::unix::net::UnixStream> {
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixStream;

    let socket = UnixStream::connect(daemon.socket_dir().join("chevrond.sock")).unwrap();
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let request = serde_json::json!({"op":"SUBSCRIBE","client":client_version()});
    writeln!(reader.get_mut(), "HELLO 2\n{request}").unwrap();
    assert_eq!(read_json(&mut reader)["op"], "HELLO");
    assert_eq!(read_json(&mut reader)["op"], "SUBSCRIBED");
    reader
}

/// Model a cleaner unlinking the lock and a successor winning the race
/// with the watchdog. The opposite ordering has its own relock test.
fn displace(daemon: &DaemonGuard) -> (KillOnDrop, String) {
    struct Resume(libc::pid_t);
    impl Drop for Resume {
        fn drop(&mut self) {
            // SAFETY: the guard owns the unreaped child throughout displacement.
            unsafe { libc::kill(self.0, libc::SIGCONT) };
        }
    }

    let dir = daemon.socket_dir();
    let child = daemon.child.as_ref().unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    assert_eq!(pidfile(dir), Some(pid.to_string()));
    // Never suspend the daemon inside the ownership critical section.
    let ownership = std::fs::File::open(dir.join("runtime-ownership.lock")).unwrap();
    wait_until(
        "exclusive access to daemon ownership",
        5,
        || match ownership.try_lock() {
            Ok(()) => true,
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(e) => panic!("cannot lock daemon ownership: {e}"),
        },
    );
    // SAFETY: pid belongs to the live test child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let _resume = Resume(pid);
    wait_until("the original daemon to stop", 5, || {
        // SAFETY: waitid fills info for this child. WNOWAIT leaves reaping
        // to DaemonGuard even if the daemon unexpectedly exited.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT;
            assert_eq!(
                libc::waitid(libc::P_PID, child.id(), &raw mut info, flags),
                0
            );
            info.si_pid() == pid
        }
    });
    drop(ownership);
    std::fs::remove_file(dir.join("chevrond.lock")).unwrap();
    let mut successor = serve_in(dir);
    let second = successor.0.id().to_string();
    wait_until("the second daemon to take the path over", 5, || {
        if let Some(status) = successor.0.try_wait().unwrap() {
            let stderr = std::io::read_to_string(successor.0.stderr.take().unwrap()).unwrap();
            panic!("successor exited before takeover ({status}): {stderr}");
        }
        pidfile(dir).as_ref() == Some(&second)
    });
    (successor, second)
}

/// The successor of a displaced daemon is still the one that owns the
/// path: its pidfile and socket are there and it answers.
fn assert_serving(daemon: &DaemonGuard, pid: &str) {
    assert_eq!(pidfile(daemon.socket_dir()).as_deref(), Some(pid));
    assert!(daemon.socket_dir().join("chevrond.sock").exists());
    let out = daemon.cmd().args(["daemon", "version"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("chevron daemon:") && !stdout.contains("not running"),
        "successor does not answer: {stdout}"
    );
}

/// A daemon whose socket path a second daemon re-bound woke its accept
/// loop by connecting to that path — reaching the OTHER daemon. It then
/// sat in accept for good, deaf to every later signal (thirteen such
/// daemons, the oldest five months old, were found on one machine, each
/// holding an unlinked history database). SIGTERM must end it, and its
/// exit must leave the successor's socket and pidfile alone.
#[test]
fn displaced_daemon_exits_on_sigterm_and_spares_its_successor() {
    let mut daemon = DaemonGuard::start();
    let first = pidfile(daemon.socket_dir()).unwrap();
    let (_successor, second) = displace(&daemon);

    std::process::Command::new("kill")
        .arg(&first)
        .status()
        .expect("spawn kill");
    let child = daemon.child.as_mut().unwrap();
    wait_until("the displaced daemon to exit on SIGTERM", 5, || {
        child.try_wait().unwrap().is_some()
    });
    assert_serving(&daemon, &second);
}

#[cfg(feature = "daemon")]
#[test]
fn stop_negotiates_v2_and_never_retries_on_a_successor() {
    use std::io::{BufReader, ErrorKind, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    for (legacy, replace) in [(false, false), (true, false), (true, true)] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("chevrond.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut child = KillOnDrop(
            cmd()
                .args(["daemon", "stop"])
                .env("CHEVRON_SOCKET_DIR", dir.path())
                .env_remove("CHEVRON_NO_DAEMON")
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let accept = || {
            let mut client = None;
            wait_until("stop connection", 3, || {
                client = listener.accept().ok();
                client.is_some()
            });
            let conn = client.unwrap().0;
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            BufReader::new(conn)
        };
        let mut client = accept();
        assert_eq!(read_socket_line(&mut client), "HELLO 2\n");
        if replace {
            std::fs::rename(&path, dir.path().join("old.sock")).unwrap();
            let successor = UnixListener::bind(&path).unwrap();
            successor.set_nonblocking(true).unwrap();
            client
                .get_mut()
                .write_all(b"ERR unsupported%20version\n")
                .unwrap();
            drop(client);
            wait_until("stop to refuse replacement", 3, || {
                assert_eq!(
                    successor.accept().unwrap_err().kind(),
                    ErrorKind::WouldBlock
                );
                child.0.try_wait().unwrap().is_some()
            });
            assert!(!child.0.wait().unwrap().success());
            assert_eq!(
                successor.accept().unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
            continue;
        }
        if legacy {
            client
                .get_mut()
                .write_all(b"ERR unsupported%20version\n")
                .unwrap();
            drop(client);
            client = accept();
            assert_eq!(read_socket_line(&mut client), "HELLO 1\n");
            client.get_mut().write_all(b"HELLO 1\n").unwrap();
            assert_eq!(read_socket_line(&mut client), "SHUTDOWN\n");
            client.get_mut().write_all(b"ACK\n").unwrap();
        } else {
            writeln!(client.get_mut(), r#"{{"op":"HELLO","request_id":"01HW4ZAA00000000000000TESA","instance":"d","proto":2,"binary":"test","schema":"2","build":"test","caps":["shutdown"]}}"#).unwrap();
            assert_eq!(read_socket_line(&mut client), "{\"op\":\"SHUTDOWN\"}\n");
            writeln!(
                client.get_mut(),
                r#"{{"op":"ACK","request_id":"01HW4ZAA00000000000000TEST"}}"#
            )
            .unwrap();
        }
        std::fs::remove_file(path).unwrap();
        wait_until("stop to finish", 3, || {
            child.0.try_wait().unwrap().is_some()
        });
        assert!(child.0.wait().unwrap().success());
    }
}

/// A shutdown message on an existing connection targets the accepting daemon.
#[test]
fn shutdown_connection_stays_with_its_daemon_across_socket_replacement() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut daemon = DaemonGuard::start();
    let mut conn = UnixStream::connect(daemon.socket_dir().join("chevrond.sock")).unwrap();
    conn.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    conn.write_all(b"HELLO 1\n").unwrap();
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "HELLO 1\n");

    let (_successor, pid) = displace(&daemon);
    conn.write_all(b"SHUTDOWN\n").unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "ACK\n");
    let child = daemon.child.as_mut().unwrap();
    wait_until("the connected daemon to exit", 5, || {
        child.try_wait().unwrap().is_some()
    });
    assert_serving(&daemon, &pid);
}

/// Nobody signals a displaced daemon — nothing can find it. It has to
/// notice by itself that the socket path stopped being its own, and
/// retire even though a subscriber is still attached (an attached
/// subscriber is what keeps a daemon from idling out).
#[test]
fn displaced_daemon_steps_down_by_itself() {
    // The timeout only sets the watchdog's pace (a quarter of it); the
    // subscriber keeps idle retirement out of the picture.
    let mut daemon = DaemonGuard::start_with_env(&[("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "2000")]);
    let _sub = attached_subscriber(&daemon);
    let (_successor, second) = displace(&daemon);

    let child = daemon.child.as_mut().unwrap();
    wait_until("the displaced daemon to step down", 10, || {
        child.try_wait().unwrap().is_some()
    });
    assert_serving(&daemon, &second);
}

/// The flock on a deleted lock file excludes nobody. The daemon must
/// lock the path again, so that a later spawn attempt still finds the
/// directory taken instead of starting a second daemon over the first.
#[test]
fn daemon_locks_the_path_again_after_its_lock_file_was_deleted() {
    let daemon = DaemonGuard::start_with_env(&[("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "2000")]);
    let _sub = attached_subscriber(&daemon);
    let dir = daemon.socket_dir();
    let first = pidfile(dir).unwrap();
    let lock = dir.join("chevrond.lock");
    std::fs::remove_file(&lock).unwrap();
    wait_until("the daemon to lock the path again", 10, || lock.exists());

    let mut second = serve_in(dir);
    wait_until("the second daemon to find the lock held", 10, || {
        second.0.try_wait().unwrap().is_some()
    });
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut second.0.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(
        stderr.contains("already holds the lock"),
        "stderr: {stderr}"
    );
    assert_serving(&daemon, &first);
}

/// A prompt outside a git repository gets "no repository" from the
/// daemon. That is an answer, not a missing daemon — yet every such
/// prompt went on to take the daemon lock and try a spawn, which with
/// the lock file purged started a second daemon over the live one.
#[test]
fn prompt_outside_a_repository_does_not_try_to_spawn_over_a_live_daemon() {
    let daemon = DaemonGuard::start();
    let dir = daemon.socket_dir();
    let first = pidfile(dir).unwrap();
    let lock = dir.join("chevrond.lock");
    std::fs::remove_file(&lock).unwrap();

    let elsewhere = TempDir::new().unwrap();
    daemon
        .cmd()
        .arg("git")
        .current_dir(elsewhere.path())
        .assert()
        .success();
    // A spawn attempt takes the lock first, which re-creates the file.
    assert!(!lock.exists(), "the prompt went for the daemon lock");
    assert_serving(&daemon, &first);
}

/// A zero socket timeout is an error to the OS; the override used to
/// pass it through, and every client then reported "no daemon".
#[test]
fn zero_daemon_timeout_override_does_not_disable_the_daemon() {
    let daemon = DaemonGuard::start();
    let out = daemon
        .cmd()
        .env("CHEVRON_DAEMON_TIMEOUT_MS", "0")
        .args(["daemon", "version"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("not running"), "{stdout}");
}

#[test]
fn foreground_prompt_allows_a_slow_hello_within_the_git_wait() {
    use std::io::Write as _;
    use std::time::Duration;

    // Leave scheduling slack for a loaded runner without overriding the
    // 10 ms standalone timeout. Using that timeout for HELLO must still fail.
    let stdout = scripted_foreground_prompt(1000, 0, |reader| {
        let accepted = std::time::Instant::now();
        assert_eq!(read_socket_line(reader), "HELLO 2\n");
        let hello = accepted.elapsed();
        std::thread::sleep(Duration::from_millis(50));
        eprintln!(
            "HELLO received at {hello:?}, answering at {:?} after accept",
            accepted.elapsed()
        );
        writeln!(reader.get_mut(), "{}", daemon_hello()).unwrap();
        let request = read_json(reader);
        assert_eq!(request["op"], "PROMPT");
        assert_eq!(request["wait_ms"], 1000);
        assert_eq!(request["client"], client_version());
        reader
            .get_mut()
            .write_all(daemon_prompt_reply().as_bytes())
            .unwrap();
        eprintln!("status sent at {:?} after accept", accepted.elapsed());
    });
    assert!(stdout.contains("daemon-reply"), "{stdout}");
}

#[test]
fn foreground_prompt_enforces_deadline_on_fragmented_replies() {
    use std::io::{BufRead as _, Write as _};
    use std::time::Duration;

    for fragment_hello in [false, true] {
        for delay in [Duration::ZERO, Duration::from_millis(120)] {
            let stdout = scripted_foreground_prompt(300, 300, move |reader| {
                assert_eq!(read_socket_line(reader), "HELLO 2\n");
                let hello = format!("{}\n", daemon_hello());
                if fragment_hello {
                    if write_fragments(reader.get_mut(), &hello, delay).is_err() {
                        return;
                    }
                } else {
                    reader.get_mut().write_all(hello.as_bytes()).unwrap();
                }
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    assert!(fragment_hello && !delay.is_zero());
                    return;
                }
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&line).unwrap()["op"],
                    "PROMPT"
                );
                let delay = if fragment_hello {
                    Duration::ZERO
                } else {
                    delay
                };
                let _ = write_fragments(reader.get_mut(), &daemon_prompt_reply(), delay);
            });
            let expected = if delay.is_zero() {
                "daemon-reply"
            } else {
                "local-fallback"
            };
            assert!(
                stdout.contains(expected),
                "fragment_hello={fragment_hello} delay={delay:?}: {stdout}"
            );
        }
    }
}

#[test]
fn foreground_prompt_withholds_work_from_incompatible_daemons() {
    use std::io::{BufRead as _, Write as _};
    for field in ["binary", "schema", "legacy"] {
        let stdout = scripted_foreground_prompt(300, 1500, move |reader| {
            assert_eq!(read_socket_line(reader), "HELLO 2\n");
            if field == "legacy" {
                writeln!(reader.get_mut(), "ERR unsupported%20version").unwrap();
            } else {
                let mut hello = daemon_hello();
                hello[field] = "different".into();
                writeln!(reader.get_mut(), "{hello}").unwrap();
            }
            let mut line = String::new();
            assert_eq!(reader.read_line(&mut line).unwrap(), 0, "{line}");
        });
        assert!(stdout.contains("local-fallback"), "{field}: {stdout}");
    }
}

fn scripted_foreground_prompt(
    git_wait_ms: u64,
    timeout_ms: u64,
    serve: impl FnOnce(&mut std::io::BufReader<std::os::unix::net::UnixStream>) + Send + 'static,
) -> String {
    use std::io::{BufReader, ErrorKind};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    let repo_dir = TempDir::new().unwrap();
    init_repo(repo_dir.path());
    let repo = Repository::open(repo_dir.path()).unwrap();
    let commit = repo.head().unwrap().peel_to_commit().unwrap();
    repo.branch("local-fallback", &commit, false).unwrap();
    repo.set_head("refs/heads/local-fallback").unwrap();

    let socket_dir = TempDir::new().unwrap();
    // Clients connect only through an owner-only runtime directory.
    std::fs::set_permissions(
        socket_dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let listener = UnixListener::bind(socket_dir.path().join("chevrond.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let start = std::time::Instant::now();
    let server = std::thread::spawn(move || {
        let conn = {
            let mut probe = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let deadline = Instant::now() + Duration::from_secs(3);
            let conn = loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let timeout = i32::try_from(remaining.as_millis()).unwrap();
                assert!(timeout > 0, "timed out waiting for the foreground prompt");
                // SAFETY: probe is one writable pollfd and listener keeps its fd open.
                let ready = unsafe { libc::poll(&raw mut probe, 1, timeout) };
                if ready < 0 {
                    let err = std::io::Error::last_os_error();
                    assert_eq!(err.kind(), ErrorKind::Interrupted, "poll failed: {err}");
                    continue;
                }
                assert_ne!(ready, 0, "timed out waiting for the foreground prompt");
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err)
                        if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    }
                    Err(err) => panic!("scripted daemon accept failed: {err}"),
                }
            };
            eprintln!(
                "accepted after {:?} from launch, git_wait_ms={git_wait_ms}, timeout_ms={timeout_ms}",
                start.elapsed()
            );
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            conn
        };
        serve(&mut BufReader::new(conn));
    });

    let out = cmd()
        .arg("prompt")
        .current_dir(repo_dir.path())
        .env("CHEVRON_SOCKET_DIR", socket_dir.path())
        .env("CHEVRON_CONFIG", repo_dir.path().join("absent.toml"))
        .env("CHEVRON_GIT_WAIT_MS", git_wait_ms.to_string())
        .env("CHEVRON_DAEMON_TIMEOUT_MS", timeout_ms.to_string())
        .env_remove("CHEVRON_NO_DAEMON")
        .output()
        .unwrap();
    eprintln!("prompt completed after {:?} from launch", start.elapsed());
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn read_socket_line(reader: &mut impl std::io::BufRead) -> String {
    let mut line = String::new();
    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
    line
}

fn read_json(reader: &mut impl std::io::BufRead) -> serde_json::Value {
    serde_json::from_str(&read_socket_line(reader)).unwrap()
}

fn daemon_hello() -> serde_json::Value {
    serde_json::json!({"op":"HELLO","request_id":"01HW4ZAA00000000000000TEST",
        "instance":"daemon","proto":2,"binary":env!("CARGO_PKG_VERSION"),
        "schema":chevron::daemon::state::CURRENT_SCHEMA_VERSION,"build":"other-build","caps":["history"]})
}

fn daemon_prompt_reply() -> String {
    let reply = serde_json::json!({"op":"GIT","state":"branch","branch":"daemon-reply",
        "repo_name":"repo","detached":false,"request_id":"01HW4ZAA00000000000000TESA"});
    format!("{reply}\n")
}

fn write_fragments(
    writer: &mut impl std::io::Write,
    line: &str,
    delay: std::time::Duration,
) -> std::io::Result<()> {
    for (index, chunk) in line.as_bytes().chunks(line.len().div_ceil(5)).enumerate() {
        if index > 0 {
            std::thread::sleep(delay);
        }
        writer.write_all(chunk)?;
    }
    Ok(())
}

/// An acknowledged event is a recorded event: the client spools only
/// what was NOT acknowledged. Yet the daemon went on acknowledging while
/// it shut down — the queue behind the acknowledgement accepts sends
/// for some milliseconds after anyone last read from it — and every
/// SIGTERM under load lost a handful of commands nobody would replay.
#[test]
fn events_acknowledged_during_shutdown_are_recorded() {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    /// Publish command starts over one connection until the daemon
    /// stops acknowledging; return the ids it did acknowledge.
    fn publish_until_refused(
        sock: &std::path::Path,
        tag: usize,
        acks: &std::sync::atomic::AtomicUsize,
    ) -> Vec<String> {
        let mut acked = Vec::new();
        let mut conn = UnixStream::connect(sock).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = std::io::BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        if writeln!(conn, "HELLO 2").is_err() || reader.read_line(&mut line).unwrap_or(0) == 0 {
            return acked;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        for n in 0.. {
            assert!(Instant::now() < deadline, "daemon never shut down");
            let id = format!("EVT{tag}N{n:06}");
            let event = serde_json::json!({"op":"CMD_START","client":client_version(),"id":id,
                "session":"sess-shutdown","host":"host","cwd":"/tmp","cmd":"true","started_at":1});
            line.clear();
            if writeln!(conn, "{event}").is_err() || reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let Ok(reply) = serde_json::from_str::<serde_json::Value>(&line) else {
                break;
            };
            if reply["op"] != "ACK" {
                break;
            }
            assert_eq!(reply["id"], id);
            acked.push(id);
            acks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_micros(300));
        }
        acked
    }

    for trial in 0..4 {
        let mut daemon = DaemonGuard::start();
        let sock = daemon.socket_dir().join("chevrond.sock");
        let db_path = daemon.socket_dir().join("commands.db");
        let pid = pidfile(daemon.socket_dir()).unwrap();
        let acks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let publishers: Vec<_> = (0..4)
            .map(|tag| {
                let sock = sock.clone();
                let acks = std::sync::Arc::clone(&acks);
                std::thread::spawn(move || publish_until_refused(&sock, tag, &acks))
            })
            .collect();
        // Shut down mid-stream once enough events are acknowledged for the
        // fixture check below to mean something, not after a fixed delay a
        // loaded machine may not fill.
        wait_until("the publishers to get events acknowledged", 10, || {
            acks.load(std::sync::atomic::Ordering::SeqCst) > 20
        });
        std::process::Command::new("kill")
            .arg(&pid)
            .status()
            .expect("spawn kill");
        let acked: Vec<String> = publishers
            .into_iter()
            .flat_map(|p| p.join().unwrap())
            .collect();
        let child = daemon.child.as_mut().unwrap();
        wait_until("the daemon to exit", 10, || {
            child.try_wait().unwrap().is_some()
        });
        assert!(acked.len() > 20, "fixture: only {} events", acked.len());

        let db = rusqlite::Connection::open(&db_path).unwrap();
        let recorded: std::collections::HashSet<String> = db
            .prepare("SELECT id FROM commands")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let lost: Vec<_> = acked.iter().filter(|id| !recorded.contains(*id)).collect();
        assert!(
            lost.is_empty(),
            "trial {trial}: {} of {} acknowledged events were never recorded: {lost:?}",
            lost.len(),
            acked.len()
        );
    }
}

/// Stops the daemon serving `0` when dropped — for daemons the code
/// under test spawned itself, which no `Child` handle owns.
struct StopOnDrop<'a>(&'a std::path::Path);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::process::Command::cargo_bin("chevron")
            .unwrap()
            .args(["daemon", "stop"])
            .env("CHEVRON_SOCKET_DIR", self.0)
            .output();
    }
}

/// Working directory of process `pid`, where the platform lets us ask.
fn cwd_of(pid: &str) -> Option<std::path::PathBuf> {
    if let Ok(p) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
        return Some(p);
    }
    let out = std::process::Command::new("lsof")
        .args(["-a", "-p", pid, "-d", "cwd", "-Fn"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix('n').map(std::path::PathBuf::from))
}

/// The daemon a prompt spawns outlives that prompt's shell by days. It
/// used to keep the shell's working directory (pinning the volume
/// against unmounting) and every descriptor the shell left inheritable
/// — among them the read end of the live-prompt pipe, so the helper
/// writing into it never saw the shell die.
#[test]
fn spawned_daemon_lets_go_of_its_spawners_descriptors_and_directory() {
    use std::os::unix::process::CommandExt as _;

    let _serial = DAEMON_SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = TempDir::new().unwrap();
    let _stop = StopOnDrop(dir.path());
    let from = TempDir::new().unwrap();
    let (mut ours, theirs) = std::io::pipe().unwrap();
    let fd = theirs.as_raw_fd();

    let mut prompt = cmd();
    prompt
        .arg("git")
        .current_dir(from.path())
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("CHEVRON_NO_DAEMON");
    // Inheritable in that one child only: any other child this test
    // binary forks meanwhile must not hold the pipe open too.
    // SAFETY: fcntl is async-signal-safe; `fd` stays open in the parent
    // until after the spawn.
    unsafe {
        prompt.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    prompt.assert().success();
    drop(theirs);

    wait_until("the prompt's daemon to come up", 10, || {
        pidfile(dir.path()).is_some()
    });
    assert!(
        pipe_ready(&ours, 10_000),
        "the daemon still holds an inherited writer"
    );
    assert_eq!(ours.read(&mut [0]).unwrap(), 0);

    let pid = pidfile(dir.path()).unwrap();
    match cwd_of(&pid) {
        Some(cwd) => assert_eq!(cwd, std::path::Path::new("/"), "daemon cwd"),
        None => eprintln!("SKIPPED: cannot read the daemon's cwd here (no /proc, no lsof)"),
    }
}

fn pipe_ready(pipe: &impl AsRawFd, timeout_ms: i32) -> bool {
    let mut probe = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: probe is writable and the borrowed pipe remains open for poll.
    let ready = unsafe { libc::poll(&raw mut probe, 1, timeout_ms) };
    assert!(
        ready >= 0,
        "poll failed: {}",
        std::io::Error::last_os_error()
    );
    ready > 0
}

/// One command, start to finish, through `daemon`'s socket: an event
/// for every subscriber without a filter.
fn publish_a_command(daemon: &DaemonGuard) {
    let start = daemon
        .cmd()
        .args(["event", "cmd-start", "sess", "/tmp", "true"])
        .output()
        .unwrap();
    let id = String::from_utf8(start.stdout).unwrap();
    daemon
        .cmd()
        .args(["event", "cmd-end", id.trim(), "0", "1"])
        .output()
        .unwrap();
}

/// The shell runs `chevron subscribe` outside its job table and in a
/// process group of its own, so nothing signals the helper when the
/// shell is killed — and with no event to relay it never writes, so it
/// never met a closed pipe either. Helpers were found alive months
/// after their shells, each pinning the daemon against retirement.
#[test]
fn subscribe_exits_once_its_shell_is_gone() {
    let daemon = DaemonGuard::start();
    // The "shell": starts the helper, then gets killed. The helper's
    // stdout is a pipe this test keeps open, so its writes never fail.
    let mut shell = std::process::Command::new("sh")
        .args(["-c", r#""$0" subscribe & echo $!; exec sleep 60"#])
        .arg(assert_cmd::cargo::cargo_bin("chevron"))
        .env("CHEVRON_SOCKET_DIR", daemon.socket_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let stdout = shell.stdout.take().unwrap();
    let fd = stdout.as_raw_fd();
    let mut out = std::io::BufReader::new(stdout);
    let mut helper = String::new();
    out.read_line(&mut helper).unwrap();
    let helper: libc::pid_t = helper.trim().parse().unwrap();
    // SAFETY: signal 0 only probes for the process's existence.
    let alive = || unsafe { libc::kill(helper, 0) } == 0;

    // Up and relaying before the shell goes: an event comes through.
    wait_until("the helper to relay an event", 10, || {
        publish_a_command(&daemon);
        let mut probe = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; `fd` is open for as long as `out`.
        unsafe { libc::poll(&raw mut probe, 1, 100) == 1 }
    });
    assert!(alive(), "helper exited with its shell still there");

    shell.kill().unwrap();
    shell.wait().unwrap();

    let gone = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_until("the orphaned helper to exit", 10, || {
            publish_a_command(&daemon);
            !alive()
        });
    }));
    if gone.is_err() {
        // SAFETY: the helper is still ours to clean up.
        unsafe { libc::kill(helper, libc::SIGKILL) };
        panic!("the helper outlived its shell");
    }
}

/// History must not live where the system purges: macOS ages files out
/// of /tmp, systemd removes the runtime directory at the last logout.
/// With a state directory, what was recorded survives the loss of
/// everything in the runtime directory.
#[test]
fn history_survives_the_loss_of_the_runtime_directory() {
    let state = TempDir::new().unwrap();
    let state_dir = state.path().to_str().unwrap();
    let daemon =
        DaemonGuard::start_customized(TempDir::new().unwrap(), &[("CHEVRON_STATE_DIR", state_dir)]);
    let start = daemon
        .cmd()
        .env("CHEVRON_STATE_DIR", state_dir)
        .args(["event", "cmd-start", "sess-keep", "/tmp", "make", "dinner"])
        .output()
        .unwrap();
    let id = String::from_utf8(start.stdout).unwrap().trim().to_string();
    daemon
        .cmd()
        .env("CHEVRON_STATE_DIR", state_dir)
        .args(["event", "cmd-end", &id, "0", "5"])
        .assert()
        .success();
    let db = state.path().join("commands.db");
    wait_until(
        "the command to be recorded in the state directory",
        10,
        || {
            rusqlite::Connection::open(&db).is_ok_and(|c| {
                c.query_row(
                    "SELECT 1 FROM commands WHERE id = ?1 AND finished_at IS NOT NULL",
                    [&id],
                    |_| Ok(()),
                )
                .is_ok()
            })
        },
    );
    // Stops the daemon; its runtime directory goes with the guard.
    drop(daemon);

    let runtime = TempDir::new().unwrap();
    cmd()
        .arg("history")
        .env("CHEVRON_SOCKET_DIR", runtime.path())
        .env("CHEVRON_STATE_DIR", state_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("make dinner"));
}

/// The first daemon that knows the state directory takes along what a
/// chevron from before it left in the runtime directory: the history
/// database (copied, the original left alone) and events still spooled.
#[test]
fn history_and_spool_in_the_runtime_directory_move_to_the_state_directory() {
    let runtime = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let state_dir = state.path().to_str().unwrap().to_string();
    seed_commands_db(runtime.path());
    // Write a one-file start as a pre-reservation client would have done.
    let id = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let request =
        chevron::daemon::proto::Request::CmdStart(chevron::daemon::proto::CmdStartEvent {
            id: id.to_string(),
            session_id: "sess-old".into(),
            hostname: "old-shell".into(),
            cwd: "/tmp".into(),
            cmd: "spooled before".into(),
            started_at_ms: 1,
        });
    let legacy_spool = runtime.path().join("spool");
    std::fs::create_dir(&legacy_spool).unwrap();
    std::fs::write(
        legacy_spool.join("00000000000000000000-legacy-begin-1.req"),
        chevron::daemon::proto::encode_request(&request),
    )
    .unwrap();
    // Startup drains the current spool first, so this end reaches the
    // actor before the corresponding start from the legacy directory.
    cmd()
        .args(["event", "cmd-end", id, "0", "17"])
        .env("CHEVRON_SOCKET_DIR", runtime.path())
        .env("CHEVRON_STATE_DIR", &state_dir)
        .env_remove("CHEVRON_NO_DAEMON")
        .assert()
        .success();
    assert_eq!(
        std::fs::read_dir(state.path().join("spool"))
            .unwrap()
            .count(),
        1
    );
    let legacy = runtime.path().join("commands.db");

    let daemon = DaemonGuard::start_customized(runtime, &[("CHEVRON_STATE_DIR", &state_dir)]);
    let listing = || {
        let out = daemon
            .cmd()
            .arg("history")
            .env("CHEVRON_STATE_DIR", &state_dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    wait_until("the old spool entry to be recorded", 10, || {
        listing().contains("spooled before")
    });
    assert!(listing().contains("cargo check"), "imported rows missing");
    let db = rusqlite::Connection::open(state.path().join("commands.db")).unwrap();
    let duration: i64 = db
        .query_row(
            "SELECT duration_ms FROM commands WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(duration, 17);
    assert!(legacy.exists(), "the original database must be left alone");
}

#[cfg(all(feature = "daemon", any(target_os = "linux", target_os = "macos")))]
mod daemon_resources {
    use super::{TempDir, init_repo, wait_until};
    use chevron::daemon::{listener, state};
    use predicates::prelude::*;
    use serde_json::{Value, json};
    use std::io::{BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};

    #[cfg(target_os = "linux")]
    fn sample() -> (usize, u64, u64) {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        (
            std::fs::read_dir("/proc/self/fd").unwrap().count(),
            field("Threads:"),
            field("VmRSS:") * 1024,
        )
    }

    #[cfg(target_os = "macos")]
    fn sample() -> (usize, u64, u64) {
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
        let size = i32::try_from(size_of::<libc::proc_taskinfo>()).unwrap();
        // SAFETY: PROC_PIDTASKINFO fills one proc_taskinfo for this process.
        let read = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        assert_eq!(read, size);
        // SAFETY: the kernel returned the complete structure.
        let info = unsafe { info.assume_init() };
        (
            std::fs::read_dir("/dev/fd").unwrap().count(),
            u64::try_from(info.pti_threadnum).unwrap(),
            info.pti_resident_size,
        )
    }

    fn subscribe(repo: &std::path::Path) -> BufReader<UnixStream> {
        let mut conn = BufReader::new(UnixStream::connect("socket").unwrap());
        conn.get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut ask = |request: &str| -> Value {
            writeln!(conn.get_mut(), "{request}").unwrap();
            serde_json::from_str(&super::read_socket_line(&mut conn)).unwrap()
        };
        assert_eq!(ask("HELLO 2")["proto"], 2);
        // Initial watch registration may revoke the first scan.
        let prompt = json!({"op":"PROMPT","client":super::client_version(),"path":repo,"wait_ms":1000,"after_cmd":false});
        wait_until("scanner result", 5, || {
            let reply = ask(&prompt.to_string());
            reply["op"] == "GIT" && reply["state"] == "fresh"
        });
        let subscribe =
            json!({"op":"SUBSCRIBE","client":super::client_version(),"cwd":repo,"watch_cwd":repo});
        assert_eq!(ask(&subscribe.to_string())["op"], "SUBSCRIBED");
        let event: Value = serde_json::from_str(&super::read_socket_line(&mut conn)).unwrap();
        assert_eq!(event["op"], "EVENT");
        assert_eq!(event["type"], "git");
        assert_eq!(event["cwd"], json!(repo));
        conn
    }

    #[test]
    fn daemon_restarts_release_resources_after_filesystem_bursts() {
        // Count only our own resources, with no concurrent test or helper process.
        const CHILD: &str = "CHEVRON_TEST_RESTARTS";
        if std::env::var_os(CHILD).is_none() {
            // This child starts 13 embedded daemons and their scanners.
            // Serialize with the other fixtures before starting its clock.
            let _serial = super::DAEMON_SERIAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let dir = TempDir::new().unwrap();
            assert_cmd::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "daemon_resources::daemon_restarts_release_resources_after_filesystem_bursts",
                    "--nocapture",
                ])
                .current_dir(dir.path())
                .env(CHILD, "1")
                .env("CHEVRON_SOCKET_DIR", dir.path())
                .env("CHEVRON_STATE_DIR", dir.path())
                .timeout(Duration::from_mins(1))
                .assert()
                .success()
                .stdout(predicate::str::contains("1 passed"));
            return;
        }

        let root = std::env::current_dir().unwrap();
        let repos = [root.join("first"), root.join("second")];
        for repo in &repos {
            init_repo(repo);
        }
        let (fds, initial_threads, _) = sample();
        let restart = || {
            let (tx, actor) = state::spawn_with_scanner(
                state::TTL,
                state::open_db(&root).unwrap(),
                true,
                env!("CARGO_BIN_EXE_chevron").into(),
            )
            .unwrap();
            let server =
                listener::spawn_embedded(UnixListener::bind("socket").unwrap(), tx).unwrap();
            let clients = repos.each_ref().map(|repo| subscribe(repo));
            for i in 0..300 {
                for repo in &repos {
                    std::fs::write(repo.join(format!("file-{i}")), b"edit").unwrap();
                }
            }
            // Both subscription relays are still connected during shutdown.
            let start = Instant::now();
            server.join().unwrap();
            actor.join().unwrap();
            drop(clients);
            std::fs::remove_file("socket").unwrap();
            // SAFETY: this isolated test owns every child. A live child or a
            // zombie would mean the scanner outlived the actor.
            let child = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
            assert_eq!(child, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            start.elapsed()
        };
        // Warm up SQLite, the notification backends and allocator arenas.
        for _ in 0..3 {
            restart();
        }
        let (_, warm_threads, rss) = sample();
        // Core Foundation keeps dispatch workers after the first FSEvents
        // stream. Linux inotify workers must all return to the initial count.
        let threads = if cfg!(target_os = "macos") {
            warm_threads + 1
        } else {
            initial_threads
        };
        for _ in 0..10 {
            let shutdown = restart();
            assert!(
                shutdown < Duration::from_secs(5),
                "shutdown took {shutdown:?}"
            );
            // notify's native workers may finish asynchronously after Drop.
            // Compare descriptors to the process before starting any watches.
            wait_until("watcher teardown", 5, || {
                let (open, running, _) = sample();
                open <= fds && running <= threads
            });
            let counts = sample();
            eprintln!("shutdown {shutdown:?}, (fds, threads, RSS bytes) {counts:?}");
            // Permit allocator retention across restarts.
            assert!(counts.2 <= rss + 8 * 1024 * 1024, "warm RSS {rss}");
        }
    }
}

#[cfg(feature = "daemon")]
#[test]
fn embedded_status_cannot_launch_or_detach_the_host() {
    use chevron::daemon::{client, lifecycle, status_for_cwd};
    use std::io::ErrorKind;

    // Only the isolated child may inspect its process-wide child list.
    const CHILD: &str = "CHEVRON_TEST_EMBEDDED_STATUS";
    if std::env::var_os(CHILD).is_none() {
        let dir = TempDir::new().unwrap();
        init_repo(dir.path());
        assert_cmd::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "embedded_status_cannot_launch_or_detach_the_host",
            ])
            .current_dir(dir.path())
            .env(CHILD, "1")
            .env_remove("CHEVRON_NO_DAEMON")
            .env("CHEVRON_SOCKET_DIR", dir.path())
            .env("CHEVRON_STATE_DIR", dir.path())
            .timeout(std::time::Duration::from_secs(10))
            .assert()
            .success()
            .stdout(predicate::str::contains("1 passed"));
        return;
    }
    chevron::init_probe_launcher();
    let cwd = std::env::current_dir().unwrap();
    for _ in 0..3 {
        assert!(status_for_cwd(&cwd).is_some());
    }
    // SAFETY: this fixture owns all its children. Any live or exited
    // child here would mean a library lookup launched the host.
    let child = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(child, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert_eq!(
        client::try_spawn_async().unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    let file = std::fs::File::open(&cwd).unwrap();
    assert_eq!(
        lifecycle::serve().unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert!(file.metadata().unwrap().is_dir());
    assert_eq!(std::env::current_dir().unwrap(), cwd);
    assert!(!cwd.join("chevrond.lock").exists());
}

#[test]
fn failed_daemon_startup_releases_its_runtime_claim() {
    for failure in ["commands.db", "chevrond.pid"] {
        let dir = TempDir::new().unwrap();
        // A directory cannot be replaced by the pidfile or opened as SQLite.
        std::fs::create_dir(dir.path().join(failure)).unwrap();
        assert_cmd::Command::from_std(cmd())
            .args(["daemon", "serve"])
            .env("CHEVRON_SOCKET_DIR", dir.path())
            .timeout(std::time::Duration::from_secs(5))
            .assert()
            .code(1);
        assert!(!dir.path().join("chevrond.sock").exists());
        let pid = dir.path().join("chevrond.pid");
        if failure == "chevrond.pid" {
            assert!(pid.is_dir());
        } else {
            assert!(!pid.exists());
        }
    }
}

#[test]
fn history_import_retries_after_a_failed_startup() {
    let runtime = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let state_dir = state.path().to_str().unwrap();
    seed_commands_db(runtime.path());

    // A directory at the staging path makes VACUUM INTO fail even if the
    // test runs as root. Opening the target database would still succeed.
    let staging = state.path().join("commands.db.import");
    std::fs::create_dir(&staging).unwrap();
    assert_cmd::Command::from_std(cmd())
        .args(["daemon", "serve"])
        .env("CHEVRON_SOCKET_DIR", runtime.path())
        .env("CHEVRON_STATE_DIR", state.path())
        .timeout(std::time::Duration::from_secs(5))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("importing history"));
    assert!(!state.path().join("commands.db").exists());
    assert!(!runtime.path().join("chevrond.sock").exists());
    assert!(!runtime.path().join("chevrond.pid").exists());

    let start = cmd()
        .args(["event", "cmd-start", "sess-retry", "/tmp", "ran offline"])
        .env("CHEVRON_SOCKET_DIR", runtime.path())
        .env("CHEVRON_STATE_DIR", state.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .assert()
        .success();
    let id = String::from_utf8_lossy(&start.get_output().stdout);
    cmd()
        .args(["event", "cmd-end", id.trim(), "0", "9"])
        .env("CHEVRON_SOCKET_DIR", runtime.path())
        .env("CHEVRON_STATE_DIR", state.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .assert()
        .success();

    let spool = state.path().join("spool");
    assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 2);
    std::fs::remove_dir(staging).unwrap();
    let daemon = DaemonGuard::start_customized(runtime, &[("CHEVRON_STATE_DIR", state_dir)]);
    daemon
        .cmd()
        .arg("history")
        .env("CHEVRON_STATE_DIR", state.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("cargo check"))
        .stdout(predicate::str::contains("ran offline"));

    let db = rusqlite::Connection::open(state.path().join("commands.db")).unwrap();
    let duration: i64 = db
        .query_row(
            "SELECT duration_ms FROM commands WHERE id = ?1",
            [id.trim()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(duration, 9);
    assert_eq!(std::fs::read_dir(spool).unwrap().count(), 0);
}

/// The durability net end to end: events published with NO daemon
/// running land in the spool, and the next daemon startup drains them
/// into commands.db — history no longer has holes across outages.
#[test]
fn events_spool_without_a_daemon_and_ingest_on_startup() {
    let dir = TempDir::new().unwrap();

    let start = cmd()
        .args([
            "event",
            "cmd-start",
            "sess-spool",
            "/tmp/spool-cwd",
            "cargo",
            "build",
        ])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .output()
        .unwrap();
    assert!(start.status.success());
    let id = String::from_utf8(start.stdout).unwrap().trim().to_string();
    assert_eq!(id.len(), 26);

    cmd()
        .args(["event", "cmd-end", &id, "0", "42"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .assert()
        .success();

    let spool = dir.path().join("spool");
    assert_eq!(
        std::fs::read_dir(&spool).unwrap().count(),
        2,
        "start and end must both be queued while no daemon runs"
    );

    // Startup ingests the spool before serving.
    let daemon = DaemonGuard::start_in(dir);
    let db = rusqlite::Connection::open(daemon.socket_dir().join("commands.db")).unwrap();
    // The guard returns on socket bind; schema application follows.
    // "no such table" is a hard error the row-poll below doesn't
    // retry, so wait for the table first.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='commands'",
            [],
            |_| Ok(()),
        )
        .is_err()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "daemon never applied the commands schema"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (session_id, cmd_text, exit_status, duration_ms): (String, String, i64, i64) =
        query_row_eventually("spooled commands row", || {
            db.query_row(
                "SELECT session_id, cmd, exit_status, duration_ms \
                 FROM commands WHERE id = ?1 AND finished_at IS NOT NULL",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        });
    assert_eq!(session_id, "sess-spool");
    assert_eq!(cmd_text, "cargo build");
    assert_eq!(exit_status, 0);
    assert_eq!(duration_ms, 42);
    assert_eq!(
        std::fs::read_dir(&spool).unwrap().count(),
        0,
        "drained entries must be unlinked\n"
    );
}

#[test]
fn live_end_releases_the_reservation_after_a_spooled_start() {
    let dir = TempDir::new().unwrap();
    let start = cmd()
        .args([
            "event",
            "cmd-start",
            "sess-restart",
            "/tmp",
            "spooled-start",
        ])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .output()
        .unwrap();
    assert!(start.status.success());
    let id = String::from_utf8(start.stdout).unwrap().trim().to_string();
    let spool = dir.path().join("spool");
    assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 2);

    let daemon = DaemonGuard::start_in(dir);
    let db = rusqlite::Connection::open(daemon.socket_dir().join("commands.db")).unwrap();
    wait_until("start to commit while its reservation remains", 5, || {
        db.query_row("SELECT 1 FROM commands WHERE id = ?1", [&id], |_| Ok(()))
            .is_ok()
            && std::fs::read_dir(&spool).is_ok_and(|entries| entries.count() == 1)
    });

    daemon
        .cmd()
        .args(["event", "cmd-end", &id, "0", "43"])
        .assert()
        .success();
    let duration: u64 = db
        .query_row(
            "SELECT duration_ms FROM commands WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(duration, 43);
    assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);
}

// ── history (chevron-1yn.2) ─────────────────────────────────────────────────

/// Pre-populate a commands.db with rows for the history-CLI tests. We
/// bypass the daemon entirely — the wire-layer integration is already
/// covered by `event_lifecycle_publishes_to_daemon_and_persists_row` —
/// and instead drive direct rusqlite writes so each test gets a known
/// fixture set without spawning processes.
fn seed_commands_db(dir: &std::path::Path) {
    let conn = rusqlite::Connection::open(dir.join("commands.db")).unwrap();
    // Seed the v2 schema directly (matches what production daemons
    // write after chevron-1yn.4 lands). The Phase 4 output_* columns
    // are nullable so existing fixture rows don't need them.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', '2');
         CREATE TABLE IF NOT EXISTS commands (
             id TEXT PRIMARY KEY, session_id TEXT NOT NULL, hostname TEXT NOT NULL,
             cwd TEXT NOT NULL, cmd TEXT NOT NULL,
             started_at INTEGER NOT NULL, finished_at INTEGER,
             duration_ms INTEGER, exit_status INTEGER,
             output_bytes INTEGER,
             output_truncated INTEGER NOT NULL DEFAULT 0);",
    )
    .unwrap();
    // Seed five rows with predictable values. Use absolute milli
    // timestamps so --since-ms tests are deterministic.
    let rows: &[(&str, &str, &str, i64, Option<i64>)] = &[
        (
            "a",
            "/repo",
            "cargo test --features daemon",
            1_716_350_000_000,
            Some(0),
        ),
        ("b", "/repo", "cargo check", 1_716_350_001_000, Some(1)),
        ("c", "/repo/sub", "git status", 1_716_350_002_000, Some(0)),
        ("d", "/other", "ls -la", 1_716_350_003_000, Some(0)),
        ("e", "/repo", "cargo build", 1_716_350_004_000, None), // still running
    ];
    for (id, cwd, cmdtxt, started, exit) in rows {
        let finished = exit.map(|_| started + 100);
        let dur = exit.map(|_| 100i64);
        conn.execute(
            "INSERT OR REPLACE INTO commands \
             (id, session_id, hostname, cwd, cmd, started_at, finished_at, duration_ms, exit_status) \
             VALUES (?1, 'sess-test', 'host-test', ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![id, cwd, cmdtxt, started, finished, dur, exit],
        )
        .unwrap();
    }
}

#[test]
fn history_no_db_exits_quietly() {
    let dir = TempDir::new().unwrap();
    // No commands.db exists in this tempdir.
    let out = cmd()
        .arg("history")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR") // avoid leaking a real db in
        .output()
        .unwrap();
    assert!(out.status.success(), "exit: {:?}", out.status);
    assert!(
        out.stdout.is_empty(),
        "stdout should be empty: {:?}",
        out.stdout
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no commands.db"),
        "stderr should explain missing db: {stderr}"
    );
}

/// The shell hooks record logical `$PWD`; `--here` must query the same
/// spelling, not the symlink-resolved directory.
#[test]
fn history_here_uses_logical_pwd_through_a_symlink() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("commands.db")).unwrap();
    conn.execute(
        "INSERT INTO commands (id, session_id, hostname, cwd, cmd, started_at) \
         VALUES ('sym', 'sess-test', 'host-test', ?1, 'via-symlink', 1716350005000)",
        rusqlite::params![link.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);

    let out = cmd()
        .args(["history", "--here", "--format", "cmds"])
        .current_dir(&link)
        .env("PWD", &link)
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "exit: {:?}", out.status);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "via-symlink\n");

    // A stale $PWD (pointing elsewhere) is ignored.
    let out = cmd()
        .args(["history", "--here", "--format", "cmds"])
        .current_dir(&real)
        .env("PWD", "/repo")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "exit: {:?}", out.status);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn history_default_prints_all_rows() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .arg("history")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // All 5 rows should appear.
    for cmd_text in [
        "cargo test --features daemon",
        "cargo check",
        "git status",
        "ls -la",
        "cargo build",
    ] {
        assert!(
            stdout.contains(cmd_text),
            "missing {cmd_text:?} in: {stdout}"
        );
    }
    // Default order is oldest-at-top for human format → the LAST line
    // should be the most-recent row.
    let last_line = stdout.lines().last().unwrap_or("");
    assert!(
        last_line.contains("cargo build"),
        "newest row should be at the bottom: {stdout}"
    );
}

#[test]
fn history_grep_filters_substring() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--grep", "cargo"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("cargo test"));
    assert!(stdout.contains("cargo check"));
    assert!(stdout.contains("cargo build"));
    assert!(!stdout.contains("git status"));
    assert!(!stdout.contains("ls -la"));
}

#[test]
fn history_positional_is_grep_shortcut() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "git"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("git status"));
    assert!(!stdout.contains("cargo"));
}

#[test]
fn history_failed_excludes_zero_and_running() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--failed"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Only `cargo check` (exit 1) should show.
    assert!(stdout.contains("cargo check"));
    assert!(!stdout.contains("cargo test"));
    assert!(!stdout.contains("cargo build")); // running, NULL exit
    assert!(!stdout.contains("git status"));
}

#[test]
fn history_cwd_filter_exact_match() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--cwd", "/repo"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // /repo matches but /repo/sub doesn't (exact-match, not prefix).
    assert!(stdout.contains("cargo test"));
    assert!(stdout.contains("cargo check"));
    assert!(stdout.contains("cargo build"));
    assert!(!stdout.contains("git status")); // /repo/sub
    assert!(!stdout.contains("ls -la")); // /other
}

#[test]
fn history_json_format_is_valid_ndjson() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--format", "json"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Each line should parse via a minimal shape check: starts with {
    // and ends with }, contains the required keys.
    for line in stdout.lines() {
        assert!(
            line.starts_with('{') && line.ends_with('}'),
            "bad NDJSON line: {line:?}"
        );
        for key in ["\"id\":", "\"cwd\":", "\"cmd\":", "\"started_at\":"] {
            assert!(line.contains(key), "missing {key} in {line:?}");
        }
    }
    // NDJSON is newest-first by design (matches SQL ORDER BY).
    let first = stdout.lines().next().unwrap_or("");
    assert!(
        first.contains("cargo build"),
        "newest row should be first: {first}"
    );
}

#[test]
fn history_cmds_format_one_per_line() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--format", "cmds", "--grep", "cargo"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "expected 3 cargo cmds, got {lines:?}");
    assert!(lines.contains(&"cargo build"));
}

#[test]
fn history_unique_collapses_duplicates() {
    let dir = TempDir::new().unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("commands.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', '2');
         CREATE TABLE IF NOT EXISTS commands (
             id TEXT PRIMARY KEY, session_id TEXT NOT NULL, hostname TEXT NOT NULL,
             cwd TEXT NOT NULL, cmd TEXT NOT NULL,
             started_at INTEGER NOT NULL, finished_at INTEGER,
             duration_ms INTEGER, exit_status INTEGER,
             output_bytes INTEGER, output_truncated INTEGER NOT NULL DEFAULT 0);",
    )
    .unwrap();
    // Three `ls` rows, two `ps` rows.
    for (id, cmd_text, started) in [
        ("a", "ls", 1_000),
        ("b", "ls", 2_000),
        ("c", "ls", 3_000),
        ("d", "ps", 4_000),
        ("e", "ps", 5_000),
    ] {
        conn.execute(
            "INSERT INTO commands (id, session_id, hostname, cwd, cmd, started_at, finished_at, duration_ms, exit_status) \
             VALUES (?1, 's', 'h', '/', ?2, ?3, ?3 + 50, 50, 0)",
            rusqlite::params![id, cmd_text, started],
        )
        .unwrap();
    }
    let out = cmd()
        .args(["history", "--unique", "--format", "cmds"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 unique cmds, got {lines:?}");
}

#[test]
fn history_since_ms_filters_time_window() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--since-ms", "1716350002500", "--format", "cmds"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Only rows started_at >= 1716350002500 should remain: 'ls -la'
    // (1716350003000) and 'cargo build' (1716350004000).
    let cmds: Vec<&str> = stdout.lines().collect();
    assert_eq!(cmds.len(), 2, "expected 2 cmds in window: {cmds:?}");
    assert!(cmds.contains(&"cargo build"));
    assert!(cmds.contains(&"ls -la"));
}

#[test]
fn history_template_format_substitutes_fields() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args([
            "history",
            "--grep",
            "git",
            "--format",
            "{cmd} :: {cwd} :: {exit}",
        ])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("git status :: /repo/sub :: 0"),
        "template substitution failed: {stdout}"
    );
}

#[test]
fn history_exclude_cwd_drops_rows() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--exclude-cwd", "/repo", "--format", "cmds"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let cmds: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    // /repo/sub and /other remain; /repo dropped.
    assert!(cmds.contains(&"git status".to_string()));
    assert!(cmds.contains(&"ls -la".to_string()));
    assert!(!cmds.iter().any(|c| c.starts_with("cargo")));
}

#[test]
fn history_reverse_flips_order() {
    let dir = TempDir::new().unwrap();
    seed_commands_db(dir.path());
    let out = cmd()
        .args(["history", "--reverse", "--format", "cmds"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let cmds: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    // cmds format default order is newest-first; --reverse flips to
    // oldest-first.
    assert_eq!(
        cmds.first().map(String::as_str),
        Some("cargo test --features daemon")
    );
}

#[test]
fn history_help_lists_filters() {
    let out = cmd().args(["history", "--help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for needle in ["--cwd", "--failed", "--since", "--limit", "--format"] {
        assert!(
            stdout.contains(needle),
            "help should list {needle}: {stdout}"
        );
    }
}

#[test]
fn history_bad_arg_exits_two() {
    let out = cmd().args(["history", "--mystery-flag"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn history_conflicting_filters_exit_two() {
    let out = cmd()
        .args(["history", "--failed", "--success"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn history_schema_mismatch_exits_two() {
    let dir = TempDir::new().unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("commands.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO meta(key, value) VALUES('schema_version', '999');",
    )
    .unwrap();
    let out = cmd()
        .arg("history")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("999"),
        "stderr should mention bad version: {stderr}"
    );
}

use std::io::{BufRead as _, Read};
use std::os::unix::io::AsRawFd;

// ── daemon version check ─────────────────────────────────────────────────────

#[test]
fn daemon_version_no_daemon_prints_cli_info_and_exits_zero() {
    // Without a running daemon, `chevron daemon version` should
    // still print the CLI's own version + "not running" and exit
    // cleanly. Not a failure.
    let dir = TempDir::new().unwrap();
    let out = cmd()
        .args(["daemon", "version"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "exit: {:?}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("chevron cli:"),
        "missing cli line: {stdout}"
    );
    assert!(
        stdout.contains("not running"),
        "missing 'not running': {stdout}"
    );
}

fn client_version() -> serde_json::Value {
    serde_json::json!({"binary":env!("CARGO_PKG_VERSION"),"schema":chevron::daemon::state::CURRENT_SCHEMA_VERSION})
}

#[test]
fn incompatible_client_cannot_dispatch_work_on_a_real_daemon() {
    use serde_json::json;
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixStream;
    let daemon = DaemonGuard::start();
    let connect = || {
        let conn = UnixStream::connect(daemon.socket_dir().join("chevrond.sock")).unwrap();
        conn.set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        BufReader::new(conn)
    };
    let mut peer = connect();
    writeln!(peer.get_mut(), "HELLO 2").unwrap();
    assert_eq!(read_json(&mut peer)["op"], "HELLO");
    for client in [None, Some("binary"), Some("schema")] {
        let mut work = json!({"op":"CMD_START","id":"denied","session":"test","host":"test","cwd":"/tmp","started_at":1,"cmd":"should not run"});
        if let Some(key) = client {
            work["client"] = client_version();
            work["client"][key] = "different".into();
        }
        writeln!(peer.get_mut(), "{work}").unwrap();
        let err = read_json(&mut peer);
        assert_eq!(err["op"], "ERR", "{err}");
        assert_eq!(err["code"], "incompatible");
    }
    writeln!(peer.get_mut(), r#"{{"op":"VERSION"}}"#).unwrap();
    assert_eq!(read_json(&mut peer)["op"], "VERSION");
    let mut old = connect();
    writeln!(old.get_mut(), "HELLO 1\nSUBSCRIBE").unwrap();
    assert_eq!(read_socket_line(&mut old), "HELLO 1\n");
    assert!(read_socket_line(&mut old).starts_with("ERR "));
    let db = rusqlite::Connection::open(daemon.socket_dir().join("commands.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM commands WHERE id='denied'", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn daemon_stats_does_not_start_a_daemon() {
    let dir = TempDir::new().unwrap();
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    cmd()
        .args(["daemon", "stats", "--json"])
        .env_remove("CHEVRON_NO_DAEMON")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("not running"));
    assert!(!dir.path().join("chevrond.sock").exists());
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    cmd()
        .args(["daemon", "stats", "--json"])
        .env_remove("CHEVRON_NO_DAEMON")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains(dir.path().display().to_string()).not());
    cmd()
        .args(["daemon", "stats", "--unknown"])
        .assert()
        .code(2);
}

#[test]
fn daemon_stats_reports_only_aggregate_watch_counts() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonGuard::start();
    let snapshot = || {
        let out = daemon
            .cmd()
            .args(["daemon", "stats", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stats: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let fields = stats.as_object().unwrap();
        assert_eq!(fields.len(), 10);
        assert!(fields.values().all(serde_json::Value::is_u64));
        stats
    };
    assert_eq!(snapshot()["cached_worktrees"], 0);
    for (name, rules, count) in [
        ("private-covered", ".ignore", 1),
        ("private-missing", "../absent/git/ignore", 2),
    ] {
        let root = tmp.path().join(name);
        init_repo(&root);
        Repository::open(&root)
            .unwrap()
            .config()
            .unwrap()
            .set_str("core.excludesFile", rules)
            .unwrap();
        wait_until("daemon to cache the worktree", 5, || {
            daemon
                .cmd()
                .arg("git")
                .current_dir(&root)
                .assert()
                .success();
            snapshot()["cached_worktrees"] == count
        });
    }
    wait_until(
        "native watch coverage and ignore-parent diagnostics",
        5,
        || {
            let stats = snapshot();
            stats["covered_worktrees"] == 2 && stats["missing_ignore_parents"] == 1
        },
    );
    let stats = snapshot();
    assert_eq!(stats["aged_offered"], 0);
    assert_eq!(stats["branch_uncovered"], 0);
    assert_eq!(stats["branch_late"], 0);
    daemon
        .cmd()
        .args(["daemon", "stats"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Fully watched          2"))
        .stdout(predicate::str::contains("private-").not());
    assert_eq!(snapshot(), stats);
    let parent = tmp.path().join("absent/git");
    std::fs::create_dir_all(&parent).unwrap();
    wait_until("watch to reach the new ignore directory", 5, || {
        let stats = snapshot();
        stats["covered_worktrees"] == 2 && stats["missing_ignore_parents"] == 0
    });
    std::fs::rename(&parent, tmp.path().join("retired")).unwrap();
    wait_until("watch to return to the existing ancestor", 5, || {
        let stats = snapshot();
        stats["covered_worktrees"] == 2 && stats["missing_ignore_parents"] == 1
    });
}

#[test]
fn daemon_version_against_live_daemon_reports_matching_versions() {
    // Against a daemon spawned by the same binary, all three
    // version dimensions (binary, proto, schema) should agree —
    // and no WARNING lines should appear on stderr.
    let daemon = DaemonGuard::start();
    let out = daemon
        .cmd()
        .args(["daemon", "version"])
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "exit: {:?}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("chevron cli:"));
    assert!(stdout.contains("chevron daemon:"));
    assert!(
        !stderr.contains("WARNING"),
        "matching versions should not warn: {stderr}"
    );
}

// ── capture (chevron-1yn.4 Phase 4) ──────────────────────────────────────────

/// Seed an outputs directory + commands.db so we can test the
/// post-SQL `--grep-output` / `--show-output` paths without spinning
/// up the real `chevron capture` binary (PTY-using; covered in unit
/// tests).
fn seed_outputs(dir: &std::path::Path) {
    seed_commands_db(dir);
    let outputs = dir.join("outputs");
    std::fs::create_dir_all(&outputs).unwrap();
    // Attach an output file to row "b" (cargo check, exit 1) with a
    // color-wrapped error in it.
    std::fs::write(
        outputs.join("b.log"),
        b"checking project...\n\x1b[1;31merror:\x1b[0m unused variable `x`\n",
    )
    .unwrap();
    // Row "d" (ls -la) gets innocuous output, no match for "error".
    std::fs::write(
        outputs.join("d.log"),
        b"total 0\ndrwxr-xr-x 2 mim staff 64\n",
    )
    .unwrap();
    // Mark the rows as having captured output.
    let conn = rusqlite::Connection::open(dir.join("commands.db")).unwrap();
    conn.execute(
        "UPDATE commands SET output_bytes = ?1 WHERE id = 'b'",
        rusqlite::params![
            i64::try_from(std::fs::metadata(outputs.join("b.log")).unwrap().len()).unwrap()
        ],
    )
    .unwrap();
    conn.execute(
        "UPDATE commands SET output_bytes = ?1 WHERE id = 'd'",
        rusqlite::params![
            i64::try_from(std::fs::metadata(outputs.join("d.log")).unwrap().len()).unwrap()
        ],
    )
    .unwrap();
}

#[test]
fn failed_capture_setup_leaves_no_start_or_reservation() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("outputs"), b"occupied").unwrap();
    let capture = |path: &std::path::Path| {
        cmd()
            .args(["capture", "true"])
            .env("CHEVRON_SOCKET_DIR", path)
            .env_remove("CHEVRON_NO_DAEMON")
            .assert()
            .code(1)
            .stderr(predicate::str::contains("outputs"));
        let spool = path.join("spool");
        assert!(!spool.exists() || std::fs::read_dir(spool).unwrap().next().is_none());
    };
    capture(dir.path());
    let daemon = DaemonGuard::start_in(dir);
    capture(daemon.socket_dir());
    let db = rusqlite::Connection::open(daemon.socket_dir().join("commands.db")).unwrap();
    let rows: i64 = db
        .query_row("SELECT COUNT(*) FROM commands", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn capture_no_args_exits_one_with_usage() {
    let out = cmd().arg("capture").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Usage"), "stderr: {stderr}");
}

#[test]
fn capture_help_exits_zero() {
    let out = cmd().args(["capture", "--help"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn capture_publishes_lifecycle_when_daemon_handshake_is_slow() {
    use std::io::{BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    // Clients connect only through an owner-only runtime directory.
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let listener = UnixListener::bind(dir.path().join("chevrond.sock")).unwrap();
    let server = std::thread::spawn(move || {
        let mut events = Vec::new();
        for _ in 0..2 {
            let mut reader = BufReader::new(listener.accept().unwrap().0);
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert_eq!(read_socket_line(&mut reader), "HELLO 2\n");
            // Capture must tolerate a delay longer than the shell hook's 25 ms budget.
            std::thread::sleep(Duration::from_millis(100));
            writeln!(reader.get_mut(), "{}", daemon_hello()).unwrap();
            let event = read_json(&mut reader);
            assert_eq!(event["client"], client_version());
            let ack = serde_json::json!({"op":"ACK","id":event["id"],"request_id":"01HW4ZAA00000000000000TESA"});
            writeln!(reader.get_mut(), "{ack}").unwrap();
            events.push(event);
        }
        events
    });
    let out = cmd()
        .args(["capture", "echo", "slow-daemon"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("CHEVRON_NO_DAEMON")
        .output()
        .unwrap();
    assert!(out.status.success());
    let events = server.join().unwrap();
    assert_eq!(
        events.len(),
        2,
        "capture must publish both lifecycle events"
    );
    let (start, end) = (&events[0], &events[1]);
    assert_eq!(start["op"], "CMD_START");
    assert_eq!(end["op"], "CMD_END");
    assert_eq!(start["id"], end["id"]);
    assert_eq!(start["cmd"], "echo slow-daemon");
    assert_eq!(end["exit"], 0);
    assert!(end["output_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn capture_runs_command_and_creates_output_file() {
    let daemon = DaemonGuard::start();
    let db = rusqlite::Connection::open(daemon.socket_dir().join("commands.db")).unwrap();
    for (message, limit) in [
        ("phase-4-echo-test", None),
        ("empty-log", Some("0")),
        ("four-gib", Some("4096")),
    ] {
        let mut cmd = daemon.cmd();
        // Capture publishes its cwd, so keep it inside the fixture.
        cmd.args(["capture", "echo", message])
            .current_dir(daemon.socket_dir())
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("CHEVRON_CAPTURE_MAX_MB");
        if let Some(mb) = limit {
            cmd.env("CHEVRON_CAPTURE_MAX_MB", mb);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "capture exit: {:?}", out.status);
        // Require exactly the echo and PTY line ending. A previous bug
        // added four junk bytes when stdin was not a terminal.
        let expected = format!("{message}\r\n");
        assert_eq!(out.stdout, expected.as_bytes());

        let (id, written, truncated): (String, i64, bool) =
            query_row_eventually("capture commands row", || {
                db.query_row(
                    "SELECT id, output_bytes, output_truncated FROM commands \
                     WHERE cmd = ?1 AND finished_at IS NOT NULL",
                    [format!("echo {message}")],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            });
        let prefix = if limit == Some("0") { "" } else { &expected };
        assert_eq!(written, i64::try_from(prefix.len()).unwrap());
        assert_eq!(truncated, prefix.len() < expected.len());
        let log = daemon
            .socket_dir()
            .join("outputs")
            .join(format!("{id}.log"));
        assert_eq!(std::fs::read(log).unwrap(), prefix.as_bytes());
    }
}

#[test]
fn history_grep_output_finds_color_wrapped_match() {
    let dir = TempDir::new().unwrap();
    seed_outputs(dir.path());
    let out = cmd()
        .args(["history", "--grep-output", "error", "--format", "cmds"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Only row "b" has "error" in its output (color-wrapped).
    assert!(
        stdout.lines().any(|l| l == "cargo check"),
        "expected `cargo check` row, got: {stdout}"
    );
    // Row "d" has no "error" in its captured output.
    assert!(!stdout.contains("ls -la"));
}

#[test]
fn history_grep_output_matches_across_charset_and_incomplete_escapes() {
    let dir = TempDir::new().unwrap();
    seed_outputs(dir.path());
    std::fs::write(dir.path().join("outputs/b.log"), "FAI\x1b(BLED caf\x1bé").unwrap();
    let out = cmd()
        .args(["history", "--grep-output", "FAILED café", "--format", "ids"])
        .env("CHEVRON_STATE_DIR", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"b\n");
}

#[test]
fn history_grep_output_skips_rows_with_no_capture() {
    // Only rows "b" and "d" have output files; the other seed rows
    // don't. --grep-output for a pattern not in either file returns
    // nothing.
    let dir = TempDir::new().unwrap();
    seed_outputs(dir.path());
    let out = cmd()
        .args([
            "history",
            "--grep-output",
            "nope-not-here",
            "--format",
            "cmds",
        ])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn history_reports_full_output_device() {
    let dir = TempDir::new().unwrap();
    seed_outputs(dir.path());
    // No newline, so even a buffered write must be checked at flush.
    std::fs::write(dir.path().join("outputs/b.log"), "partial").unwrap();
    for args in [["--format", "cmds"], ["--show-output", "b"]] {
        let output = cmd()
            .arg("history")
            .args(args)
            .env("CHEVRON_STATE_DIR", dir.path())
            .stdout(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            )
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("stdout"));
    }
}

#[test]
fn history_show_output_dumps_captured_bytes() {
    let dir = TempDir::new().unwrap();
    seed_outputs(dir.path());
    let out = cmd()
        .args(["history", "--show-output", "b"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    // ANSI escapes preserved (we only strip for SEARCH, not display).
    let bytes = out.stdout;
    assert!(bytes.windows(7).any(|w| w == b"\x1b[1;31m"));
    assert!(String::from_utf8_lossy(&bytes).contains("error:"));
}

#[test]
fn history_show_output_missing_id_exits_one() {
    let dir = TempDir::new().unwrap();
    seed_outputs(dir.path());
    let out = cmd()
        .args(["history", "--show-output", "no-such-id"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no captured output"), "stderr: {stderr}");
}

#[test]
fn daemon_prunes_captured_output_past_retention_at_startup() {
    let runtime = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let outputs = state.path().join("outputs");
    std::fs::create_dir(&outputs).unwrap();
    let old = outputs.join("01ARZ3NDEKTSV4RRFFQ69G5FAV.log");
    let fresh = outputs.join("01ARZ3NDEKTSV4RRFFQ69G5FAW.log");
    std::fs::write(&old, b"old output").unwrap();
    std::fs::write(&fresh, b"fresh output").unwrap();
    let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_hours(48);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();

    let state_dir = state.path().to_str().unwrap();
    let _daemon = DaemonGuard::start_customized(
        runtime,
        &[
            ("CHEVRON_STATE_DIR", state_dir),
            ("CHEVRON_CAPTURE_RETENTION_DAYS", "1"),
        ],
    );
    wait_until("the expired capture log to be pruned", 10, || !old.exists());
    assert!(fresh.exists(), "a log within retention was removed");
}

// ── subscribe (chevron-1yn.3 Phase 3) ────────────────────────────────────────

#[test]
fn subscribe_no_daemon_exits_two() {
    let dir = TempDir::new().unwrap();
    let out = cmd()
        .arg("subscribe")
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("daemon not running"),
        "stderr should explain: {stderr}"
    );
}

#[test]
fn subscribe_help_exits_one_with_usage() {
    // The current arg parser treats `--help` as an error and prints
    // usage to stderr. That's fine for the helper subcommand — users
    // don't typically discover it via `--help`; the shell init wires
    // it up automatically.
    let out = cmd().args(["subscribe", "--help"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--cwd"),
        "usage should mention --cwd: {stderr}"
    );
}

#[test]
fn subscribe_bad_arg_exits_one() {
    let out = cmd().args(["subscribe", "--mystery"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn subscribe_receives_git_event_from_real_daemon() {
    // End-to-end: spawn a real daemon, spawn `chevron subscribe` as
    // a child capturing its stdout, drive an FS event by writing
    // inside the watched gitdir via a STATUS request first (to
    // register the watch) and then a synthetic file touch.
    //
    // We test the SHELL-OBSERVED contract: lines of `EVENT type=git
    // cwd=…` appear on the subscriber's stdout when a watched
    // gitdir changes. This is the linchpin of Phase 3 — if this
    // test passes, the shell can wire up reset-prompt with confidence.
    let daemon = DaemonGuard::start();

    // Make a real git repo in a tempdir so the daemon registers an
    // FS watch when we STATUS it.
    let repo_dir = TempDir::new().unwrap();
    init_repo(repo_dir.path());
    let repo_path = repo_dir.path().canonicalize().unwrap();

    // Register the watch through an acknowledged STATUS exchange. The CLI
    // can time out during HELLO after 10 ms and successfully compute inline,
    // leaving the daemon with no watch no matter how often HEAD is touched.
    // This test exercises event delivery, so setup must confirm the daemon
    // actually handled STATUS instead of accepting the CLI fallback.
    {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let mut conn = UnixStream::connect(daemon.socket_dir().join("chevrond.sock")).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(conn.try_clone().unwrap());
        writeln!(conn, "HELLO 2").unwrap();
        assert_eq!(read_json(&mut reader)["op"], "HELLO");
        let request = serde_json::json!({"op":"STATUS","path":repo_path,"client":client_version()});
        writeln!(conn, "{request}").unwrap();
        assert_eq!(read_json(&mut reader)["state"], "fresh");
    }

    // Spawn the subscriber as a child; capture its stdout. Kill-on-drop
    // so a panicking assert below cannot orphan it.
    let mut sub_child = KillOnDrop(
        daemon
            .cmd()
            .arg("subscribe")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let sub_stdout = sub_child.0.stdout.take().unwrap();

    // Pipe data remains buffered until read. Poll it directly so a failed
    // assertion cannot leave a reader thread behind.
    let mut reader = std::io::BufReader::new(sub_stdout);
    let mut line = Vec::new();

    // Drive the gitdir event until the subscriber relays it. A single
    // fixed 150 ms sleep before one touch raced the subscriber's
    // SUBSCRIBE registration under load: an event fired before the
    // watch went live is dropped, and the test then waited forever for
    // a second that never came. Retrigger on a short cadence until one
    // lands, bounded by a generous deadline. Rewriting HEAD's own bytes
    // is an idempotent way to raise a notify event each round.
    let head_path = repo_path.join(".git").join("HEAD");
    let head_bytes = std::fs::read(&head_path).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        std::fs::write(&head_path, &head_bytes).unwrap();
        if pipe_ready(reader.get_ref(), 200) {
            let bytes = reader.fill_buf().unwrap();
            assert!(!bytes.is_empty(), "subscriber closed before an EVENT line");
            let end = bytes.iter().position(|&b| b == b'\n');
            let count = end.map_or(bytes.len(), |i| i + 1);
            line.extend_from_slice(&bytes[..count]);
            reader.consume(count);
            if end.is_some() {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected EVENT line within timeout"
        );
    }
    let line = String::from_utf8(line).unwrap();
    assert!(
        line.starts_with("EVENT type=git"),
        "unexpected line: {line:?}"
    );
    assert!(line.contains("cwd="), "EVENT missing cwd: {line:?}");

    // Clean up the subscriber. Killing it triggers the daemon's
    // disconnected-subscriber pruning on next broadcast.
    drop(sub_child);
}

#[test]
fn subscribe_filters_out_ping_heartbeats() {
    // PING lines from the daemon should be consumed silently by the
    // subscriber helper. The shell's zle -F handler wakes on stdout
    // readability, so a PING that leaked through would cause a
    // spurious prompt redraw every 60s.
    //
    // We test by spawning a daemon with a SHORT heartbeat (50ms via
    // a test-only entry point would be ideal, but we don't expose
    // that). Instead we verify the indirect contract: when no real
    // events fire, the subscriber's stdout stays empty.
    let daemon = DaemonGuard::start();
    let mut sub_child = KillOnDrop(
        daemon
            .cmd()
            .arg("subscribe")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let sub_stdout = sub_child.0.stdout.take().unwrap();

    // 100ms is enough to confirm no immediate spurious output (the
    // daemon's default 60s heartbeat is far longer than this). We're
    // testing that the subscriber doesn't echo its own PING noise to
    // stdout — not the heartbeat cadence itself (covered in
    // unit-level relay_loop tests).
    let fd = sub_stdout.as_raw_fd();
    // SAFETY: fcntl with F_GETFL / F_SETFL on a stdout fd we own is
    // documented-safe; the value of `flags | O_NONBLOCK` is a valid
    // file-status-flags bitmask.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    std::thread::sleep(std::time::Duration::from_millis(150));
    let mut buf = [0u8; 256];
    let mut reader = sub_stdout;
    let n = reader.read(&mut buf).unwrap_or(0);
    assert_eq!(
        n,
        0,
        "subscriber should not emit anything when no events fire, got {:?}",
        std::str::from_utf8(&buf[..n]).unwrap_or("<binary>")
    );

    drop(sub_child);
}

/// `banner text` draws the card as text, as wide as the terminal says up to
/// 80: here no terminal, so `$COLUMNS`.
#[cfg(feature = "banner")]
#[test]
fn banner_text_draws_the_card_at_the_terminal_width() {
    let out = cmd()
        .args(["banner", "text"])
        .env("COLUMNS", "60")
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    // The text on screen: every escape sequence ends at its `m`.
    let shown: Vec<String> = text
        .lines()
        .map(|line| {
            let mut plain = String::new();
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                if c == '\x1b' {
                    chars.by_ref().find(|&c| c == 'm');
                } else {
                    plain.push(c);
                }
            }
            plain
        })
        .collect();
    assert!(
        shown
            .first()
            .is_some_and(|l| l.starts_with("╭─ TERMINAL UNDERGROUND DIVISION")),
        "{shown:#?}"
    );
    assert!(
        shown.last().is_some_and(|l| l.starts_with("╰─")),
        "{shown:#?}"
    );
    assert!(shown.iter().all(|l| l.chars().count() == 60), "{shown:#?}");
}

#[test]
#[cfg(all(feature = "daemon", feature = "weather"))]
fn doctor_reports_sourced_live_settings_without_starting_daemon() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    init_repo(&home);
    std::fs::create_dir_all(home.join(".zsh/lib")).unwrap();
    std::fs::write(
        home.join(".zshrc"),
        "source \"$HOME/.zsh/lib/prompt.zsh\"\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".zsh/lib/prompt.zsh"),
        "export CHEVRON_LIVE=0\neval \"$(chevron init zsh)\"\ntouch \"$HOME/EXECUTED\"\n",
    )
    .unwrap();
    let output = cmd()
        .args(["doctor", "--json"])
        .current_dir(&home)
        .env("HOME", &home)
        .env("SHELL", "/bin/zsh")
        .env("TERM", "xterm-256color")
        .env("LC_ALL", "en_US.UTF-8")
        .env("CHEVRON_LIVE", "0")
        .env("CHEVRON_LIVE_SCOPE", "cwd")
        .env("CHEVRON_CONFIG", home.join("absent.toml"))
        .env("CHEVRON_SOCKET_DIR", home.join("daemon"))
        .env_remove("CHEVRON_NO_DAEMON")
        .env_remove("STARSHIP_CONFIG")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks: Vec<_> = report["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["checks"].as_array().unwrap())
        .collect();
    let live = checks.iter().find(|c| c["name"] == "live_prompt").unwrap();
    assert!(
        live["value"]
            .as_str()
            .unwrap()
            .contains("disabled (inherited CHEVRON_LIVE)")
    );
    let daemon = checks
        .iter()
        .find(|c| c["name"] == "daemon_connection")
        .unwrap();
    assert!(daemon["value"].as_str().unwrap().contains("not running"));
    let init = checks.iter().find(|c| c["name"] == "zshrc").unwrap();
    assert!(init["value"].as_str().unwrap().contains("prompt.zsh"));
    assert!(!home.join("EXECUTED").exists());
    assert!(
        !home.join("daemon").exists(),
        "self-test must not auto-start a daemon"
    );
}

/// `LC_CTYPE` alone selects the character encoding; doctor must not call
/// the locale unset just because `LANG` and `LC_ALL` are.
#[test]
fn doctor_locale_check_honors_lc_ctype() {
    let home = TempDir::new().unwrap();
    let out = cmd()
        .args(["doctor", "--check", "locale"])
        .env("HOME", home.path())
        .env("LC_CTYPE", "en_US.UTF-8")
        .env_remove("LC_ALL")
        .env_remove("LANG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "exit: {:?}\n{stdout}", out.status);
    assert!(stdout.contains("en_US.UTF-8"), "stdout: {stdout}");
}

/// The wrapped command must get its terminal as stdio and nothing
/// else. It used to inherit the PTY master too (and a spare slave):
/// a process that holds the master of its own terminal never sees that
/// terminal hang up, so closing the window killed the wrapper and left
/// the shell inside running for good.
#[test]
fn capture_passes_no_pty_descriptors_on_to_the_command() {
    use std::os::unix::process::CommandExt as _;

    // What the command sees open beyond stdio; `[` is a builtin, so
    // /dev/fd is the shell's own table.
    let probe =
        "for fd in 3 4 5 6 7 8 9; do [ -e /dev/fd/$fd ] && echo open:$fd; done; echo probed";
    let dir = TempDir::new().unwrap();
    let mut capture = cmd();
    capture
        .args(["capture", "sh", "-c", probe])
        .env("CHEVRON_SOCKET_DIR", dir.path());
    // Other PTY tests can transiently open inheritable descriptors in
    // the shared test process. Clear the probe range at Chevron's exec
    // boundary so the probe sees only descriptors Chevron passed on.
    // SAFETY: fcntl is async-signal-safe and operates on this fork's table.
    unsafe {
        capture.pre_exec(|| {
            for fd in 3..=9 {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let captured = capture.output().unwrap();
    assert!(captured.status.success(), "{captured:?}");
    assert_eq!(String::from_utf8_lossy(&captured.stdout).trim(), "probed");
}

/// Input that is not a terminal is the command's own to read, byte for
/// byte. Pumped through the PTY it was echoed into the output and met
/// the line discipline on the way: this 0x03 killed `cat` like a typed
/// ^C, the bare CR arrived as a newline, and the unfinished last line
/// never ended (EOF could only be "typed" as ^D, which just flushes a
/// line that has text on it).
#[test]
fn capture_leaves_piped_input_to_the_command() {
    use std::io::Write as _;
    use std::process::Stdio;
    let dir = TempDir::new().unwrap();
    let mut child = KillOnDrop(
        cmd()
            .args(["capture", "cat"])
            .env("CHEVRON_SOCKET_DIR", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let input = b"one\rtwo\x03three";
    child.0.stdin.take().unwrap().write_all(input).unwrap(); // dropped: EOF
    wait_until("`capture cat` to finish", 10, || {
        child.0.try_wait().unwrap().is_some()
    });
    assert!(child.0.wait().unwrap().success());
    let mut stdout = Vec::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&stdout), "one\rtwo\u{3}three");
}

/// Piped stdin that reaches EOF must be passed on to the child: `cat`
/// under capture used to wait forever for an EOF that never came (and
/// the closed pipe's POLLHUP spun the poll loop at 100% CPU meanwhile).
#[test]
fn capture_forwards_stdin_eof_to_the_child() {
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;
    let dir = TempDir::new().unwrap();
    let mut child = cmd()
        .args(["capture", "cat"])
        .env("CHEVRON_SOCKET_DIR", dir.path())
        .env("CHEVRON_NO_DAEMON", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"x\n").unwrap(); // dropped: EOF

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("`capture cat` never saw EOF on its stdin");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(status.success(), "capture cat: {status:?}");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(stdout.contains('x'), "stdout: {stdout:?}");
}

/// A runtime directory another user could have prepared: world-writable,
/// as `/tmp/chevrond-<uid>` would be if a local attacker created it first
/// with mode 0777 and listened on `chevrond.sock` there.
fn planted_runtime_dir(root: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("chevrond-planted");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    dir
}

/// Shell hooks publish every command line, and prompts spawn a daemon on
/// a miss. With the runtime directory open to other users, neither may
/// reach the listener planted there, lock or spawn into it, or spool
/// into it (the state directory follows `CHEVRON_SOCKET_DIR` here, as it
/// follows the runtime directory when HOME is unset).
#[test]
fn clients_never_connect_spawn_or_spool_into_an_unsafe_runtime_dir() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let root = TempDir::new().unwrap();
    let runtime = planted_runtime_dir(root.path());
    let listener = UnixListener::bind(runtime.join("chevrond.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let repo = TempDir::new().unwrap();
    init_repo(repo.path());
    let client = || {
        let mut c = cmd();
        c.env_remove("CHEVRON_NO_DAEMON")
            .env("CHEVRON_SOCKET_DIR", &runtime)
            .env("CHEVRON_DAEMON_TIMEOUT_MS", "2000")
            // Bounds a daemon that pre-fix code would have spawned.
            .env("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "1000")
            .current_dir(repo.path());
        c
    };
    client()
        .args(["event", "cmd-start", "sess", "/tmp", "echo secret"])
        .assert()
        .success();
    client()
        .args(["prompt", "20", "0", "0", "0"])
        .assert()
        .success();
    let start = client().args(["daemon", "start"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&start.stderr);
    assert!(!start.status.success(), "daemon start succeeded: {stderr}");
    assert!(stderr.contains("writable by other users"), "{stderr}");
    // A spawned daemon would have taken the lock and rebound the socket
    // well within this window.
    std::thread::sleep(std::time::Duration::from_millis(300));

    match listener.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("a client connected to the planted listener: {other:?}"),
    }
    let mut entries: Vec<_> = std::fs::read_dir(&runtime)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, ["chevrond.sock"], "nothing may be created there");
    let mode = std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o777, "the directory is left as found");
}

/// `daemon serve` with a runtime directory others can write, or a symlink
/// in its place, exits with an error instead of binding there.
#[test]
fn daemon_serve_refuses_an_unsafe_runtime_dir() {
    let root = TempDir::new().unwrap();
    let writable = planted_runtime_dir(root.path());
    let private = root.path().join("private");
    std::fs::create_dir(&private).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&private, &link).unwrap();
    for (dir, reason) in [(&writable, "writable by other users"), (&link, "symlink")] {
        let mut child = std::process::Command::cargo_bin("chevron")
            .unwrap()
            .args(["daemon", "serve"])
            .env("CHEVRON_SOCKET_DIR", dir)
            .env("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "1000")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("daemon serve kept running in {}", dir.display());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(!status.success(), "{}", dir.display());
        assert!(
            stderr.contains("refusing to use an unsafe directory") && stderr.contains(reason),
            "{stderr}"
        );
        assert!(!dir.join("chevrond.sock").exists());
        assert!(!dir.join("chevrond.lock").exists());
    }
}

/// `chevron doctor` names the problem with an unsafe runtime directory and
/// does not probe the socket in it.
#[test]
fn doctor_flags_an_unsafe_runtime_dir() {
    use std::os::unix::net::UnixListener;
    let root = TempDir::new().unwrap();
    let runtime = planted_runtime_dir(root.path());
    let listener = UnixListener::bind(runtime.join("chevrond.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let output = cmd()
        .args(["doctor", "--json"])
        .current_dir(root.path())
        .env("HOME", root.path())
        .env("CHEVRON_CONFIG", root.path().join("absent.toml"))
        .env("CHEVRON_SOCKET_DIR", &runtime)
        .env_remove("CHEVRON_NO_DAEMON")
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks: Vec<_> = report["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["checks"].as_array().unwrap())
        .collect();
    let finding = checks
        .iter()
        .find(|c| c["name"] == "daemon_runtime_dir")
        .expect("no daemon_runtime_dir finding");
    assert_eq!(finding["severity"], "critical");
    let value = finding["value"].as_str().unwrap();
    assert!(value.contains("accessible to other users"), "{value}");
    assert!(value.contains("0777"), "{value}");
    assert!(
        !checks.iter().any(|c| c["name"] == "daemon_connection"),
        "the planted socket must not be probed"
    );
    match listener.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("doctor connected to the planted listener: {other:?}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn finite_commands_report_write_and_flush_errors_without_panicking() {
    let root = TempDir::new().unwrap();
    for args in [
        &["path"][..],
        &["version"],
        &["init", "bash"],
        &["init", "zsh"],
        &["init", "fish"],
        #[cfg(feature = "banner")]
        &["banner", "1", "cyber", "png"],
    ] {
        let out = cmd()
            .args(args)
            .current_dir(root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .stdout(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            )
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("stdout"));
    }
}

#[test]
fn early_stdout_reader_exit_is_normal() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    cmd()
        .arg("version")
        .stdout(writer)
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
}

#[test]
fn spooling_replaces_stale_staging_pipe_and_symlink() {
    let dir = TempDir::new().unwrap();
    let spool = dir.path().join("spool");
    std::fs::create_dir(&spool).unwrap();
    let staging = spool.join(".write.tmp");
    let target = dir.path().join("target");
    std::fs::write(&target, "keep").unwrap();
    for id in ["pipe", "link"] {
        if id == "pipe" {
            assert!(
                Command::new("mkfifo")
                    .arg(&staging)
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            std::os::unix::fs::symlink(&target, &staging).unwrap();
        }
        assert_cmd::Command::from_std(cmd())
            .args(["event", "cmd-end", id, "0", "42"])
            .env("CHEVRON_SOCKET_DIR", dir.path())
            .env_remove("CHEVRON_NO_DAEMON")
            .timeout(std::time::Duration::from_secs(5))
            .assert()
            .success();
        assert!(!staging.try_exists().unwrap());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }
    assert_eq!(std::fs::read_dir(spool).unwrap().count(), 2);
}

#[cfg(feature = "weather")]
#[test]
fn weather_never_caches_in_the_working_directory() {
    let root = TempDir::new().unwrap();
    for value in ["", "relative"] {
        cmd()
            .current_dir(root.path())
            .args([
                "weather",
                "--provider",
                "unused",
                "--location-cmd",
                "echo '47.25|-122.44'",
            ])
            .env("XDG_CACHE_HOME", value)
            .env("HOME", value)
            .env("XDG_CONFIG_HOME", root.path())
            .env_remove("CHEVRON_WEATHER_LAT")
            .env_remove("CHEVRON_WEATHER_LON")
            .assert()
            .success();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[cfg(feature = "daemon")]
#[test]
fn current_doctor_and_subscriber_use_json_on_a_real_daemon() {
    use std::os::unix::fs::PermissionsExt;
    let logs = TempDir::new().unwrap();
    std::fs::set_permissions(logs.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let daemon = DaemonGuard::start_with_env(&[("CHEVRON_LOG_DIR", logs.path().to_str().unwrap())]);
    let doctor = daemon
        .cmd()
        .args(["doctor", "--json"])
        .env("HOME", logs.path())
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let check = report["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|section| section["checks"].as_array().unwrap())
        .find(|check| check["name"] == "daemon_connection")
        .unwrap();
    assert!(
        check["value"].as_str().unwrap().contains("protocol 2"),
        "{check}"
    );

    let _sub = KillOnDrop(
        daemon
            .cmd()
            .arg("subscribe")
            .env_remove("CHEVRON_SUBSCRIBE_RECONNECT")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("V2 subscription registration", 5, || {
        std::fs::read_to_string(logs.path().join("chevrond.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|line| line["op"] == "SUBSCRIBE" && line["outcome"] == "ok")
    });
}

#[cfg(feature = "daemon")]
// Exercise the real socket and the logging boundary without using a developer daemon.
#[test]
fn json_control_stream_correlates_replies_and_redacts_service_logs() {
    use serde_json::Value;
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixStream;
    let log_dir = TempDir::new().unwrap();
    std::fs::set_permissions(
        log_dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let daemon =
        DaemonGuard::start_with_env(&[("CHEVRON_LOG_DIR", log_dir.path().to_str().unwrap())]);
    let mut socket = UnixStream::connect(daemon.socket_dir().join("chevrond.sock")).unwrap();
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let mut ids = std::collections::HashSet::new();
    for (request, expected) in [
        ("HELLO 2", "HELLO"),
        (r#"{"op":"VERSION"}"#, "VERSION"),
        (r#"{"op":"VERSION","request_id":"fake-secret"}"#, "VERSION"),
        (r#"{"op":"something-secret"}"#, "ERR"),
        (r#"{"op":"SHUTDOWN","extra":1,"\u0065xtra":2}"#, "ERR"),
        (r#"{"op":"STATUS","path":"/bad\u0000path"}"#, "ERR"),
        (
            r#"{"op":"PROMPT","path":"/","wait_ms":-1,"after_cmd":true}"#,
            "ERR",
        ),
        (
            r#"{"op":"PROMPT","path":"/","wait_ms":0,"after_cmd":false}"#,
            "GIT",
        ),
        (
            r#"{"op":"CMD_START","id":"cmd1","session":"sess1","host":"test","cwd":"/hidden-secret","started_at":10,"cmd":"echo hidden-secret"}"#,
            "ACK",
        ),
        (
            r#"{"op":"CMD_END","id":"cmd1","finished_at":20,"duration_ms":10,"exit":0}"#,
            "ACK",
        ),
        (r#"{"op":"VERSION"}"#, "VERSION"),
    ] {
        if matches!(expected, "GIT" | "ACK") {
            let mut request: Value = serde_json::from_str(request).unwrap();
            request["client"] = client_version();
            writeln!(socket, "{request}").unwrap();
        } else {
            writeln!(socket, "{request}").unwrap();
        }
        let line = read_socket_line(&mut reader);
        let reply: Value =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("expected JSON, got {line}"));
        assert_eq!(reply["op"], expected, "{line}");
        let id = reply["request_id"].as_str().unwrap();
        assert!(ulid::Ulid::from_string(id).is_ok());
        assert!(ids.insert(id.to_owned()));
        if expected == "ACK" {
            assert_eq!(reply["id"], "cmd1");
        }
        if expected == "VERSION" {
            assert_eq!(reply["proto"], 2);
        }
    }
    wait_until("all JSON service records", 5, || {
        let log = std::fs::read_to_string(log_dir.path().join("chevrond.log")).unwrap_or_default();
        assert!(!log.contains("secret"));
        let mut seen = std::collections::HashSet::new();
        for record in log
            .lines()
            .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        {
            let id = record["request_id"].as_str().unwrap();
            if ids.contains(id) {
                assert!(record["latency_us"].is_u64());
                assert!(record["op"].is_string() && record["outcome"].is_string());
                assert!(seen.insert(id.to_owned()));
            }
        }
        seen == ids
    });
    let v = daemon.cmd().args(["daemon", "version"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&v.stdout)
            .lines()
            .any(|line| line.starts_with("chevron daemon:") && line.contains("proto=2"))
    );
}

#[test]
fn ambiguous_greeting_or_rejection_after_dispatch_never_reconnects() {
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    // Keep this fake daemon out of the real daemon fixtures' startup storm.
    let _serial = DAEMON_SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = TempDir::new().unwrap();
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let listener = UnixListener::bind(dir.path().join("chevrond.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    for reply in [
        "",
        "HELLO 1\n",
        "ERR busy\n",
        "ERR unsupported%20version \n",
        "{}\n",
        "{\"op\":\"HELLO\",\"request_id\":\"01HW4ZAA00000000000000TEST\",\"instance\":\"d\",\"proto\":2,\"binary\":\"test\",\"schema\":\"2\",\"build\":\"test\",\"caps\":[]}\n",
    ] {
        let mut child = KillOnDrop(
            cmd()
                .args(["daemon", "version"])
                .env("CHEVRON_SOCKET_DIR", dir.path())
                .env("CHEVRON_DAEMON_TIMEOUT_MS", "1000")
                .stderr(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut conn = None;
        // Allow for cold startup without relaxing the client's 1 s
        // negotiation deadline or the 2 s socket read deadline.
        wait_until("daemon version client to connect", 15, || {
            match listener.accept() {
                Ok(pair) => conn = Some(pair),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = child.0.try_wait().unwrap() {
                        let message =
                            std::io::read_to_string(child.0.stderr.take().unwrap()).unwrap();
                        panic!("client exited before connecting ({status}): {message}");
                    }
                }
                Err(e) => panic!("accept: {e}"),
            }
            conn.is_some()
        });
        let mut sock = BufReader::new(conn.unwrap().0);
        sock.get_ref().set_nonblocking(false).unwrap();
        sock.get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(read_socket_line(&mut sock), "HELLO 2\n");
        sock.get_mut().write_all(reply.as_bytes()).unwrap();
        if reply.contains("instance") {
            assert_eq!(read_socket_line(&mut sock), "{\"op\":\"VERSION\"}\n");
            sock.get_mut()
                .write_all(b"ERR unsupported%20version\n")
                .unwrap();
        }
        drop(sock);
        let stdout = std::io::read_to_string(child.0.stdout.take().unwrap()).unwrap();
        let stderr = std::io::read_to_string(child.0.stderr.take().unwrap()).unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(1), "{reply:?}");
        assert!(!stdout.contains("not running"));
        assert!(stderr.contains("negotiation failed"), "{stderr}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{reply:?}"
        );
    }
}

#[test]
fn oversized_json_history_replays_the_complete_command() {
    // Let the watchdog ingest the legacy spool promptly even on a live daemon.
    let daemon = DaemonGuard::start_with_env(&[("CHEVRON_DAEMON_IDLE_TIMEOUT_MS", "4000")]);
    let command = "\x1b".repeat(4096);
    let out = daemon
        .cmd()
        .args(["event", "cmd-start", "session", "/tmp", &command])
        .output()
        .unwrap();
    assert!(out.status.success());
    let id = String::from_utf8(out.stdout).unwrap();
    daemon
        .cmd()
        .args(["event", "cmd-end", id.trim(), "7", "42"])
        .assert()
        .success();
    let db = rusqlite::Connection::open(daemon.socket_dir().join("commands.db")).unwrap();
    wait_until("oversized command and corresponding end", 8, || {
        db.query_row(
            "SELECT cmd, exit_status FROM commands WHERE id = ?1",
            [id.trim()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?)),
        )
        .is_ok_and(|(cmd, exit)| cmd == command && exit == 7)
    });
}
