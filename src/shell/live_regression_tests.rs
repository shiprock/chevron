//! Executable regressions against the generated Zsh functions. Only external
//! rendering and ZLE UI operations are stubbed; filtering and lifecycle logic
//! are the production code.
use std::process::Command;

fn function(name: &str) -> String {
    let script = super::init_zsh();
    let start = script.find(&format!("{name}() {{")).unwrap();
    let end = start + script[start..].find("\n}\n").unwrap() + 3;
    script[start..end].to_string()
}

fn live_functions() -> String {
    [
        "_chevron_live_callback",
        "_chevron_live_flush",
        "_chevron_live_render",
    ]
    .into_iter()
    .map(function)
    .collect::<Vec<_>>()
    .join("\n")
}

fn zsh(script: &str, cwd: &std::path::Path) -> String {
    let output = Command::new("zsh")
        .args(["-f", "-c", script])
        .current_dir(cwd)
        .env_remove("TMUX")
        .output()
        .expect("regression requires zsh");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn older_async_render_cannot_overwrite_new_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let script = format!(
        "{}\n{}\n{}",
        function("_chevron_start_async"),
        function("_chevron_async_callback"),
        r#"
zle() { :; }
chevron() { print -r -- "generation-$_chevron_async_request_id"; }
_chevron_make_prompt() { REPLY=$1; }
_chevron_async_gen=1
_chevron_start_async 0 0 0
oldfd=$_chevron_async_fd
_chevron_async_gen=2
_chevron_start_async 0 0 0
newfd=$_chevron_async_fd
# Deliver completions in reverse order deterministically, without sleeps.
_chevron_async_callback $newfd
print -r -- "$PROMPT"
_chevron_async_callback $oldfd
print -r -- "$PROMPT"
"#
    );
    assert_eq!(zsh(&script, tmp.path()), "generation-2\ngeneration-2\n");
    // Live updates can overlap without a new precmd cycle as well.
    let same_cycle = script.replace("_chevron_async_gen=2", "_chevron_async_gen=1");
    assert_eq!(zsh(&same_cycle, tmp.path()), "generation-2\ngeneration-2\n");
}

#[test]
fn live_event_cwd_preserves_literal_backslash() {
    let tmp = tempfile::tempdir().unwrap();
    // Positive control rules out a broken harness or ordinary percent decoding.
    for name in [
        "repo withspace",
        r"repo\name withspace",
        "repo%name",
        "repo\n",
    ] {
        let cwd = tmp.path().join(name);
        std::fs::create_dir(&cwd).unwrap();
        let script = format!(
            "{}\n{}",
            live_functions(),
            r#"
_chevron_start_async() { print RENDER; }
EPOCHREALTIME=10
CHEVRON_LIVE_SCOPE=cwd
# The protocol leaves literal backslashes intact and encodes spaces.
wire=${PWD:A}
wire=${wire//\%/%25}
wire=${wire// /%20}
wire=${wire//$'\n'/%0A}
exec 3< <(print -r -- "EVENT cwd=$wire")
_chevron_live_callback 3
# A filtered event returns nonzero; assert observable render, not exit status.
:
"#
        );
        assert_eq!(zsh(&script, &cwd), "RENDER\n", "cwd={name:?}");
    }
}

#[test]
fn live_burst_eventually_renders_final_state() {
    let tmp = tempfile::tempdir().unwrap();
    let mut script = live_functions();
    script.push_str(
        r#"
# Deterministic event-loop harness: record timer registration, then deliver
# its readiness after the burst. Rendering completes synchronously here.
zle() { if [[ $1 == -F && -n $3 ]]; then timer_fd=$2; timer_callback=$3; fi; }
sleep() { :; }
_chevron_start_async() { rendered=$state; (( renders++ )); }
CHEVRON_LIVE_SCOPE=all
CHEVRON_LIVE=1
state=initial
renders=0
EPOCHREALTIME=10
exec 3< <(print -r -- 'EVENT topic=cmd cwd=/repo')
_chevron_live_callback 3
print -r -- "first:$rendered"
EPOCHREALTIME=10.05
state=intermediate
exec 4< <(print -r -- 'EVENT topic=git cwd=/repo')
_chevron_live_callback 4
state=final
exec 5< <(print -r -- 'EVENT topic=cmd cwd=/repo')
_chevron_live_callback 5
EPOCHREALTIME=10.15
if [[ -n $timer_callback ]]; then "$timer_callback" "$timer_fd"; fi
print -r -- "last:$rendered renders:$renders"
"#,
    );
    assert_eq!(
        zsh(&script, tmp.path()),
        "first:initial\nlast:final renders:2\n"
    );
}

#[test]
fn stopping_live_cancels_trailing_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let script = format!(
        "{}\n{}\n{}",
        live_functions(),
        function("_chevron_stop_live"),
        r#"
zle() { :; }
sleep() { :; }
_chevron_start_async() { print UNEXPECTED_RENDER; }
CHEVRON_LIVE=1
CHEVRON_LIVE_SCOPE=all
_chevron_live_last_ms=10000
EPOCHREALTIME=10.05
exec 3< <(print -r -- 'EVENT cwd=/repo')
_chevron_live_callback 3
old_timer=$_chevron_live_timer_fd
[[ -n $old_timer ]] || exit 2
_chevron_stop_live
[[ -z $_chevron_live_timer_fd ]] || exit 3
# A callback already queued by ZLE must also become harmless.
_chevron_live_flush "$old_timer"
print STOPPED
"#
    );
    assert_eq!(zsh(&script, tmp.path()), "STOPPED\n");
}

#[test]
fn regression_bash_prompt_text_is_literal() {
    use std::io::Write;
    use std::process::Stdio;
    for promptvars in ["-s", "-u"] {
        let tmp = tempfile::tempdir().unwrap();
        let rc = tmp.path().join("bashrc");
        std::fs::write(
            &rc,
            format!(
                "shopt {promptvars} promptvars\nchevron() {{ printf '%s' \"$TEST_PROMPT\"; }}\n{}",
                super::init_bash()
            ),
        )
        .unwrap();
        let literal = "$(touch MARKER) `touch BACKTICK` $HOME \\u";
        let mut child = Command::new("bash")
            .args(["--noprofile", "--rcfile"])
            .arg(&rc)
            .arg("-i")
            .current_dir(tmp.path())
            .env("TEST_PROMPT", literal)
            .env("CHEVRON_HISTORY", "0")
            .env("CHEVRON_TRANSIENT", "0")
            .env("CHEVRON_OSC133", "0")
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(
            !tmp.path().join("MARKER").exists(),
            "prompt executed command substitution"
        );
        assert!(
            !tmp.path().join("BACKTICK").exists(),
            "prompt executed backticks"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(literal),
            "literal prompt was expanded: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// `$!` is not set by `exec {fd}< <(...)`, so the subscriber "pid" was
/// really the user's latest background job — killed on the next cd —
/// while the real subscriber was never stopped.
#[test]
fn stopping_live_kills_the_subscriber_not_the_users_background_job() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let stub = tmp.path().join("chevron");
    std::fs::write(&stub, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = format!(
        "{}\n{}\n{}",
        function("_chevron_stop_live"),
        function("_chevron_refresh_live"),
        r#"
zle() { :; }
path=($PWD $path)
sleep 30 &
bg=$!
CHEVRON_LIVE=1
_chevron_refresh_live
sub=$_chevron_live_pid
[[ -n "$sub" && "$sub" != "$bg" ]] && kill -0 "$sub" && print subscriber-tracked
_chevron_stop_live
kill -0 "$bg" 2>/dev/null && print job-survived
for _ in {1..50}; do kill -0 "$sub" 2>/dev/null || break; sleep 0.02; done
kill -0 "$sub" 2>/dev/null || print subscriber-stopped
kill "$bg"
"#
    );
    assert_eq!(
        zsh(&script, tmp.path()),
        "subscriber-tracked\njob-survived\nsubscriber-stopped\n"
    );
}

/// A directory or branch named `$(...)` reaches the rendered prompt
/// text verbatim; with `PROMPT_SUBST` set, zsh must print it, not run it.
#[test]
fn prompt_text_is_not_executed_under_prompt_subst() {
    let tmp = tempfile::tempdir().unwrap();
    let script = format!(
        "{}\n{}",
        function("_chevron_make_prompt"),
        r#"
CHEVRON_OSC133=0
for opt in prompt_subst no_prompt_subst; do
    setopt $opt
    _chevron_make_prompt '%F{red}$(print INJECTED >&2; print ran)`print ran`${HOME:+ran}%f 100%%'
    PROMPT=$REPLY
    print -r -- "${(%%)PROMPT}"
done
"#
    );
    let shown =
        "\u{1b}[31m$(print INJECTED >&2; print ran)`print ran`${HOME:+ran}\u{1b}[39m 100% \n";
    assert_eq!(zsh(&script, tmp.path()), format!("{shown}{shown}"));
}

/// Drive an interactive bash through the generated init script with a
/// stub `chevron` that logs its argv to `$LOG`, feeding `input` on
/// stdin. Returns (stdout, stderr, log); log fields end in `\x1f`.
fn bash_session(rc_before: &str, input: &str, env: &[(&str, &str)]) -> (String, String, String) {
    use std::io::Write;
    use std::process::Stdio;
    let tmp = tempfile::tempdir().unwrap();
    let rc = tmp.path().join("bashrc");
    let log = tmp.path().join("chevron.log");
    std::fs::write(
        &rc,
        format!(
            "HISTFILE=\nset -o history\n{rc_before}\n\
             chevron() {{ printf '%s\\037' \"$@\" >> \"$LOG\"; printf '\\n' >> \"$LOG\"; \
             [[ $1 == event && $2 != cmd-end ]] && printf 'ID%s' \"$RANDOM\"; return 0; }}\n{}",
            super::init_bash()
        ),
    )
    .unwrap();
    let mut cmd = Command::new("bash");
    cmd.args(["--noprofile", "--rcfile"])
        .arg(&rc)
        .arg("-i")
        .current_dir(tmp.path())
        .env("LOG", &log)
        .env("CHEVRON_TRANSIENT_DURATION_MS", "1000")
        .env_remove("TMUX")
        .env_remove("HISTCONTROL")
        .env_remove("HISTIGNORE")
        .env_remove("PROMPT_COMMAND")
        .env_remove("LC_ALL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        std::fs::read_to_string(&log).unwrap_or_default(),
    )
}

fn logged<'a>(log: &'a str, prefix: &str) -> Vec<&'a str> {
    log.lines().filter(|l| l.starts_with(prefix)).collect()
}

/// The DEBUG trap inherits a compound command's redirections; printing
/// OSC 133 C from it wrote the marker into the user's files and pipes.
#[test]
fn bash_osc133_never_lands_in_redirected_output() {
    let (stdout, _, _) = bash_session(
        "",
        "for i in 1 2; do echo $i; done > out.txt\n\
         { echo a; echo b; } | cat > out2.txt\n\
         v=$(for i in 1 2; do echo $i; done)\n\
         printf 'v=%q\\n' \"$v\"\ncat -v out.txt out2.txt\nexit\n",
        &[],
    );
    assert!(stdout.contains("v=$'1\\n2'\n"), "stdout: {stdout:?}");
    assert!(stdout.contains("1\n2\na\nb\n"), "stdout: {stdout:?}");
}

/// The trap ran as a command of its own, leaving `$_` naming it.
#[test]
fn bash_preexec_preserves_dollar_underscore() {
    let (stdout, stderr, _) = bash_session(
        "",
        "mkdir -p some/dir && cd $_ && echo \"in=${PWD##*/}\"\n\
         echo foo bar\necho \"last=$_\"\nexit\n",
        &[],
    );
    assert!(stdout.contains("in=dir\n"), "stdout: {stdout:?} {stderr:?}");
    assert!(stdout.contains("last=bar\n"), "stdout: {stdout:?}");
}

/// Preexec must fire once per accepted line and for nothing else: not
/// for the init script's own tail, an empty Enter, or commands that
/// `PROMPT_COMMAND` runs after the prompt hook (which used to start the
/// clock at prompt time, bill the idle wait to the next command, and
/// record `history -a` in place of what the user ran).
#[test]
fn bash_preexec_fires_only_for_the_users_command_line() {
    let (stdout, _, log) = bash_session(
        "PROMPT_COMMAND='history -a'",
        "\n\nsleep 1.2; true\necho one | cat\nexit\n",
        &[],
    );
    let starts: Vec<String> = logged(&log, "event\x1fcmd-start\x1f")
        .iter()
        .map(|l| l.split('\x1f').nth(4).unwrap().to_string())
        .collect();
    assert_eq!(
        starts,
        ["sleep 1.2; true", "echo one | cat", "exit"],
        "log:\n{log}"
    );
    // One duration tag, for the slow line; the `echo` after it is fast
    // even though bash sat at the prompt in between.
    assert_eq!(
        stdout.matches("\x1b[2m 1.").count(),
        1,
        "stdout: {stdout:?}"
    );
    let durations: Vec<u64> = logged(&log, "prompt\x1f")
        .iter()
        .map(|l| l.split('\x1f').nth(3).unwrap().parse().unwrap())
        .collect();
    assert_eq!(
        durations.iter().filter(|d| **d >= 1000).count(),
        1,
        "{durations:?}"
    );
    // The earlier PROMPT_COMMAND still runs.
    assert!(stdout.is_empty() || !stdout.contains("command not found"));
}

/// A leading space opts a command out of history (the ignorespace
/// convention). `$BASH_COMMAND` never carries that space, so the old
/// check could not see it.
#[test]
fn bash_leading_space_commands_are_not_recorded() {
    for histcontrol in ["", "ignorespace", "ignoreboth"] {
        let (_, _, log) = bash_session(
            "",
            "echo public\n echo secret\necho public\nexit\n",
            &[("HISTCONTROL", histcontrol)],
        );
        assert!(!log.contains("secret"), "HISTCONTROL={histcontrol}\n{log}");
        assert_eq!(
            logged(&log, "event\x1fcmd-start\x1f")
                .iter()
                .filter(|l| l.contains("\x1fecho public\x1f"))
                .count(),
            2,
            "HISTCONTROL={histcontrol}: a repeated command is still recorded\n{log}"
        );
    }
}

/// `$EPOCHREALTIME` uses the locale's radix character; interpolating it
/// into an awk program broke every prompt under a comma-decimal locale.
/// `set -u` must not trip on the hooks' own state variables either.
#[test]
fn bash_hooks_survive_comma_locales_and_nounset() {
    let (_, stderr, log) = bash_session(
        "set -u",
        "true\nexit\n",
        &[("LC_ALL", "de_DE.UTF-8"), ("LC_NUMERIC", "de_DE.UTF-8")],
    );
    assert!(!stderr.contains("awk"), "stderr: {stderr}");
    assert!(!stderr.contains("unbound variable"), "stderr: {stderr}");
    for line in logged(&log, "prompt\x1f") {
        assert_eq!(line.split('\x1f').count(), 6, "prompt argv shifted: {line}");
    }
}

/// Hooks installed before chevron's init (direnv, `history -a`) keep
/// running, for both the string and the bash 5.1 array form.
#[test]
fn bash_keeps_an_existing_prompt_command() {
    for before in [
        "PROMPT_COMMAND='echo kept-hook'",
        "PROMPT_COMMAND=('echo kept-hook')",
    ] {
        let (stdout, _, log) = bash_session(before, "exit\n", &[]);
        assert!(stdout.contains("kept-hook"), "{before}: {stdout:?}");
        assert!(!logged(&log, "prompt\x1f").is_empty(), "{before}: {log}");
    }
}
