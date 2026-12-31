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
fn reconnect_supersedes_an_inflight_render_in_the_same_prompt_cycle() {
    let tmp = tempfile::tempdir().unwrap();
    let script = format!(
        "{}\n{}\n{}\n{}",
        live_functions(),
        function("_chevron_start_async"),
        function("_chevron_async_callback"),
        r#"
zle() { :; }
chevron() { print -r -- "render-$_chevron_async_request_id"; }
_chevron_make_prompt() { REPLY=$1; }
_chevron_async_gen=1
PROMPT=original
_chevron_start_async 0 0 0
oldfd=$_chevron_async_fd
exec 3< <(print -r -- RECONNECTED)
_chevron_live_callback 3
newfd=$_chevron_async_fd
_chevron_async_callback "$oldfd"
print -r -- "$PROMPT"
_chevron_async_callback "$newfd"
print -r -- "$PROMPT"
"#
    );
    assert_eq!(zsh(&script, tmp.path()), "original\nrender-2\n");
}

#[test]
fn live_heartbeat_requests_a_redraw() {
    let tmp = tempfile::tempdir().unwrap();
    let script = format!(
        "{}\n{}",
        live_functions(),
        r"
_chevron_start_async() { print RENDER; }
EPOCHREALTIME=10
exec 3< <(print -r -- 'PING 1000')
_chevron_live_callback 3
"
    );
    assert_eq!(zsh(&script, tmp.path()), "RENDER\n");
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
    for (bash, promptvars) in bashes()
        .iter()
        .flat_map(|(bash, _)| [(bash, "-s"), (bash, "-u")])
    {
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
        let mut child = Command::new(bash)
            .args(["--noprofile", "--rcfile"])
            .arg(&rc)
            .arg("-i")
            .current_dir(tmp.path())
            .env(
                "TEST_PROMPT",
                crate::color::bash_wrap_escapes(&format!("\x1b[34m{literal}\x1b[0m")),
            )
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
        assert!(output.status.success(), "{bash} promptvars {promptvars}");
        assert!(
            !output.stderr.iter().any(|b| matches!(b, 1 | 2)),
            "Readline width marker leaked on {bash} promptvars {promptvars}: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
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

/// (major, minor) of a bash binary.
type BashVersion = (u32, u32);

/// PS0 — the hook that arms preexec at the moment a line is accepted.
const BASH_PS0: BashVersion = (4, 4);
/// `EPOCHREALTIME` — the only clock the hooks can read without forking.
const BASH_CLOCK: BashVersion = (5, 0);

/// Every distinct bash this machine offers: the one on PATH, and the
/// system one. macOS still ships 3.2 as /bin/bash — what `bash` means
/// on CI's macOS runners — and an init script that had only ever met a
/// current bash locally shipped a syntax error there.
fn bashes() -> Vec<(String, BashVersion)> {
    let mut found: Vec<(String, BashVersion)> = Vec::new();
    for bash in ["bash", "/bin/bash"] {
        let Ok(output) = Command::new(bash)
            .args(["-c", "echo \"${BASH_VERSINFO[0]} ${BASH_VERSINFO[1]}\""])
            .output()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let mut parts = text.split_whitespace().map(|n| n.parse().unwrap());
        let version = (parts.next().unwrap(), parts.next().unwrap());
        if found.iter().all(|(_, seen)| *seen != version) {
            found.push((bash.to_string(), version));
        }
    }
    assert!(!found.is_empty(), "regression requires bash");
    found
}

/// Drive an interactive bash through the generated init script with a
/// stub `chevron` that logs its argv to `$LOG`, feeding `input` on
/// stdin. Returns (stdout, stderr, log); log fields end in `\x1f`.
///
/// The stub forks for `cmd-end`, as the real binary is a process of
/// its own: bash 3.2 then has a dead child in its job table while the
/// prompt hook counts jobs.
fn bash_session(
    bash: &str,
    rc_before: &str,
    input: &str,
    env: &[(&str, &str)],
) -> (String, String, String) {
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
             [[ $1 == event && $2 != cmd-end ]] && printf 'ID%s' \"$RANDOM\"; \
             [[ $2 == cmd-end ]] && /bin/sh -c :; return 0; }}\n{}",
            super::init_bash()
        ),
    )
    .unwrap();
    let mut cmd = Command::new(bash);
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

/// Command text of every `cmd-start` the hooks published, in order.
fn started(log: &str) -> Vec<&str> {
    logged(log, "event\x1fcmd-start\x1f")
        .iter()
        .map(|l| l.split('\x1f').nth(4).unwrap())
        .collect()
}

/// One field of every `chevron prompt 20 <exit> <duration> <jobs>` call.
fn prompt_field(log: &str, index: usize) -> Vec<u64> {
    logged(log, "prompt\x1f")
        .iter()
        .map(|l| l.split('\x1f').nth(index).unwrap().parse().unwrap())
        .collect()
}

/// The DEBUG trap inherits a compound command's redirections; printing
/// OSC 133 C from it wrote the marker into the user's files and pipes.
#[test]
fn bash_osc133_never_lands_in_redirected_output() {
    for (bash, _) in bashes() {
        let (stdout, _, _) = bash_session(
            &bash,
            "",
            "for i in 1 2; do echo $i; done > out.txt\n\
             { echo a; echo b; } | cat > out2.txt\n\
             v=$(for i in 1 2; do echo $i; done)\n\
             printf 'v=%q\\n' \"$v\"\ncat -v out.txt out2.txt\nexit\n",
            &[],
        );
        assert!(stdout.contains("v=$'1\\n2'\n"), "{bash}: {stdout:?}");
        assert!(stdout.contains("1\n2\na\nb\n"), "{bash}: {stdout:?}");
    }
}

/// The trap ran as a command of its own, leaving `$_` naming it.
#[test]
fn bash_preexec_preserves_dollar_underscore() {
    for (bash, _) in bashes() {
        let (stdout, stderr, _) = bash_session(
            &bash,
            "",
            "mkdir -p some/dir && cd $_ && echo \"in=${PWD##*/}\"\n\
             echo foo bar\necho \"last=$_\"\nexit\n",
            &[],
        );
        assert!(stdout.contains("in=dir\n"), "{bash}: {stdout:?} {stderr:?}");
        assert!(stdout.contains("last=bar\n"), "{bash}: {stdout:?}");
    }
}

/// Preexec must fire once per accepted line and for nothing else: not
/// for the init script's own tail, an empty Enter, or commands that
/// `PROMPT_COMMAND` runs after the prompt hook (which used to start the
/// clock at prompt time, bill the idle wait to the next command, and
/// record `history -a` in place of what the user ran).
#[test]
fn bash_preexec_fires_only_for_the_users_command_line() {
    for (bash, version) in bashes() {
        let (stdout, _, log) = bash_session(
            &bash,
            "PROMPT_COMMAND='history -a'",
            "\n\nsleep 1.2; true\necho one | cat\nexit\n",
            &[],
        );
        assert_eq!(
            started(&log),
            ["sleep 1.2; true", "echo one | cat", "exit"],
            "{bash}:\n{log}"
        );
        // One duration tag, for the slow line; the `echo` after it is
        // fast even though bash sat at the prompt in between. No clock,
        // no durations at all.
        let slow = usize::from(version >= BASH_CLOCK);
        assert_eq!(
            stdout.matches("\x1b[2m 1.").count(),
            slow,
            "{bash}: {stdout:?}"
        );
        let durations = prompt_field(&log, 3);
        assert_eq!(
            durations.iter().filter(|d| **d >= 1000).count(),
            slow,
            "{bash}: {durations:?}"
        );
        // The earlier PROMPT_COMMAND still runs.
        assert!(!stdout.contains("command not found"), "{bash}: {stdout:?}");
    }
}

/// A leading space opts a command out of history (the ignorespace
/// convention). `$BASH_COMMAND` never carries that space, so the old
/// check could not see it.
#[test]
fn bash_leading_space_commands_are_not_recorded() {
    for (bash, histcontrol) in bashes()
        .iter()
        .flat_map(|(bash, _)| ["", "ignorespace", "ignoreboth"].map(|h| (bash, h)))
    {
        let (_, _, log) = bash_session(
            bash,
            "",
            "echo public\n echo secret\necho public\nexit\n",
            &[("HISTCONTROL", histcontrol)],
        );
        assert!(
            !log.contains("secret"),
            "{bash} HISTCONTROL={histcontrol}\n{log}"
        );
        let expected = if histcontrol == "ignoreboth" {
            vec!["echo public", "exit"]
        } else {
            vec!["echo public", "echo public", "exit"]
        };
        assert_eq!(
            started(&log),
            expected,
            "{bash} HISTCONTROL={histcontrol}\n{log}"
        );
    }
}

#[test]
fn bash_ambiguous_history_does_not_reuse_the_previous_entry() {
    let mut failures = Vec::new();
    for (bash, _) in bashes() {
        for rc in ["", "shopt -u promptvars"] {
            for (control, ignore, repeat, expected_count) in [
                ("ignoreboth", "", " echo public", 1),
                ("ignoreboth", "", "echo public", 1),
                ("ignoredups:ignorespace", "", " echo public", 1),
                (
                    "ignoredups",
                    "echo public;*",
                    "echo public; echo private",
                    1,
                ),
                ("ignoredups", "", " echo public", 1),
                ("ignoredups", "", "echo public", 2),
                ("erasedups", "", "echo public", 2),
                ("erasedups:ignorespace", "", " echo public", 1),
            ] {
                let (_, _, log) = bash_session(
                    &bash,
                    rc,
                    &format!("echo public\n{repeat}\n"),
                    &[("HISTCONTROL", control), ("HISTIGNORE", ignore)],
                );
                let commands = started(&log);
                if commands.len() != expected_count || commands.iter().any(|&s| s != "echo public")
                {
                    failures.push(format!(
                        "{bash} rc={rc:?} HISTCONTROL={control} HISTIGNORE={ignore:?} input={repeat:?} recorded {commands:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `$EPOCHREALTIME` uses the locale's radix character; interpolating it
/// into an awk program broke every prompt under a comma-decimal locale.
/// `set -u` must not trip on the hooks' own state variables either.
#[test]
fn bash_hooks_survive_comma_locales_and_nounset() {
    for (bash, _) in bashes() {
        let (_, stderr, log) = bash_session(
            &bash,
            "set -u",
            "true\n(true)\nexit\n",
            &[("LC_ALL", "de_DE.UTF-8"), ("LC_NUMERIC", "de_DE.UTF-8")],
        );
        assert!(!stderr.contains("awk"), "{bash}: {stderr}");
        assert!(!stderr.contains("unbound variable"), "{bash}: {stderr}");
        let prompts = logged(&log, "prompt\x1f");
        assert!(!prompts.is_empty(), "{bash}: {log}");
        for line in prompts {
            assert_eq!(line.split('\x1f').count(), 6, "prompt argv shifted: {line}");
        }
    }
}

/// Hooks installed before chevron's init (direnv, `history -a`) keep
/// running, for both the string and the bash 5.1 array form.
#[test]
fn bash_keeps_an_existing_prompt_command() {
    for (bash, before) in bashes().iter().flat_map(|(bash, _)| {
        [
            "PROMPT_COMMAND='echo kept-hook'",
            "PROMPT_COMMAND='echo kept-hook;'",
            "PROMPT_COMMAND=('echo kept-hook')",
            "PROMPT_COMMAND=('echo kept-hook' 'echo second-hook')",
        ]
        .map(|before| (bash, before))
    }) {
        let (stdout, stderr, log) = bash_session(bash, before, "echo typed\nexit\n", &[]);
        assert!(stdout.contains("kept-hook"), "{bash} {before}: {stdout:?}");
        assert!(
            !stderr.contains("syntax error"),
            "{bash} {before}: {stderr}"
        );
        assert!(
            !logged(&log, "prompt\x1f").is_empty(),
            "{bash} {before}: {log}"
        );
        // The hooks are not mistaken for the user's command.
        assert_eq!(started(&log), ["echo typed", "exit"], "{bash} {before}");
    }
}

/// One construct from a newer bash (`;;&`) made the whole init a syntax
/// error under bash 3.2: no hooks, no prompt, an error at every login.
#[test]
fn bash_init_runs_under_every_available_bash() {
    for (bash, version) in bashes() {
        let (stdout, stderr, log) = bash_session(&bash, "", "echo typed\nexit\n", &[]);
        assert!(!stderr.contains("syntax error"), "{bash}: {stderr}");
        assert!(stdout.contains("typed\n"), "{bash}: {stdout:?}");
        assert_eq!(started(&log), ["echo typed", "exit"], "{bash}:\n{log}");
        assert!(!logged(&log, "prompt\x1f").is_empty(), "{bash}:\n{log}");
        // OSC 133 C needs PS0, which also keeps it out of redirections.
        assert_eq!(
            stderr.contains("\x1b]133;C\x07") || stdout.contains("\x1b]133;C\x07"),
            version >= BASH_PS0,
            "{bash}: {stdout:?} {stderr:?}"
        );
    }
}

/// The DEBUG trap is not inherited by a subshell, and a function
/// definition runs no command: for such a line the trap first fired at
/// the next prompt hook, so the line got no history row and no duration.
#[test]
fn bash_records_lines_that_run_no_command_in_the_shell_itself() {
    for (bash, version) in bashes() {
        if version < BASH_PS0 {
            continue;
        }
        let (stdout, _, log) = bash_session(
            &bash,
            "",
            "(sleep 1.2; echo sub)\n\nf() { :; }\n(exit 3)\ntrue\nexit\n",
            &[],
        );
        assert_eq!(
            started(&log),
            [
                "(sleep 1.2; echo sub)",
                "f() { :; }",
                "(exit 3)",
                "true",
                "exit"
            ],
            "{bash}:\n{log}"
        );
        let ends: Vec<Vec<&str>> = logged(&log, "event\x1fcmd-end\x1f")
            .iter()
            .map(|l| l.split('\x1f').skip(3).take(2).collect())
            .collect();
        assert_eq!(ends.len(), 4, "{bash}:\n{log}");
        assert_eq!(ends[2][0], "3", "exit status of `(exit 3)`: {ends:?}");
        if version >= BASH_CLOCK {
            let slow: u64 = ends[0][1].parse().unwrap();
            assert!((1200..3000).contains(&slow), "{bash}: {ends:?}");
            let fast: u64 = ends[2][1].parse().unwrap();
            assert!(fast < 1000, "{bash}: {ends:?}");
            let label = format!("\x1b[2m {}.{}s\x1b[0m", slow / 1000, slow % 1000 / 100);
            assert!(stdout.contains(&label), "{bash}: {stdout:?}");
            assert_eq!(stdout.matches("\x1b[2m ").count(), 1, "{bash}: {stdout:?}");
        }
    }
}

/// With only `ignoredups`, an unsaved line repeats the last entry.
/// Reuse the full history text for aliases and compound commands.
#[test]
fn bash_repeated_lines_are_recorded_whatever_their_shape() {
    for (bash, _) in bashes() {
        let lines = [
            "ll",
            "if true; then echo x; fi",
            "echo   spaced   >/dev/null",
            "while false; do :; done",
            "! false",
        ];
        let mut input = String::new();
        for line in lines {
            input.extend([line, "\n", line, "\n"]);
        }
        // Hidden lines stay hidden, alias or not.
        input.push_str(" ll\n echo hidden\nexit\n");
        let (_, _, log) = bash_session(
            &bash,
            "alias ll='ls -d .'\nalias ls='ls -d'",
            &input,
            &[("HISTCONTROL", "ignoredups")],
        );
        let mut expected: Vec<&str> = lines.iter().flat_map(|line| [*line, *line]).collect();
        expected.push("exit");
        assert_eq!(started(&log), expected, "{bash}:\n{log}");
    }
}

/// Bash loads HISTFILE only after the rc files: a "last history entry"
/// noted during init was empty, so the first unsaved line of a session
/// was taken for new — and recorded as whatever the history file ended
/// with.
#[test]
fn bash_first_hidden_line_is_not_recorded_as_the_history_files_last_entry() {
    for (bash, _) in bashes() {
        let (_, _, log) = bash_session(
            &bash,
            "printf 'make all\\n' > hist\nHISTFILE=$PWD/hist",
            " echo hidden\necho shown\nexit\n",
            &[("HISTCONTROL", "ignoreboth")],
        );
        assert_eq!(started(&log), ["echo shown", "exit"], "{bash}:\n{log}");
    }
}

#[test]
fn bash_without_promptvars_keeps_ps0_literal_and_single_across_reinit() {
    for (bash, version) in bashes() {
        let (out, err, _) = bash_session(
            &bash,
            "shopt -u promptvars\nPS0='user-ps0>'",
            "eval \"$REINIT\"\necho typed\nshopt -s promptvars\nexit\n",
            &[("REINIT", &super::init_bash()), ("CHEVRON_OSC133", "1")],
        );
        let display = format!("{out}{err}");
        assert!(!display.contains("_chevron_arm["), "{bash}: {display:?}");
        let accepted = if version >= BASH_PS0 { 4 } else { 0 };
        assert_eq!(
            display.matches("user-ps0>").count(),
            accepted,
            "{bash}: {display:?}"
        );
        assert_eq!(
            display.matches("\x1b]133;C\x07").count(),
            accepted,
            "{bash}: {display:?}"
        );
    }
}

#[test]
fn bash_without_promptvars_skips_history_added_by_an_earlier_prompt_hook() {
    for (bash, _) in bashes() {
        let (_, _, log) = bash_session(
            &bash,
            "shopt -u promptvars\nPROMPT_COMMAND='if [[ -z $seeded ]]; then history -s echo imported; seeded=1; fi'",
            " echo hidden\necho visible\n",
            &[("HISTCONTROL", "ignoreboth")],
        );
        assert_eq!(started(&log), ["echo visible"], "{bash}:\n{log}");
    }
}

/// Without promptvars PS0 never expands, and the arm set inside the
/// prompt hook went to the next `PROMPT_COMMAND` hook instead of the
/// user's command: nothing was recorded or timed, ever.
#[test]
fn bash_without_promptvars_still_records_past_other_prompt_hooks() {
    for (bash, version) in bashes() {
        let (_, _, log) = bash_session(
            &bash,
            "shopt -u promptvars\nPROMPT_COMMAND='history -a'",
            "echo one\n\nsleep 1.2\nexit\n",
            &[],
        );
        assert_eq!(
            started(&log),
            ["echo one", "sleep 1.2", "exit"],
            "{bash}:\n{log}"
        );
        let durations = prompt_field(&log, 3);
        assert_eq!(
            durations.iter().filter(|d| **d >= 1000).count(),
            usize::from(version >= BASH_CLOCK),
            "{bash}: {durations:?}"
        );
    }
}

/// `jobs -p` lists every job bash still remembers — on 3.2 that
/// includes the foreground `chevron event cmd-end` that exited a moment
/// earlier, so the prompt showed one background job after every command.
#[test]
fn bash_prompt_counts_only_live_jobs() {
    for (bash, _) in bashes() {
        let (_, _, log) = bash_session(
            &bash,
            "IFS=,",
            "true\nls -d . >/dev/null\nsleep 30 &\nsleep 30 &\ntrue\nkill %1 %2\nwait\ntrue\nexit\n",
            &[],
        );
        // Prompts: initial, true, ls, sleep &, sleep &, true — then the
        // kill, whose prompt races the jobs' deaths — wait, true.
        let jobs = prompt_field(&log, 4);
        assert_eq!(jobs.len(), 9, "{bash}:\n{log}");
        assert_eq!(jobs[..6], [0, 0, 0, 1, 2, 2], "{bash}:\n{log}");
        assert_eq!(jobs[7..], [0, 0], "{bash}:\n{log}");
    }
}

/// `fish_prompt` read `$status` after an `if` whose condition was
/// false — which resets it — so every prompt was rendered as exit 0.
/// Skips loudly without fish (none in CI or the nix sandbox); the
/// statement order is pinned for those by `fish_prompt_reads_status_first`.
#[test]
fn fish_prompt_reports_the_last_exit_status() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let stub = tmp.path().join("chevron");
    std::fs::write(
        &stub,
        "#!/bin/sh\n[ \"$1\" = prompt ] && echo \"$*\" >> \"$LOG\"\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let init = tmp.path().join("init.fish");
    std::fs::write(&init, super::init_fish()).unwrap();
    let log = tmp.path().join("chevron.log");
    let output = Command::new("fish")
        .args(["--no-config", "-c"])
        .arg(
            "source init.fish\n\
             false\nfish_prompt >/dev/null\n\
             true\nfish_prompt >/dev/null\n\
             sh -c 'exit 7'\nfish_prompt >/dev/null\n",
        )
        .current_dir(tmp.path())
        .env("PATH", {
            let mut dirs = vec![tmp.path().to_path_buf()];
            dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
            std::env::join_paths(dirs).unwrap()
        })
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .env("LOG", &log)
        .env("CHEVRON_OSC133", "0")
        .env_remove("TMUX")
        .output();
    let Ok(output) = output else {
        eprintln!("SKIPPED: fish_prompt_reports_the_last_exit_status requires fish on PATH");
        return;
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "prompt 20 1 0 0\nprompt 20 0 0 0\nprompt 20 7 0 0\n",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The title helper's definition in a generated script: a POSIX-style
/// `name() {` body for zsh and Bash, a `function name` block for fish.
fn defined(script: &str, name: &str) -> String {
    let (head, tail) = if script.contains(&format!("function {name}\n")) {
        (format!("function {name}\n"), "\nend\n")
    } else {
        (format!("{name}() {{"), "\n}\n")
    };
    let start = script.find(&head).unwrap();
    let end = start + script[start..].find(tail).unwrap() + tail.len();
    script[start..end].to_string()
}

/// tmux calls the title helper makes for the titles `x;y;` and `plain`,
/// one line per call with the arguments joined by `|`. A stub `tmux`
/// answers `show-options` with no priority title.
const TITLE_CALLS: &str = r"set-option|-p|-t|%7|@custom_title||;|set-option|-p|-t|%7|@dir_title|x;y\;|;|rename-window|-t|%7|x;y\;
set-option|-p|-t|%7|@custom_title||;|set-option|-p|-t|%7|@dir_title|plain|;|rename-window|-t|%7|plain
";

/// Each shell's title helper targets its own pane and passes a title that
/// ends in `;` as `\;`: tmux reads an argument that ends in `;` as a
/// command separator and drops the `;` (chevron-rhn).
#[test]
fn tmux_title_helper_targets_the_pane_and_keeps_a_trailing_semicolon() {
    let stub = "tmux() { [[ $1 == show-options ]] && return 0; local IFS='|'; printf '%s\\n' \"$*\"; }\n\
                TMUX_PANE=%7\n\
                _chevron_set_tmux_title 'x;y;'\n\
                _chevron_set_tmux_title plain\n";
    let tmp = tempfile::tempdir().unwrap();
    let zsh_script = format!(
        "{}\n{stub}",
        defined(&super::init_zsh(), "_chevron_set_tmux_title")
    );
    assert_eq!(zsh(&zsh_script, tmp.path()), TITLE_CALLS, "zsh");
    let bash_script = format!(
        "{}\n{stub}",
        defined(&super::init_bash(), "_chevron_set_tmux_title")
    );
    for (bash, _) in bashes() {
        let output = Command::new(&bash)
            .args(["--noprofile", "--norc", "-c", &bash_script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{bash}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            TITLE_CALLS,
            "{bash}"
        );
    }
    let fish_script = format!(
        "{}\nfunction tmux\n    test \"$argv[1]\" = show-options; and return 0\n    string join '|' -- $argv\nend\n\
         set TMUX_PANE %7\n_chevron_set_tmux_title 'x;y;'\n_chevron_set_tmux_title plain\n",
        defined(&super::init_fish(), "_chevron_set_tmux_title")
    );
    let Ok(output) = Command::new("fish")
        .args(["--no-config", "-c", &fish_script])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .output()
    else {
        eprintln!("SKIPPED: the fish part of this test requires fish on PATH");
        return;
    };
    assert!(output.status.success(), "fish: {output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), TITLE_CALLS, "fish");
}
