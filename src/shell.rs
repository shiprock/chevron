use std::fmt::Write;

use crate::config::ShellConfig;

/// Returns the zsh init script using `ShellConfig::default()`. Convenience
/// for callers (tests, the integration suite) that don't care about config.
#[must_use]
pub fn init_zsh() -> String {
    init_zsh_with(&ShellConfig::default())
}

/// Returns the zsh init script with a config-derived preamble that sets
/// defaults for the `CHEVRON_*` env vars. Existing env exports still win
/// (env > config > default) because the preamble uses `${VAR:=value}`,
/// which assigns only when the variable is unset.
#[must_use]
pub fn init_zsh_with(cfg: &ShellConfig) -> String {
    format!("{}{}", shell_preamble_posix(cfg), BODY_ZSH)
}

/// Returns the top-of-`.zshrc` instant-prompt block. Since the v1 prompt
/// cache was retired this is a comment-only no-op, kept so existing installs
/// have a stable, detectable marker; `chevron doctor` tells users who still
/// carry the v1 block to remove it.
#[must_use]
pub fn init_zsh_instant_prompt() -> &'static str {
    INSTANT_PROMPT_ZSH
}

/// Sentinel comment line of the current (no-op) instant-prompt block, used
/// by `chevron doctor` to detect it in zsh startup files.
pub const INSTANT_PROMPT_MARKER: &str = "chevron-instant-prompt-v2";

/// Marker of the retired v1 block. That block read a rendered prompt from a
/// cache file under `${XDG_RUNTIME_DIR:-/tmp}` and painted it with `print -P`
/// before `.zshrc` ran; on hosts without a private runtime directory another
/// local user could precreate that directory and choose the bytes. Doctor
/// reports the marker so users remove the block.
pub const LEGACY_INSTANT_PROMPT_MARKER: &str = "chevron-instant-prompt-v1";

const INSTANT_PROMPT_ZSH: &str = r"# chevron instant prompt — intentionally empty.
# Marker: chevron-instant-prompt-v2
# Earlier versions painted a previously rendered prompt from a shared cache
# file before .zshrc ran. That cache is retired: nothing is read, painted or
# redirected here, and this block can be deleted. If your .zshrc still has
# the earlier block (its marker ends in v1), remove it; `chevron doctor`
# checks for it.
";

#[allow(clippy::too_many_lines)]
const BODY_ZSH: &str = r#"# Every function zsh can enter directly (hook, widget, `zle -F` handler)
# starts by pinning two options for its own dynamic extent: the hooks
# read state that is legitimately unset between cycles, which under the
# user's `setopt nounset` aborted precmd with "parameter not set" before
# it rendered anything, and they keep that state in globals assigned
# from inside functions, which under `warn_create_global` printed a
# warning per variable per prompt.
_chevron_preexec() {
    setopt localoptions unset nowarncreateglobal
    _chevron_cmd_title="$1"
    # OSC 133 C: command output is about to start. Modern terminals
    # (Ghostty, WezTerm, iTerm2, Kitty, VS Code, Windows Terminal) use
    # this to mark the boundary between prompt and command output for
    # navigation, grouping, and "copy output only". Older terminals
    # silently ignore unknown OSC sequences.
    [[ "${CHEVRON_OSC133:-1}" != "0" ]] && printf '\e]133;C\a'
    # Save the cursor's absolute row (via DSR) for the precmd transient-
    # colour rewrite, plus the geometry it was measured under — a resize
    # while the command runs invalidates every saved coordinate. The
    # query helper owns all tty state and typeahead safety — see
    # _chevron_query_row.
    # Gated on the collapse having actually painted: alternate accept
    # widgets (accept-and-hold, accept-line-and-down-history, custom
    # widgets that call .accept-line directly) bypass the override, so
    # the FULL prompt is still on screen — a rewrite sized for `❯ cmd`
    # would erase the wrong span and paint a collapsed line over it.
    if [[ "${CHEVRON_TRANSIENT:-1}" != "0" && -n "$_chevron_transient_collapsed" ]]; then
        _chevron_query_row
        _chevron_transient_save_row="$REPLY"
        _chevron_transient_save_geom="$COLUMNS:$LINES"
    fi
    # Command lifecycle hook (chevron-1yn): publish to chevrond so the
    # query CLI and live segments can consume the history. Disabled by
    # CHEVRON_HISTORY=0; skipped for empty commands and for commands
    # that begin with a space (HISTCONTROL=ignorespace discipline — the
    # convention for transient secrets). cmd-start prints a ULID we
    # stash in _chevron_cmd_id, then precmd uses that to emit cmd-end.
    if [[ "${CHEVRON_HISTORY:-1}" != "0" && -n "$1" && "$1" != " "* ]]; then
        _chevron_cmd_id=$(chevron event cmd-start "$_chevron_session_id" "$PWD" "$1")
    else
        unset _chevron_cmd_id
    fi
    # Timestamp LAST: the DSR exchange, tty bookkeeping, and the
    # lifecycle publish above can each cost tens of milliseconds and
    # must not count against the user's command (precmd takes its end
    # timestamp first, symmetrically).
    _chevron_cmd_start=$EPOCHREALTIME
}
# With VMIN=VTIME=0 a read between fragments can return zero bytes.
# Zsh 5.9.3 treats that as EOF even with read -d -t. Wait for each
# byte under one deadline. Append to the caller's buffer so a drain
# can resume a partial report. Only success consumes an R.
_chevron_read_report() {
    setopt localoptions nomultibyte
    local fd=$1 byte
    local -F deadline=$(( EPOCHREALTIME + $2 ))
    local -i remaining=$(( $2 * 100 ))
    while (( remaining > 0 )) && zselect -t $remaining -r $fd 2>/dev/null; do
        IFS= read -r -u $fd -k 1 -s -t 0 byte 2>/dev/null || return 1
        [[ "$byte" == R ]] && return 0
        _chevron_bytes+="$byte"
        remaining=$(( (deadline - EPOCHREALTIME) * 100 + 0.99 ))
    done
    return 1
}
# Query the current cursor row via DSR (\e[6n). Stores the row in REPLY
# (empty on failure or skip). An optional argument gives a linger window (zselect
# hundredths): on timeout or truncation the helper then drains the
# straggling response INSIDE its own raw window instead of flagging it
# for a later sweep — for callers with no sweep point behind them
# (precmd's rewrite query; the next stop is ZLE).
#
# Typeahead safety: the reader consumes every queued byte ahead of
# the response. If the user has already typed the next command, the
# read would swallow it — the line never executes and reappears parked
# in the next edit buffer — and a typed literal `R` truncates the
# exchange early, leaving the real response queued to poison the NEXT
# cycle's query with a stale row (the rewrite then lands on the wrong
# line: duplicated chevrons). So probe for pending input first and skip
# the query entirely when anything is waiting: an honest neutral
# chevron beats racing the user's keystrokes. zselect ships with zsh;
# skip the query if the timing or selection module is unavailable.
#
# The probe must run with the tty already RAW: select on a canonical
# tty reports readability only at line boundaries, so a partial line —
# paste leftovers past the newline an interactive `read -rs` consumed,
# half a typed command — is invisible to a cooked-mode probe. The query
# then races input the probe swore wasn't there: the reader
# truncates at the first typed `R` (pasted API keys are full of them)
# and the real response is left stranded to kernel-echo as literal
# `^[[68;1R` once echo returns. Raw first makes partials visible.
#
# Tty state: -echo must flip BEFORE the query goes out — response bytes
# arriving ahead of the read are otherwise kernel-echoed at the cursor
# as `^[[12;34R` (this bit precmd, whose query used to run unguarded).
# -icanon because line-mode buffers the response forever (no newline
# ever comes) and echoctl can echo control bytes regardless of -echo.
# min/time 0/0 makes read see bytes as they arrive. The full stty state
# is saved and restored to avoid stomping anything else the user set.
#
# The DSR response shape is `\e[<row>;<col>R`. The response is parsed
# from the LAST CSI in the buffer: terminals with focus reporting (or
# other unsolicited reports) enabled can interleave `\e[I` etc. ahead
# of the response, and parsing the first CSI would feed garbage like
# `I\e[5` into arithmetic — a visible zsh math error. The row is then
# validated as numeric. Anything before the last CSI is input that
# slipped in between probe and read: plain keystrokes (plus tab/CR/LF)
# are re-injected via `print -z` so they land in the next edit buffer
# instead of vanishing; anything carrying other control bytes — ESC
# from arrow keys or stray reports, ^C from an interrupt racing the
# exchange — is dropped rather than pushed into the buffer as garbage.
# A buffer with NO CSI at all means a typed `R` ended the read before
# the response existed: the whole buffer is typeahead. Re-inject it
# (restoring the `R` the delimiter ate) and treat the response as still
# in flight — silently eating those bytes loses user input.
_chevron_query_row() {
    REPLY=""
    # Cursor reports carry no request ID. Once a drain expires without
    # the outstanding reply, later responses cannot identify a new query.
    [[ -z "$_chevron_dsr_inflight" && -z "$_chevron_dsr_untrusted" ]] || return 0
    [[ -n "$EPOCHREALTIME" ]] && (( $+builtins[zselect] )) || return 0
    local fd _chevron_bytes="" _chevron_delimiter=""
    local _chevron_trunc_tail=""
    # The braces are load-bearing: a bare `exec` makes EVERY redirection
    # on it permanent, so a trailing 2>/dev/null — meant only to silence
    # a failed open — would point the whole shell's stderr at /dev/null
    # for the rest of the session. Command error output vanishes, and
    # ncurses tset/reset (which reach the terminal via fd 2) abort
    # silently: "reset stopped working". The brace group scopes the
    # suppression to the open; the fd allocated by exec persists anyway.
    { exec {fd}< /dev/tty } 2>/dev/null || return
    local _chevron_stty=$(stty -g 2>/dev/null)
    local resp got_report
    # try/always: a ^C during the exchange — the zselect, the read, or
    # a linger drain; windows up to 600 ms on a slow terminal — unwinds
    # the whole hook chain mid-function. Without the always-block the
    # stty restore and fd close are skipped: the terminal is left raw
    # with echo off (typing invisible, interactive reads broken), and
    # the NEXT exchange saves the wedged state via `stty -g` and
    # faithfully re-restores it, making the wedge permanent. The
    # always-list runs on interrupt as well as on every normal exit
    # path, including the early return.
    {
        stty -echo -icanon min 0 time 0 2>/dev/null
        if zselect -t 0 -r $fd 2>/dev/null; then
            return
        fi
        _chevron_dsr_inflight=1
        printf '\e[6n' > /dev/tty 2>/dev/null
        _chevron_read_report $fd 0.3 && _chevron_delimiter=R
        resp="$_chevron_bytes"
        if [[ -n "$_chevron_delimiter" ]] && _chevron_is_cursor_report "$resp"; then
            got_report=1
            _chevron_dsr_inflight=""
            # Double-reporting emulator stacks answer twice; absorb the
            # trailing duplicate now, while the tty is still raw.
            _chevron_drain_reports $fd
        else
            # Timed out, or truncated by a typed `R` before the response
            # arrived — either way the answer lands later, possibly while
            # ZLE owns the terminal, where split arrival across KEYTIMEOUT
            # lets its tail self-insert into the command line as literal
            # text (`1R`). Leave the flag set so precmd can sweep before
            # the editor runs.
            # After a typed R the rest of the burst is still queued
            # behind the delimiter-eaten `R`. Left there it pops out of
            # order — the head lands on the buffer stack while the tail
            # feeds ZLE a prompt EARLIER, so a typed `echo BRAVO` came
            # back as `AVO` (which executed as its own command) plus a
            # parked `echo BR`. Absorb the plain tail now, while the tty
            # is still raw, so the whole burst re-injects as one ordered
            # line below. Drain an ESC-led reply or save its prefix.
            if [[ -z "$_chevron_delimiter" && "$resp" == *$'\e'* ]]; then
                # The next byte can be a digit belonging to the report.
                _chevron_dsr_inflight=$'\e'"${resp##*$'\e'}"
            elif [[ -n "$_chevron_delimiter" && "$resp" != *$'\e'* ]]; then
                local _chevron_tail_b
                while zselect -t 2 -r $fd 2>/dev/null; do
                    IFS= read -u $fd -k 1 -s -t 0 _chevron_tail_b 2>/dev/null || break
                    if [[ "$_chevron_tail_b" == $'\e' ]]; then
                        _chevron_bytes=$'\e'
                        if _chevron_read_report $fd 0.1; then
                            _chevron_is_cursor_report "$_chevron_bytes" && _chevron_dsr_inflight=""
                        else
                            _chevron_dsr_inflight="$_chevron_bytes"
                        fi
                        break
                    fi
                    _chevron_trunc_tail+="$_chevron_tail_b"
                done
            fi
        fi
        # Linger mode: this caller has no sweep point behind it, so absorb
        # the straggler now, while -echo still holds. Restoring echo first
        # would let the response kernel-echo at the cursor as `^[[68;1R`.
        # Even preexec must finish a partial report before restoring echo.
        # Otherwise a printable fragment can appear in command output.
        if [[ "$_chevron_dsr_inflight" == $'\e'* ]]; then
            _chevron_finish_dsr_drain $fd 30
        elif [[ -n "$1" && -n "$_chevron_dsr_inflight" ]]; then
            _chevron_finish_dsr_drain $fd "$1"
        fi
    } always {
        [[ -n "$_chevron_stty" ]] && stty "$_chevron_stty" 2>/dev/null
        exec {fd}<&-
    }
    if [[ "$resp" == *$'\e['* || "$resp" == *$'\e' ]]; then
        local pre_esc="${resp%$'\e'*}"
        local payload="${resp##*$'\e['}"
        [[ -n "$got_report" ]] && REPLY="${payload%%;*}"
        [[ -n "$pre_esc" && "$pre_esc" != *[^[:print:]$'\t\r\n']* ]] && print -z -- "$pre_esc" 2>/dev/null
    elif [[ -n "$resp$_chevron_delimiter" && "$resp$_chevron_trunc_tail" != *[^[:print:]$'\t\r\n']* ]]; then
        # Restore a typed R only if it actually ended the read. A timeout
        # can also return printable typeahead without a delimiter.
        print -z -- "$resp$_chevron_delimiter$_chevron_trunc_tail" 2>/dev/null
    fi
}
_chevron_is_cursor_report() {
    [[ "$1" == *$'\e['<->';'<-> ]]
}
# Absorb unsolicited ESC-led reports queued on the tty: duplicate DSR
# responses from double-reporting emulator stacks (called with the
# default 20 ms first window right after a successful read) and late
# responses that missed an earlier read's budget (called from precmd's
# sweep with a longer window). Only ESC-led data is consumed; the first
# plain byte is user typeahead — pushed onto the buffer stack, which
# pops into the next edit buffer BEFORE queued input is read, so typing
# order is preserved — and draining stops there.
_chevron_drain_reports() {
    local fd=$1 _chevron_wait=${2:-2} _chevron_first _chevron_bytes
    if [[ "$_chevron_dsr_inflight" == $'\e'* ]]; then
        _chevron_bytes="$_chevron_dsr_inflight"
        _chevron_read_report $fd $(( _chevron_wait / 100.0 )) || return 0
        _chevron_is_cursor_report "$_chevron_bytes" && _chevron_dsr_inflight=""
        _chevron_wait=2
    fi
    while zselect -t $_chevron_wait -r $fd 2>/dev/null; do
        _chevron_wait=2
        IFS= read -u $fd -k 1 -s -t 0 _chevron_first 2>/dev/null || break
        if [[ "$_chevron_first" == $'\e' ]]; then
            _chevron_bytes="$_chevron_first"
            if _chevron_read_report $fd 0.3 && _chevron_is_cursor_report "$_chevron_bytes"; then
                _chevron_dsr_inflight=""
            fi
        else
            print -z -- "$_chevron_first" 2>/dev/null
            break
        fi
    done
}
_chevron_finish_dsr_drain() {
    if [[ -n "$1" ]]; then
        _chevron_drain_reports "$@"
    fi
    if [[ -n "$_chevron_dsr_inflight" ]]; then
        _chevron_dsr_untrusted=1
        _chevron_dsr_inflight=""
    fi
}
# Retitle this shell's tmux pane and window, unless a priority title
# holds the window. Target the pane: without -t, a tmux command run from
# a pane acts on the session's current window and its active pane, so a
# prompt in a background pane would retitle whatever pane has focus. tmux
# reads an argument that ends in ';' as a command separator and drops
# the ';', so a title that ends in one passes it as '\;'.
_chevron_set_tmux_title() {
    local title=$1 priority
    [[ $title == *\; ]] && title="${title%\;}\\;"
    priority=$(tmux show-options -w -t "$TMUX_PANE" -v @priority_title 2>/dev/null)
    [[ -z "$priority" ]] || return 0
    tmux set-option -p -t "$TMUX_PANE" @custom_title "" \; set-option -p -t "$TMUX_PANE" @dir_title "$title" \; rename-window -t "$TMUX_PANE" "$title"
}
_chevron_precmd() {
    local exit_status=$?
    setopt localoptions unset nowarncreateglobal
    # End timestamp FIRST, before the instant-prompt takeover and the
    # sweep/rewrite machinery below spend their own time — the duration
    # tag measures the command only.
    local _chevron_cmd_end=$EPOCHREALTIME
    # Instant-prompt takeover (chevron-nf8) for a still-pasted v1 block.
    # That block is retired, but a user's .zshrc may still carry it: if
    # it painted a cached prompt and redirected stdout/stderr to a
    # buffer, restore the real fds, close the spurious OSC 133 prompt
    # region it opened, clear the painted line, then replay any output
    # that .zshrc produced. No-op when the block wasn't activated.
    if [[ -n "$_chevron_instant_active" ]]; then
        # No error suppression on the restore: redirections apply left to
        # right and exec persists ALL of them, so a trailing 2>/dev/null
        # was the FINAL word on fd 2 — every instant-prompt shell ran with
        # stderr on /dev/null from the first prompt on. A failed restore
        # prints into the buffer file instead, which is harmless.
        exec >&"$_chevron_instant_orig_stdout" 2>&"$_chevron_instant_orig_stderr"
        { exec {_chevron_instant_orig_stdout}>&- {_chevron_instant_orig_stderr}>&- } 2>/dev/null
        [[ "${CHEVRON_OSC133:-1}" != "0" ]] && printf '\e]133;D;0\a'
        print -n -- $'\r\e[2K'
        [[ -s "$_chevron_instant_buf" ]] && cat -- "$_chevron_instant_buf"
        rm -f -- "$_chevron_instant_buf" 2>/dev/null
        unset _chevron_instant_active _chevron_instant_buf \
              _chevron_instant_orig_stdout _chevron_instant_orig_stderr
    fi
    # OSC 133 D: the just-completed command finished with $exit_status.
    # Emitted first so it closes out the previous command region before
    # we print the duration tag and next prompt's A marker.
    [[ "${CHEVRON_OSC133:-1}" != "0" ]] && printf '\e]133;D;%d\a' $exit_status
    # OSC 7: report the working directory so terminals (new-tab-here) and
    # `chevron host` can track it across `cd`. Cursor-neutral, like the
    # 133 reports above. Default on; opt out with CHEVRON_OSC7=0.
    [[ "${CHEVRON_OSC7:-1}" != "0" ]] && printf '\e]7;file://%s%s\a' "$HOST" "$PWD"
    # Color-correct the transient prompt (chevron-4xq). preexec captured
    # the absolute row of the line below the painted transient (via
    # DSR). Now we query R_current, erase the transient's rows, write
    # the exit-coloured chevron + cmd at the transient's top row, then
    # absolute-position back to R_current so zsh's main loop draws the
    # next PROMPT where it belongs.
    #
    # The painted transient is `❯ ` plus the typed command, which WRAPS
    # on narrow terminals: it occupies ceil(width/COLUMNS) rows ENDING
    # at R_saved-1. Erasing only the last of those rows left the earlier
    # rows behind — the duplicated-chevron glitch — while the rewrite
    # re-wrapped into rows the next prompt then half-overwrote.
    #
    # Pure DSR + absolute positioning — no DECSC/DECRC and no SCOSC.
    # The earlier attempts using \e7/\e8 were silently dropped on some
    # terminals (notably under tmux), causing the rewrite to land on
    # the command output row instead of the transient row.
    #
    # Known limitations:
    #   - Output that scrolled the saved row off-screen: the rewrite
    #     lands somewhere off-visible. Bounded by the `delta < 200`
    #     sanity check.
    #   - True multi-line input (PS2 continuations): rewrite skipped,
    #     transient stays neutral (see the guard below).
    #   - Terminals that don't support DSR: query returns empty,
    #     rewrite is skipped, the transient stays neutral grey.
    # Sweep a still-in-flight DSR response (preexec's query timed out on
    # a slow link) before ZLE takes the terminal: arriving there, split
    # across KEYTIMEOUT, its tail self-inserts into the command line as
    # literal text (`1R`). By precmd time the straggler has normally
    # arrived; wait up to 300 ms more for it. If the reply is still
    # outstanding, keep the transient prompt neutral for this session.
    if [[ -n "$_chevron_dsr_inflight" && "${CHEVRON_TRANSIENT:-1}" != "0" ]]; then
        local _chevron_sweep_fd
        # Braced for the same reason as _chevron_query_row's open: a bare
        # exec would make the 2>/dev/null permanent for the whole shell.
        if { exec {_chevron_sweep_fd}< /dev/tty } 2>/dev/null; then
            local _chevron_sweep_stty=$(stty -g 2>/dev/null)
            # Interrupt-safe for the same reason as _chevron_query_row:
            # the 300 ms drain is a wide ^C target, and an unwound hook
            # would otherwise leave the terminal raw with echo off.
            {
                stty -echo -icanon min 0 time 0 2>/dev/null
                _chevron_finish_dsr_drain $_chevron_sweep_fd 30
            } always {
                [[ -n "$_chevron_sweep_stty" ]] && stty "$_chevron_sweep_stty" 2>/dev/null
                exec {_chevron_sweep_fd}<&-
            }
        else
            _chevron_finish_dsr_drain
        fi
    fi
    # A resize between preexec and precmd invalidates the saved row AND
    # the wrap-span math: reflowing terminals (tmux, kitty, ghostty)
    # rewrap the transient to different rows entirely, and recomputing
    # the span under the new COLUMNS would erase rows the transient
    # never occupied. Skipping is the only honest move.
    #
    # Multi-line input (PS2 continuations) is skipped for the same
    # reason: the painted transient spans the buffer's rows plus PS2
    # prefixes whose widths we can't reconstruct, and measuring only
    # the first line made the rewrite erase the continuation row and
    # paint a SECOND copy of line one there — a duplicated chevron.
    if [[ -n "$_chevron_transient_save_row" && "${CHEVRON_TRANSIENT:-1}" != "0" \
          && "$_chevron_transient_save_geom" == "$COLUMNS:$LINES" \
          && "$_chevron_cmd_title" != *$'\n'* ]]; then
        # Linger 300 ms (30 hundredths) on timeout: unlike preexec's
        # query — whose straggler the sweep above catches a cycle later
        # — there is NO sweep between this query and ZLE taking the
        # terminal. An unabsorbed response would kernel-echo as literal
        # `^[[68;1R` the instant the helper restores echo.
        _chevron_query_row 30
        if [[ -n "$REPLY" ]]; then
            local _chevron_R_current="$REPLY"
            local _chevron_R_saved="$_chevron_transient_save_row"
            local _chevron_delta=$(( _chevron_R_current - _chevron_R_saved ))
            local _chevron_lines=${LINES:-24}
            local _chevron_available=$(( _chevron_lines - _chevron_R_saved ))
            # Cmd may be multi-line; only its first line is measured and
            # written so we don't run past the rows we erased.
            local _chevron_rewrite_cmd="${_chevron_cmd_title%%$'\n'*}"
            # ZLE without COMBINING_CHARS paints zero-width characters
            # as visible `<xxxx>` widgets — U+0301 costs six cells on
            # screen, not zero — so the painted span of the collapsed
            # line no longer matches the ${(m)#} cell math below and
            # the erase eats rows it never painted (combining accents,
            # ZWJ emoji). Which characters ZLE widgets is unknowable
            # from here, so skip honestly, like PS2 input and resizes.
            # With the option set (the macOS default) the terminal
            # composes them and the math holds. The per-char scan runs
            # only for commands with bytes outside printable ASCII.
            local _chevron_zero_width=""
            if [[ ! -o combining_chars && "$_chevron_rewrite_cmd" == *[^\ -~]* ]]; then
                local _chevron_ch
                for _chevron_ch in ${(s::)_chevron_rewrite_cmd}; do
                    if (( ${(m)#_chevron_ch} == 0 )); then
                        _chevron_zero_width=1
                        break
                    fi
                done
            fi
            # Rows the wrapped transient occupies. ${(m)#...} counts
            # display cells (not bytes); `❯ ` adds 2.
            local _chevron_width=$(( ${(m)#_chevron_rewrite_cmd} + 2 ))
            local _chevron_cols=${COLUMNS:-80}
            local _chevron_span=$(( (_chevron_width + _chevron_cols - 1) / _chevron_cols ))
            (( _chevron_span < 1 )) && _chevron_span=1
            local _chevron_R_top=$(( _chevron_R_saved - _chevron_span ))
            # Scroll detection: any of these means the saved row is
            # no longer the transient line.
            #   - R_saved at/past bottom: any output scrolled.
            #   - R_current at/past bottom: cursor clamped because the
            #     command exceeded screen height. delta looks safe but
            #     is bogus.
            #   - delta > available: output ran past the bottom edge.
            # Leaving the chevron neutral in those cases is honest;
            # streaming commands (ps, ls of huge dirs, cargo build)
            # commonly trigger one of these and the user gets a clean
            # gray chevron without a glitched rewrite.
            # Width an exact multiple of COLUMNS: the painted transient
            # ends in the auto-margin pending-wrap state, and emulators
            # DISAGREE on how the following newline advances from there
            # (one row or two — ble.sh's "xenl" trap). The saved row may
            # be off by one, which paints the duplicated-chevron glitch;
            # unknowable from here, so skip honestly.
            if [[ -z "$_chevron_zero_width" ]] && (( _chevron_R_top > 0 \
                && _chevron_width % _chevron_cols != 0 \
                && _chevron_R_saved < _chevron_lines \
                && _chevron_R_current < _chevron_lines \
                && _chevron_delta >= 0 \
                && _chevron_delta <= _chevron_available )); then
                local _chevron_color_code
                if (( exit_status == 0 )); then
                    _chevron_color_code=2
                else
                    _chevron_color_code=1
                fi
                local _chevron_osc_a=""
                local _chevron_osc_b=""
                if [[ "${CHEVRON_OSC133:-1}" != "0" ]]; then
                    _chevron_osc_a=$'\e]133;A\a'
                    _chevron_osc_b=$'\e]133;B\a'
                fi
                # Erase every wrapped row top-to-bottom, then write the
                # rewrite at the top; it re-wraps into exactly the rows
                # just cleared.
                local _chevron_erase=""
                repeat $_chevron_span _chevron_erase+=$'\e[2K\e[B'
                # A resize can arrive while the cursor query waits for its reply.
                if [[ "$_chevron_transient_save_geom" == "$COLUMNS:$LINES" ]]; then
                    printf '\e[%d;1H%s\e[%d;1H%s\e[3%dm❯\e[0m %s%s\e[%d;1H' \
                        "$_chevron_R_top" "$_chevron_erase" "$_chevron_R_top" \
                        "$_chevron_osc_a" "$_chevron_color_code" \
                        "$_chevron_osc_b" "$_chevron_rewrite_cmd" \
                        "$_chevron_R_current" > /dev/tty 2>/dev/null
                fi
            fi
        fi
    fi
    unset _chevron_transient_save_row _chevron_transient_save_geom \
          _chevron_transient_collapsed
    local duration_ms=0
    if [[ -n "$_chevron_cmd_start" && -n "$_chevron_cmd_end" ]]; then
        duration_ms=$(( (_chevron_cmd_end - _chevron_cmd_start) * 1000 ))
        duration_ms=${duration_ms%.*}
    fi
    # Preexec ran: this prompt follows a command, whose effects the
    # daemon's cached Git counts may not include yet.
    local cmd_ran=${+_chevron_cmd_start}
    unset _chevron_cmd_start
    # Command lifecycle finish event (chevron-1yn). Mirror of cmd-start
    # in preexec: only emitted when preexec stashed an id (i.e.
    # CHEVRON_HISTORY enabled and the command wasn't ignorespace'd).
    # Synchronous like cmd-start — the chevron binary's UDS publish
    # path is bounded at ~25 ms, comparable to the prompt-render fork
    # already in this function.
    if [[ -n "$_chevron_cmd_id" ]]; then
        chevron event cmd-end "$_chevron_cmd_id" "$exit_status" "$duration_ms"
        unset _chevron_cmd_id
    fi
    # Post-execution duration tag: if the just-completed command took
    # longer than the threshold, emit a dim duration line below its
    # output and above the next prompt. This preserves timing info in
    # scrollback even after the transient prompt has collapsed. Opt out
    # via CHEVRON_TRANSIENT=0 (also disables the transient itself);
    # threshold configurable via CHEVRON_TRANSIENT_DURATION_MS (default
    # 2000ms). Printed in precmd, so it lands naturally between the
    # command output and the next PROMPT zsh is about to draw.
    if [[ "${CHEVRON_TRANSIENT:-1}" != "0" ]] && (( duration_ms >= ${CHEVRON_TRANSIENT_DURATION_MS:-2000} )); then
        if (( duration_ms >= 60000 )); then
            local _chevron_mins=$(( duration_ms / 60000 ))
            local _chevron_rem=$(( (duration_ms % 60000) / 1000 ))
            printf '\033[2m %dm %ds\033[0m\n' "$_chevron_mins" "$_chevron_rem"
        else
            local _chevron_secs=$(( duration_ms / 1000 ))
            local _chevron_frac=$(( (duration_ms % 1000) / 100 ))
            printf '\033[2m %d.%ds\033[0m\n' "$_chevron_secs" "$_chevron_frac"
        fi
    fi
    local job_count=${(%):-%j}
    local chevron_output=""
    # Generation stamp for background refreshes (live events): bumped
    # every cycle so a refresh that finishes after a NEWER prompt is
    # already up discards itself instead of repainting stale content
    # (previous directory, previous exit status) over the live prompt.
    (( _chevron_async_gen++ ))
    # Live events can refresh in the background. Always render the
    # foreground prompt with the current command and environment.
    chevron_output="$(CHEVRON_CMD_RAN=$cmd_ran CHEVRON_CMD_END=$_chevron_cmd_end chevron prompt 20 $exit_status $duration_ms $job_count)"
    _chevron_make_prompt "${chevron_output%%$'\n'*}"
    PROMPT="$REPLY"
    # Transient stub for accept-line. Rendered neutrally (no green/red)
    # because at accept-line time we can't know the about-to-run
    # command's exit status. precmd does the color correction in place
    # via the cursor-rewrite block above, once the exit is known.
    _chevron_transient_prompt='❯ '
    if [[ -n "$TMUX" && -n "$TMUX_PANE" && "$chevron_output" == *$'\n'* ]]; then
        _chevron_set_tmux_title "${chevron_output#*$'\n'}"
    fi
    unset _chevron_cmd_title
    # Phase 3 (chevron-1yn.3): stash exit_status + duration_ms so the
    # live subscriber callback (which fires between prompts, not from
    # precmd) can call _chevron_start_async with realistic args.
    _chevron_last_exit=$exit_status
    _chevron_last_duration=$duration_ms
}
# Background refresh machinery (chevron-7fs.5), driven by live events
# (_chevron_live_callback). The background process renders a fresh prompt and
# writes it to its stdout (a pipe opened via process substitution). When
# the pipe becomes readable (i.e., chevron has finished + closed stdout),
# zsh fires _chevron_async_callback, which reads the fresh output, sets
# PROMPT, and triggers a redraw.
_chevron_start_async() {
    local exit_status=$1 duration_ms=$2 job_count=$3
    # Stamp the refresh with the cycle that spawned it (see the
    # generation bump in precmd).
    typeset -gA _chevron_async_generations _chevron_async_requests
    (( _chevron_async_request_id++ ))
    exec {_chevron_async_fd}< <(chevron prompt 20 "$exit_status" "$duration_ms" "$job_count" 2>/dev/null)
    _chevron_async_generations[$_chevron_async_fd]=$_chevron_async_gen
    _chevron_async_requests[$_chevron_async_fd]=$_chevron_async_request_id
    zle -F "$_chevron_async_fd" _chevron_async_callback
}
_chevron_async_callback() {
    # Capture the interactive parser state FIRST, while this function has
    # pushed nothing onto the prompt-expansion stack: %_ expands to the
    # constructs the USER has open ("quote", "if", ...) mid-continuation
    # and to "" at an idle prompt. $CONTEXT cannot stand guard here — ZLE
    # maps its widget specials (CONTEXT, PREBUFFER, ...) only inside
    # widgets, so in a `zle -F` fd handler CONTEXT expands empty and a
    # `!= cont` test always passes. Probed empirically (chevron-ffu.2.1):
    # CONTEXT=[] PREBUFFER=[unset] %_=[quote ...] during a PS2 edit.
    local _chevron_cb_parser_ctx="${(%):-%_}"
    setopt localoptions unset nowarncreateglobal
    local fd=$1
    local generation=${_chevron_async_generations[$fd]}
    local request=${_chevron_async_requests[$fd]}
    unset "_chevron_async_generations[$fd]" "_chevron_async_requests[$fd]"
    local fresh
    fresh=$(cat <&$fd 2>/dev/null)
    zle -F "$fd"
    exec {fd}<&-
    # Stale guard: if another precmd ran since this refresh was spawned,
    # the result describes a previous cycle — drop it; the newer cycle
    # owns the prompt now. (The fd is already closed above either way.)
    [[ "$generation" == "$_chevron_async_gen" && "$request" == "$_chevron_async_request_id" ]] || return
    # The generation only bumps in precmd, so a refresh landing in the
    # accept window — after the collapse painted, before the next
    # precmd — passes the guard above, and its reset-prompt would draw
    # a fresh full prompt over the just-collapsed line (chevron-6tc).
    # The result describes a finished cycle and the next precmd
    # re-renders regardless; the collapse flag brackets exactly that
    # window, so drop the result there.
    [[ -n "$_chevron_transient_collapsed" ]] && return
    [[ -n "$fresh" ]] || return
    _chevron_make_prompt "${fresh%%$'\n'*}"
    PROMPT="$REPLY"
    if [[ -n "$TMUX" && -n "$TMUX_PANE" && "$fresh" == *$'\n'* ]]; then
        _chevron_set_tmux_title "${fresh#*$'\n'}"
    fi
    # PS2 continuation lines: a reset-prompt there re-expands PS2 (%_)
    # MID-HANDLER, so the user's `quote>` visibly mutates into the
    # handler's own parser stack (`quote then cmdand>`) — and a live
    # event can land mid-edit at any time (pure guards the same hazard).
    # The captured %_ stands guard; $CONTEXT stays for widget-context
    # callers, where it does work. The fresh PROMPT still applies at the
    # next natural repaint.
    [[ "$CONTEXT" == "cont" || -n "$_chevron_cb_parser_ctx" ]] && return
    # A plain statement on a bare stack: for any continuation flavor the
    # %_ probe cannot see (backslash-newline opens no construct), the
    # repaint re-expands %_ to exactly what the user already sees.
    zle reset-prompt
}
# Transient prompt: rewrite the just-issued prompt line to a minimal stub
# (single chevron) so scrollback stays clean and copy-paste captures only
# the command, not the prompt chrome. Disable with CHEVRON_TRANSIENT=0.
_chevron_accept_line() {
    setopt localoptions unset nowarncreateglobal
    # Re-entered through a wrapper cycle: a plugin that wraps accept-line
    # after us and is sourced again (zsh-syntax-highlighting on `source
    # ~/.zshrc`) ends up both above and below this widget in the chain.
    # The collapse painted on the way in; accept, and end the loop.
    if [[ -n "$_chevron_in_accept" ]]; then
        zle .accept-line
        return
    fi
    local _chevron_in_accept=1
    # Record that the collapse really painted — preexec's row save (and
    # with it the precmd rewrite) is gated on this, because execution
    # paths that bypass this widget leave the full prompt on screen.
    _chevron_transient_collapsed=1
    # Strip the trailing space from the transient prompt since
    # _chevron_make_prompt re-adds one when wrapping; otherwise we'd get
    # a double space between the chevron and the user's input cursor.
    _chevron_make_prompt "${_chevron_transient_prompt% }"
    PROMPT="$REPLY"
    zle .reset-prompt
    # NOTE: cursor save for the precmd color-correction is done in
    # _chevron_preexec, not here. Saving inside the widget runs BEFORE
    # ZLE actually paints the transient (the redraw is buffered until
    # the widget unwinds), so a save here would land at the pre-collapse
    # cursor position and DECRC would later restore to the wrong line.
    # Chain through any prior accept-line override (zsh-autosuggest, etc.)
    # if one exists; otherwise fall back to the built-in.
    if (( ${+widgets[_chevron_orig_accept_line]} )); then
        zle _chevron_orig_accept_line
    else
        zle .accept-line
    fi
}
# Build a PROMPT value, optionally wrapping in OSC 133 A/B markers so
# modern terminals can identify the prompt-vs-command boundary. Returns
# the value via REPLY (zsh convention) to avoid a subshell fork. The
# `%{…%}` brackets tell zsh's prompt-width tracker that the escape bytes
# are zero-width; without them, the cursor column drifts after each
# prompt and line editing breaks.
#
# Under PROMPT_SUBST (oh-my-zsh, prezto and many dotfiles set it) zsh
# runs parameter and command substitution over PROMPT on every draw, so
# a directory or branch named `$(...)` embedded in the value would
# EXECUTE. PROMPT then only references a variable holding the rendered
# text: substitution results are not substituted again, while the `%`
# escapes inside them still expand as usual.
_chevron_make_prompt() {
    local body=$1
    if [[ -o promptsubst ]]; then
        _chevron_prompt_body=$1
        body='${_chevron_prompt_body}'
    fi
    if [[ "${CHEVRON_OSC133:-1}" != "0" ]]; then
        REPLY=$'%{\e]133;A\a%}'"$body"$' %{\e]133;B\a%}'
    else
        REPLY="$body "
    fi
}
# zselect backs the pending-input probe in _chevron_query_row. Best
# effort: if the module is missing, the probe is skipped and the query
# behaves as before.
zmodload -F zsh/zselect b:zselect 2>/dev/null
# EPOCHREALTIME lives in zsh/datetime and expands EMPTY when the module
# isn't loaded — in a bare .zshrc the duration tag silently never fired
# (every command measured as 0 ms). Parameter-only load: no strftime
# builtin or other namespace pollution. Best effort: on failure the
# duration stays 0, as before.
zmodload -F zsh/datetime p:EPOCHREALTIME 2>/dev/null
autoload -Uz add-zsh-hook
add-zsh-hook precmd _chevron_precmd
add-zsh-hook preexec _chevron_preexec
if [[ "${CHEVRON_TRANSIENT:-1}" != "0" ]]; then
    # Preserve any existing override (load order matters — initialise
    # chevron after other prompt tools for best compatibility).
    # `widgets[accept-line]` names the override's FUNCTION, while `zle
    # <name>` runs a WIDGET: chaining by the function's name printed "No
    # such widget" on every Enter and never accepted the line, for any
    # plugin that wraps accept-line (zsh-autosuggestions,
    # zsh-syntax-highlighting) and for this script sourced twice. So
    # bind that function to a widget of our own and chain to that. Found
    # ourselves already installed (sourced again): keep the chain
    # captured the first time.
    case "${widgets[accept-line]}" in
        user:_chevron_accept_line) ;;
        user:*) zle -N _chevron_orig_accept_line "${widgets[accept-line]#user:}" ;;
        *) zle -D _chevron_orig_accept_line 2>/dev/null ;;
    esac
    zle -N accept-line _chevron_accept_line
fi
# Session id for the command-lifecycle hooks (chevron-1yn). Minted once
# at init so every command from this shell shares it; sub-shells get
# their own. Stays unset when CHEVRON_HISTORY=0 so the preexec/precmd
# bookkeeping short-circuits without forking.
if [[ "${CHEVRON_HISTORY:-1}" != "0" && -z "${_chevron_session_id-}" ]]; then
    _chevron_session_id=$(chevron event new-session 2>/dev/null)
fi
# The retired v1 instant-prompt block assigns this name every time it runs,
# before .zshrc reaches this script, whether or not it painted anything.
# When that block redirected startup output, use its saved stderr.
if [[ -n "${_chevron_cache_file-}" && "${CHEVRON_NOTICE-}" != "0" ]]; then
    print -ru${_chevron_instant_orig_stderr:-2} -- "chevron: your zsh startup files still run the retired instant-prompt block (marker chevron-instant-prompt-v1). Run 'chevron doctor' to locate it and remove the entire block."
fi
# Live subscriber callback (chevron-1yn.3 Phase 3). Fires from zle
# context when `chevron subscribe`'s background pipe becomes readable
# — i.e., when chevrond saw a state change (FS-watched .git/ event,
# command finished elsewhere, etc.). Reads one EVENT line, debounces
# bursts, and kicks the existing async render path so the prompt
# redraws with fresh state.
_chevron_live_callback() {
    setopt localoptions unset nowarncreateglobal
    local fd=$1
    local line
    # The helper reconnects across daemon restarts. If it exits, close
    # the pipe; the next precmd will establish a fresh subscription.
    if ! IFS= read -r line <&$fd; then
        zle -F "$fd" 2>/dev/null
        { exec {fd}<&- } 2>/dev/null
        # EOF means the subscriber is gone, and with it our claim on its
        # pid: left set, the next teardown would `kill` whatever process
        # the kernel has since handed that number to.
        unset _chevron_live_fd _chevron_live_pid
        (( _chevron_async_request_id++ ))
        return
    fi
    # The helper queues this marker before events from a new connection.
    # Start a fresh sample now, which supersedes an in-flight old render.
    if [[ "$line" == RECONNECTED ]]; then
        _chevron_live_render
        return
    fi
    # Idle heartbeats also sample status for edits outside the Git watch.
    [[ "$line" != EVENT* && "$line" != PING\ * ]] && return
    # Defense in depth for older daemons that ignore shell_cwd, and for
    # events already queued when a directory change replaces the subscription.
    if [[ "${CHEVRON_LIVE_SCOPE:-cwd}" != all && "$line" == *cwd=* ]]; then
        local _ev_cwd="${line#*cwd=}"; _ev_cwd="${_ev_cwd%% *}"
        # cwd is percent-encoded on the wire; decode only when needed.
        if [[ "$_ev_cwd" == *%* ]]; then
            # Protect literal backslashes before interpreting percent escapes.
            # Assign directly so trailing newlines in paths are preserved.
            _ev_cwd=${_ev_cwd//\\/\\\\}
            printf -v _ev_cwd '%b' "${_ev_cwd//\%/\\x}"
        fi
        # Redraw only when $PWD is inside the event's workdir. Trailing
        # slashes guard the /repo-vs-/repo2 prefix trap.
        [[ "${PWD:A}/" == "${_ev_cwd%/}/"* ]] || return
    fi
    # Debounce. A single `git commit` fires several FS events that the
    # daemon coalesces per workdir, but bursts from `git rebase` etc.
    # can still produce a handful within ms of each other. One redraw
    # per 100 ms is plenty for human-perceptible liveness.
    [[ -n "${_chevron_live_timer_fd:-}" ]] && return
    local now_ms=$(( EPOCHREALTIME * 1000 ))
    now_ms=${now_ms%.*}
    local last_ms=${_chevron_live_last_ms:-0}
    if (( now_ms - last_ms < 100 )); then
        # Keep one trailing refresh for the burst. Never drop its final state.
        exec {_chevron_live_timer_fd}< <(sleep 0.1; printf 'ready\n')
        zle -F "$_chevron_live_timer_fd" _chevron_live_flush
        return
    fi
    _chevron_live_last_ms=$now_ms
    _chevron_live_render
}
_chevron_live_flush() {
    setopt localoptions unset nowarncreateglobal
    local fd=$1 token
    [[ "$fd" == "${_chevron_live_timer_fd:-}" ]] || return
    IFS= read -r token <&$fd
    zle -F "$fd" 2>/dev/null
    { exec {fd}<&- } 2>/dev/null
    unset _chevron_live_timer_fd
    [[ "${CHEVRON_LIVE:-0}" == 0 ]] && return
    local now_ms=$(( EPOCHREALTIME * 1000 ))
    _chevron_live_last_ms=${now_ms%.*}
    _chevron_live_render
}
_chevron_live_render() {
    # Spawn a background render using the existing async pipeline.
    # The completion callback (_chevron_async_callback) sets PROMPT
    # and calls zle reset-prompt, redrawing the prompt in place.
    local _exit=${_chevron_last_exit:-0}
    local _dur=${_chevron_last_duration:-0}
    local _jobs=${(%):-%j}
    _chevron_start_async "$_exit" "$_dur" "$_jobs"
}
# Re-subscribe only when the physical directory or scope changes. Filtering
# in the daemon prevents unrelated events from waking this shell at all.
_chevron_stop_live() {
    setopt localoptions unset nowarncreateglobal
    # Cancel a queued redraw on cd, disable, or shell exit.
    if [[ -n "${_chevron_live_timer_fd:-}" ]]; then
        zle -F "$_chevron_live_timer_fd" 2>/dev/null
        { exec {_chevron_live_timer_fd}<&- } 2>/dev/null
        unset _chevron_live_timer_fd
    fi
    if [[ -n "${_chevron_live_fd:-}" ]]; then
        zle -F "$_chevron_live_fd" 2>/dev/null
        { exec {_chevron_live_fd}<&- } 2>/dev/null
        unset _chevron_live_fd
        (( _chevron_async_request_id++ ))
    fi
    if [[ -n "${_chevron_live_pid:-}" ]]; then
        kill "$_chevron_live_pid" 2>/dev/null
        wait "$_chevron_live_pid" 2>/dev/null
        unset _chevron_live_pid
    fi
}
_chevron_refresh_live() {
    setopt localoptions unset nowarncreateglobal
    local scope=${CHEVRON_LIVE_SCOPE:-cwd}
    local cwd=${PWD:A}
    if [[ "${CHEVRON_LIVE:-0}" == 0 ]]; then
        _chevron_stop_live
        return
    fi
    [[ -n "${_chevron_live_fd:-}" && "${_chevron_live_cwd:-}" == "$cwd" && "${_chevron_live_scope:-}" == "$scope" ]] && return
    _chevron_stop_live
    local -a args
    [[ "$scope" != all ]] && args=(--shell-cwd "$cwd")
    # `$!` is NOT set for `exec {fd}< <(...)`: it still names the user's
    # most recent background job, which _chevron_stop_live then killed
    # on the next cd. The substitution announces its own pid instead,
    # and execs so that pid is the subscriber's.
    zmodload -F zsh/system p:sysparams 2>/dev/null
    exec {_chevron_live_fd}< <(print -r -- "${sysparams[pid]-}"; CHEVRON_SUBSCRIBE_RECONNECT=1 exec chevron subscribe "${args[@]}" 2>/dev/null)
    IFS= read -r -u $_chevron_live_fd _chevron_live_pid
    [[ "$_chevron_live_pid" == <-> ]] || unset _chevron_live_pid
    _chevron_live_cwd=$cwd
    _chevron_live_scope=$scope
    zle -F "$_chevron_live_fd" _chevron_live_callback
}
add-zsh-hook chpwd _chevron_refresh_live
add-zsh-hook precmd _chevron_refresh_live
add-zsh-hook zshexit _chevron_stop_live
_chevron_refresh_live

"#;

/// Bash init using `ShellConfig::default()`.
#[must_use]
pub fn init_bash() -> String {
    init_bash_with(&ShellConfig::default())
}

/// Bash init with a config-derived preamble.
///
/// Bash port intentionally skips the transient prompt that zsh and fish
/// implement. Bash has no clean equivalent of ZLE's accept-line override,
/// and the two viable workarounds (`bind -x` with cursor codes; DEBUG trap
/// with `$BASH_COMMAND`) both break on multi-line input, wrapped lines,
/// and compound commands. Same reason powerlevel10k stays zsh-only and
/// Starship's bash init doesn't transient-collapse. The post-exec
/// duration tag, however, ports cleanly and is enabled here.
#[must_use]
pub fn init_bash_with(cfg: &ShellConfig) -> String {
    format!("{}{}", shell_preamble_posix(cfg), BODY_BASH)
}

const BODY_BASH: &str = r#"# Preexec, bash style: a DEBUG trap fires before EVERY simple command
# the shell runs, so it is gated on a one-shot flag that PS0 arms. Bash
# expands PS0 once per accepted command line, in the current shell,
# just before running it — the only hook that means "the user's
# command starts now". Ungated, the trap also fired for the rest of
# the init script, an empty Enter's PROMPT_COMMAND, and anything
# PROMPT_COMMAND or a key binding ran after the prompt hook: phantom
# history rows, and idle time billed to the next command.
#
# $1 carries the interrupted line's `$_`; the closing `:` puts it back
# (the trap otherwise leaves `$_` naming this function, breaking
# `mkdir d && cd $_`).
#
# Nothing here may write to stdout: the trap inherits the redirections
# of an enclosing compound command, so output lands in the user's
# files and pipes. OSC 133 C is part of PS0 instead.
#
# This whole script has to PARSE under bash 3.2 (still /bin/bash on
# macOS): a single construct from a later bash (`;;&`, `${v,,}`) is a
# syntax error that aborts the eval and leaves the user without a
# prompt. Newer features are used only where 3.2 never evaluates them.
_chevron_preexec() {
    if [[ -n "${_chevron_armed-}" ]]; then
        local _chevron_by=$_chevron_armed
        _chevron_armed=
        if [[ "$BASH_COMMAND" != _chevron_precmd ]]; then
            [[ "${CHEVRON_HISTORY:-1}" != "0" ]] && _chevron_publish_start
            # Clock LAST: the publish above forks, and that is not the
            # user's command. Microseconds; the radix follows the locale.
            # (Two steps: before bash 5 the variable does not exist, and
            # only the `-` form is exempt from `set -u`.)
            _chevron_cmd_start=${EPOCHREALTIME-}
            _chevron_cmd_start=${_chevron_cmd_start/[.,]/}
        elif [[ "$_chevron_by" == 1 ]]; then
            # PS0 armed, yet the first command to come along is the
            # prompt hook: the line ran without one DEBUG-visible command
            # of this shell. A subshell `( ... )` does that — the trap is
            # not inherited — and so does a function definition. The line
            # still ran: record it now (start and end arrive together),
            # timed from PS0's own stamp to this moment — again, not to
            # whenever the publish has finished forking.
            local _chevron_end=${EPOCHREALTIME-}
            [[ "${CHEVRON_HISTORY:-1}" != "0" ]] && _chevron_publish_start
            if [[ -n "${_chevron_ps0_us-}" ]]; then
                _chevron_cmd_start=$_chevron_ps0_us
                _chevron_cmd_end=$_chevron_end
            fi
        fi
    fi
    : "$1"
}
# Command lifecycle hook (chevron-1yn). The command text is the line as
# typed, from bash's own history: $BASH_COMMAND holds only the first
# simple command and has lost any leading space, which is the opt-out
# marker (the HISTCONTROL=ignorespace convention, honored here whether
# or not HISTCONTROL is set).
_chevron_publish_start() {
    # `set +o history`: there is no typed line to read, and the user
    # asked for no record.
    [[ -o history ]] || return 0
    local cur num text
    cur=$(HISTTIMEFORMAT= builtin history 1)
    # `  123  text` / `  123* text`: split the number column off.
    text=${cur#"${cur%%[![:space:]]*}"}
    num=${text%%[!0-9]*}
    text=${text#*[0-9][* ] }
    # Saved lines get the number the prompt announced (`\!`, captured
    # while PS1 expanded — after every PROMPT_COMMAND hook, so a
    # `history -n` or `-c; -r` in there cannot skew it, and after bash
    # loaded HISTFILE, which it does only once the rc files are done).
    if [[ -z "$num" || -z "${_chevron_hist_next-}" ]] || (( num < _chevron_hist_next )); then
        # Duplicate handling can leave the newest history number unchanged.
        # With ignorespace or HISTIGNORE a hidden line can have the same
        # BASH_COMMAND as a visible repeat, so skip the ambiguous entry.
        [[ -z "${HISTIGNORE-}" ]] || return 0
        case ":${HISTCONTROL-}:" in
            *:ignoreboth:*|*:ignorespace:*) return 0 ;;
            *:ignoredups:*|*:erasedups:*) ;;
            *) return 0 ;;
        esac
    fi
    if [[ -n "$text" && "$text" != " "* ]]; then
        _chevron_cmd_id=$(chevron event cmd-start "${_chevron_session_id-}" "$PWD" "$text")
    fi
}
# Retitle this shell's tmux pane and window, unless a priority title
# holds the window. Target the pane: without -t, a tmux command run from
# a pane acts on the session's current window and its active pane, so a
# prompt in a background pane would retitle whatever pane has focus. tmux
# reads an argument that ends in ';' as a command separator and drops
# the ';', so a title that ends in one passes it as '\;'.
_chevron_set_tmux_title() {
    local title=$1 priority
    [[ $title == *\; ]] && title="${title%\;}\\;"
    priority=$(tmux show-options -w -t "$TMUX_PANE" -v @priority_title 2>/dev/null)
    [[ -z "$priority" ]] || return 0
    tmux set-option -p -t "$TMUX_PANE" @custom_title "" \; set-option -p -t "$TMUX_PANE" @dir_title "$title" \; rename-window -t "$TMUX_PANE" "$title"
}
_chevron_precmd() {
    local exit_status=$?
    # OSC 133 D: previous command finished with $exit_status.
    [[ "${CHEVRON_OSC133:-1}" != "0" ]] && printf '\e]133;D;%d\a' $exit_status
    local duration_ms=0 cmd_ran=0 cmd_end=
    # Set, if empty before bash 5: this prompt follows a command, whose
    # effects the daemon's cached Git counts may not include yet.
    if [[ -n "${_chevron_cmd_start+x}" ]]; then
        cmd_ran=1
        if [[ -n "$_chevron_cmd_start" ]]; then
            cmd_end=${_chevron_cmd_end:-${EPOCHREALTIME-}}
            local _chevron_now=${cmd_end/[.,]/}
            duration_ms=$(( (_chevron_now - _chevron_cmd_start) / 1000 ))
        fi
        unset _chevron_cmd_start _chevron_cmd_end
    fi
    # Command lifecycle finish event (chevron-1yn). Bash counterpart of
    # the zsh precmd cmd-end emission — exit_status and duration_ms are
    # already computed above. _chevron_cmd_id is left unset by preexec
    # when CHEVRON_HISTORY=0 or for ignorespace'd commands, so this
    # silently skips in those cases.
    if [[ -n "${_chevron_cmd_id-}" ]]; then
        chevron event cmd-end "$_chevron_cmd_id" "$exit_status" "$duration_ms"
        unset _chevron_cmd_id
    fi
    # Post-execution duration tag: a dim line shown between command output
    # and the next prompt when the command exceeded the threshold (default
    # 2000ms). Same logic and format as the zsh/fish init. Disable with
    # CHEVRON_TRANSIENT=0; threshold via CHEVRON_TRANSIENT_DURATION_MS.
    if [[ "${CHEVRON_TRANSIENT:-1}" != "0" ]] && (( duration_ms >= ${CHEVRON_TRANSIENT_DURATION_MS:-2000} )); then
        if (( duration_ms >= 60000 )); then
            local _chevron_mins=$(( duration_ms / 60000 ))
            local _chevron_rem=$(( (duration_ms % 60000) / 1000 ))
            printf '\033[2m %dm %ds\033[0m\n' "$_chevron_mins" "$_chevron_rem"
        else
            local _chevron_secs=$(( duration_ms / 1000 ))
            local _chevron_frac=$(( (duration_ms % 1000) / 100 ))
            printf '\033[2m %d.%ds\033[0m\n' "$_chevron_secs" "$_chevron_frac"
        fi
    fi
    # Running and stopped jobs only: bash 3.2 keeps a foreground child
    # that has already exited (the cmd-end publish just above) in the
    # table, and a bare `jobs -p` counted it — a phantom job in the
    # prompt after every command. One pid per line; counted without
    # word splitting, which would hang on the user's IFS.
    local _chevron_jobs job_count=0
    _chevron_jobs=$(jobs -rp 2>/dev/null; jobs -sp 2>/dev/null)
    if [[ -n "$_chevron_jobs" ]]; then
        _chevron_jobs=${_chevron_jobs//[!$'\n']/}
        job_count=$(( ${#_chevron_jobs} + 1 ))
    fi
    local chevron_output
    chevron_output="$(CHEVRON_SHELL=bash CHEVRON_CMD_RAN=$cmd_ran CHEVRON_CMD_END=$cmd_end chevron prompt 20 "$exit_status" "$duration_ms" "$job_count")"
    # Wrap PS1 in OSC 133 A/B markers when enabled. The `\[…\]` brackets
    # tell bash's prompt-width tracker that the escape bytes are
    # zero-width; without them, line editing miscounts columns.
    # Expand this variable once at display time. Bash does not recursively
    # evaluate command substitutions or prompt backslash escapes in its value.
    _chevron_bash_body="${chevron_output%%$'\n'*}"
    # In front of the body, invisibly: note the history number the next
    # saved line will get (bash decodes `\!` before it expands the
    # arithmetic). _chevron_publish_start reads it.
    local _chevron_ps1_body='${_chevron_arm[$((_chevron_hist_next=\!,0))]-}${_chevron_bash_body}'
    if ! shopt -q promptvars; then
        # With expansion disabled, only Bash's prompt backslash decoder runs.
        _chevron_ps1_body=${_chevron_bash_body//\\/\\\\}
        # Bash 3.2 quotes raw Readline markers during that pass, leaking
        # control bytes and counting color codes as columns. Insert Bash's
        # width escapes after protecting literal backslashes in user text.
        local _chevron_open='\[' _chevron_close='\]'
        _chevron_ps1_body=${_chevron_ps1_body//$'\001'/$_chevron_open}
        _chevron_ps1_body=${_chevron_ps1_body//$'\002'/$_chevron_close}
    fi
    if [[ "${CHEVRON_OSC133:-1}" != "0" ]]; then
        PS1=$'\\[\e]133;A\a\\]'"$_chevron_ps1_body"$' \\[\e]133;B\a\\]'
    else
        PS1="$_chevron_ps1_body "
    fi
    if [[ -n "${TMUX-}" && -n "${TMUX_PANE-}" && "$chevron_output" == *$'\n'* ]]; then
        _chevron_set_tmux_title "${chevron_output#*$'\n'}"
    fi
    # Without promptvars Bash prints the arithmetic expression literally.
    # Keep the user's PS0 and OSC marker, and let the late hook arm DEBUG.
    if shopt -q promptvars; then
        local _chevron_stamp=
        [[ -n "${EPOCHREALTIME-}" ]] && _chevron_stamp=',_chevron_ps0_us=${EPOCHREALTIME/[.,]/}'
        PS0=$_chevron_user_ps0'${_chevron_arm[$((_chevron_armed=1'$_chevron_stamp',0))]-}'
    else
        PS0=$_chevron_user_ps0
    fi
    [[ "${CHEVRON_OSC133:-1}" != "0" ]] && PS0+='\e]133;C\a'
    _chevron_installed_ps0=$PS0
}
# Where PS0 cannot arm preexec — bash before 4.4 has none, and without
# promptvars its expansion never runs — the LAST statement of
# PROMPT_COMMAND does: armed any earlier, the hooks after ours
# (`history -a`, direnv) took the arm for themselves and no command of
# the user's was ever recorded or timed. What this path cannot see:
# OSC 133 C, and lines that are only a subshell.
_chevron_late_arm() {
    if ! shopt -q promptvars; then
        # PS1 cannot take the history number. Sample after existing
        # prompt hooks, which may import or add history of their own.
        local _chevron_last
        _chevron_last=$(HISTTIMEFORMAT= builtin history 1)
        _chevron_last=${_chevron_last#"${_chevron_last%%[![:space:]]*}"}
        _chevron_last=${_chevron_last%%[!0-9]*}
        _chevron_hist_next=$(( ${_chevron_last:-0} + 1 ))
        _chevron_armed=2
        return
    fi
    if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
        _chevron_armed=2
    fi
}
# Run first, to see the command's `$?`; hooks installed earlier
# (direnv, `history -a`) keep running after it. An array keeps its
# other elements, and the hook joins element 0: bash before 5.1 runs
# only that one.
# Re-sourcing must not fold our own OSC marker into the user's PS0.
if [[ -z "${_chevron_installed_ps0+x}" || "${PS0-}" != "$_chevron_installed_ps0" ]]; then
    _chevron_user_ps0=${PS0-}
    _chevron_user_ps0=${_chevron_user_ps0%%'${_chevron_arm['*}
fi
if [[ "${PROMPT_COMMAND[*]-}" != *_chevron_precmd* ]]; then
    if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
        PROMPT_COMMAND[0]="_chevron_precmd${PROMPT_COMMAND[0]:+;${PROMPT_COMMAND[0]}}"
    else
        PROMPT_COMMAND="_chevron_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
    fi
fi
# A newline joins the late arm on — the existing value may end in `;`.
# Bash 5.1 runs every element of an array; before that, only element 0.
if [[ "${PROMPT_COMMAND[*]-}" != *_chevron_late_arm* ]]; then
    if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]] \
        && (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        PROMPT_COMMAND[${#PROMPT_COMMAND[@]}]=_chevron_late_arm
    else
        PROMPT_COMMAND=$PROMPT_COMMAND$'\n'_chevron_late_arm
    fi
fi
# Session id for the command-lifecycle hooks (chevron-1yn). One per
# shell process; stays unset when CHEVRON_HISTORY=0 so the trap/PROMPT_COMMAND
# bookkeeping short-circuits without forking.
if [[ "${CHEVRON_HISTORY:-1}" != "0" && -z "${_chevron_session_id-}" ]]; then
    _chevron_session_id=$(chevron event new-session 2>/dev/null)
fi
# Last: every statement after the trap is one it would fire for.
trap '_chevron_preexec "$_"' DEBUG
"#;

/// Fish init using `ShellConfig::default()`.
#[must_use]
pub fn init_fish() -> String {
    init_fish_with(&ShellConfig::default())
}

/// Fish init with a config-derived preamble. Fish uses a different
/// set-if-unset idiom (`set -q VAR; or set -gx VAR value`).
#[must_use]
pub fn init_fish_with(cfg: &ShellConfig) -> String {
    format!("{}{}", shell_preamble_fish(cfg), BODY_FISH)
}

const BODY_FISH: &str = r#"# One OSC 133 semantic-prompt marker — unless the user opted out, or
# fish marks prompts itself (the mark-prompt feature, on since fish
# 4.0; `status test-feature` answers 2 for a name it does not know).
# Printed on top of fish's own, every marker reached the terminal
# twice, and a second D reads as a second command ending.
function _chevron_mark
    test "$CHEVRON_OSC133" != "0"
    and not status test-feature mark-prompt 2>/dev/null
    and printf '\e]133;%s\a' $argv[1]
end

# Retitle this shell's tmux pane and window, unless a priority title
# holds the window. Target the pane: without -t, a tmux command run from
# a pane acts on the session's current window and its active pane. tmux
# reads an argument that ends in ';' as a command separator and drops
# the ';', so a title that ends in one passes it as '\;'.
function _chevron_set_tmux_title
    set -l title $argv[1]
    if string match -q -- '*;' $title
        set title (string sub -l (math (string length -- $title) - 1) -- $title)'\;'
    end
    set -l priority (tmux show-options -w -t "$TMUX_PANE" -v @priority_title 2>/dev/null)
    test -z "$priority"; or return 0
    tmux set-option -p -t "$TMUX_PANE" @custom_title "" \; set-option -p -t "$TMUX_PANE" @dir_title "$title" \; rename-window -t "$TMUX_PANE" "$title"
end

function fish_prompt
    # $status FIRST: every statement resets it — an `if` whose condition
    # is false included. Read below the transient branch, it was 0 for
    # every prompt: no error colour, no exit code, whatever the command
    # had returned.
    set -l exit_status $status
    # Transient branch: short prompt fired when the user hits Enter.
    # _chevron_transient_enter sets the flag and forces a repaint
    # before executing the command. We unset the flag here so the next
    # full prompt (after the command runs) renders normally.
    #
    # By design, the fish transient chevron stays neutral (no
    # green/red exit-status colour). The about-to-run command's exit
    # status is unknowable at collapse time, and fish lacks a
    # timeout-capable `read` builtin to safely query DSR for the
    # post-exec cursor-rewrite that zsh uses. We prefer an honest
    # neutral chevron over a coloured guess that might lie.
    if set -q _chevron_transient_show
        set -e _chevron_transient_show
        _chevron_mark A
        echo -n '❯ '
        _chevron_mark B
        return
    end

    set -g _chevron_last_exit $exit_status
    # Not $CMD_DURATION directly: fish keeps the last command's value
    # across empty Enters, which re-showed a stale duration segment.
    set -l duration_ms $_chevron_duration
    test -z "$duration_ms"; and set duration_ms 0
    set -l job_count (count (jobs -p 2>/dev/null))
    set -l chevron_output (CHEVRON_SHELL=fish CHEVRON_CMD_RAN="$_chevron_after_cmd" command chevron prompt 20 $exit_status $duration_ms $job_count)
    set -l lines (string split \n -- $chevron_output)
    _chevron_mark A
    echo -n "$lines[1] "
    _chevron_mark B
    if set -q TMUX; and test -n "$TMUX_PANE"; and test (count $lines) -gt 1
        _chevron_set_tmux_title "$lines[2]"
    end
end

# Once per new prompt (the fish_prompt EVENT does not fire on repaints):
# the duration belongs to the prompt right after a command ran, and is
# zero for a prompt that follows an empty Enter.
function _chevron_new_prompt --on-event fish_prompt
    if set -q _chevron_cmd_ran
        set -e _chevron_cmd_ran
        set -g _chevron_duration $CMD_DURATION
        set -g _chevron_after_cmd 1
    else
        set -g _chevron_duration 0
        set -g _chevron_after_cmd 0
    end
end

# Pre-execution: emit OSC 133 C so the terminal knows command output is
# about to start.
function _chevron_preexec --on-event fish_preexec
    _chevron_mark C
    # Command lifecycle hook (chevron-1yn). fish_preexec passes the
    # literal command line as $argv[1]. Skip when CHEVRON_HISTORY=0,
    # empty cmd, or leading-space (ignorespace convention).
    set -e _chevron_cmd_id
    if test "$CHEVRON_HISTORY" != "0"
        and test -n "$argv[1]"
        and not string match -q ' *' -- "$argv[1]"
        set -g _chevron_cmd_id (chevron event cmd-start "$_chevron_session_id" "$PWD" "$argv[1]")
    end
end

# Post-execution duration tag: fish exposes $CMD_DURATION directly, so we
# can hook fish_postexec without the timestamp arithmetic zsh needs.
function _chevron_postexec --on-event fish_postexec
    # Capture $status FIRST — every later command resets it.
    set -l exit_status $status
    set -g _chevron_cmd_ran 1
    # Belt-and-suspenders flag clear: fish_prompt normally consumes it
    # at the repaint, but an execute that skipped the repaint must not
    # leave it armed for the next prompt.
    set -e _chevron_transient_show
    # OSC 133 D: previous command finished.
    _chevron_mark "D;$exit_status"
    # Command lifecycle finish event (chevron-1yn). Mirrors fish_preexec:
    # only emit if cmd-start stashed an id (history enabled, non-empty,
    # non-ignorespace command). $CMD_DURATION is in ms already.
    if set -q _chevron_cmd_id
        chevron event cmd-end "$_chevron_cmd_id" "$exit_status" "$CMD_DURATION"
        set -e _chevron_cmd_id
    end
    test "$CHEVRON_TRANSIENT" = "0"; and return
    set -l threshold $CHEVRON_TRANSIENT_DURATION_MS
    test -z "$threshold"; and set threshold 2000
    test $CMD_DURATION -lt $threshold; and return
    # floor(): `math` divides in floating point, and printf %d rejects
    # a fractional operand ("value not completely converted").
    if test $CMD_DURATION -ge 60000
        set -l mins (math "floor($CMD_DURATION / 60000)")
        set -l rem (math "floor(($CMD_DURATION % 60000) / 1000)")
        printf '\033[2m %dm %ds\033[0m\n' $mins $rem
    else
        set -l secs (math "floor($CMD_DURATION / 1000)")
        set -l frac (math "floor(($CMD_DURATION % 1000) / 100)")
        printf '\033[2m %d.%ds\033[0m\n' $secs $frac
    end
end

# Transient prompt: bind Enter to a wrapper that flips the flag,
# repaints (which re-runs fish_prompt -> short form), and then executes.
# The deferred-event ordering matters here: `commandline -f` schedules
# operations to run after the current binding returns, so the flag stays
# set when fish_prompt fires for the repaint, then the execute follows.
#
# Collapse only when the line will actually execute (gating ported from
# starship and oh-my-posh):
#   - with the completion pager open, Enter selects an entry — never
#     collapse;
#   - an incomplete buffer (open quote, unterminated block) makes
#     `execute` insert a newline instead of running — collapsing would
#     strand a bare chevron over a buffer still being edited;
#   - a syntactically valid or empty line really executes — collapse.
function _chevron_transient_enter
    if commandline --paging-mode
        commandline -f execute
        return
    end
    if commandline --is-valid; or test -z (commandline --current-buffer | string collect)
        set -g _chevron_transient_show 1
        commandline -f repaint
    end
    commandline -f execute
end
# fish_prompt consumes the flag at the repaint; this covers paths where
# that repaint never happens (line cancelled with ^C) so a stale flag
# cannot collapse the NEXT prompt.
function _chevron_transient_cancel --on-event fish_cancel
    set -e _chevron_transient_show
end
if test "$CHEVRON_TRANSIENT" != "0"
    bind \r _chevron_transient_enter
    bind \n _chevron_transient_enter
    # vi-mode users hit Enter from insert (and occasionally visual)
    # mode; the default-mode binding above does not cover those maps.
    bind -M insert \r _chevron_transient_enter
    bind -M insert \n _chevron_transient_enter
    bind -M visual \r _chevron_transient_enter
end
# Session id for the command-lifecycle hooks (chevron-1yn). Once per
# fish process; stays unset when CHEVRON_HISTORY=0 so the hooks
# short-circuit without forking.
if test "$CHEVRON_HISTORY" != "0"; and not set -q _chevron_session_id
    set -g _chevron_session_id (chevron event new-session 2>/dev/null)
end
"#;

// ── preamble generators ────────────────────────────────────────────────────

/// Generates a sh/bash/zsh preamble that exports defaults for the
/// `CHEVRON_*` env vars. `${VAR-default}` returns the existing value if
/// set (even if empty) and the default otherwise, so an `export` set
/// before sourcing this script still wins (env > config > default).
///
/// We avoid the seemingly-cleaner `: "${VAR:=value}"` idiom because the
/// `:` builtin is commonly aliased in user dotfiles (e.g., `alias :='cd
/// ..'` for quick directory-up navigation). Alias expansion in zsh runs
/// before builtin dispatch, so the `:` lines would expand to `cd ..` and
/// every preamble line would emit a `string not in pwd: ..` error
/// (chevron-8dt). Direct assignment bypasses the alias entirely.
fn shell_preamble_posix(cfg: &ShellConfig) -> String {
    let mut out = String::with_capacity(384);
    let _ = writeln!(
        out,
        "# Generated by `chevron init` — env vars override these defaults."
    );
    write_posix_default(&mut out, "CHEVRON_OSC133", bool_to_shell(cfg.osc133));
    write_posix_default(&mut out, "CHEVRON_TRANSIENT", bool_to_shell(cfg.transient));
    write_posix_default(
        &mut out,
        "CHEVRON_TRANSIENT_DURATION_MS",
        &cfg.transient_duration_ms.to_string(),
    );
    write_posix_default(&mut out, "CHEVRON_HISTORY", bool_to_shell(cfg.history));
    write_posix_default(&mut out, "CHEVRON_LIVE", bool_to_shell(cfg.live));
    write_posix_default(&mut out, "CHEVRON_LIVE_SCOPE", "cwd");
    out.push('\n');
    out
}

fn write_posix_default(out: &mut String, var: &str, value: &str) {
    let _ = writeln!(out, "export {var}=\"${{{var}-{value}}}\"");
}

/// Generates the fish equivalent of the posix preamble. fish has no `:=`
/// expansion, so we use `set -q VAR; or set -gx VAR value`.
fn shell_preamble_fish(cfg: &ShellConfig) -> String {
    let mut out = String::with_capacity(512);
    let _ = writeln!(
        out,
        "# Generated by `chevron init` — env vars override these defaults."
    );
    write_fish_default(&mut out, "CHEVRON_OSC133", bool_to_shell(cfg.osc133));
    write_fish_default(&mut out, "CHEVRON_TRANSIENT", bool_to_shell(cfg.transient));
    write_fish_default(
        &mut out,
        "CHEVRON_TRANSIENT_DURATION_MS",
        &cfg.transient_duration_ms.to_string(),
    );
    write_fish_default(&mut out, "CHEVRON_HISTORY", bool_to_shell(cfg.history));
    write_fish_default(&mut out, "CHEVRON_LIVE", bool_to_shell(cfg.live));
    write_fish_default(&mut out, "CHEVRON_LIVE_SCOPE", "cwd");
    out.push('\n');
    out
}

fn write_fish_default(out: &mut String, var: &str, value: &str) {
    let _ = writeln!(out, "set -q {var}; or set -gx {var} {value}");
}

const fn bool_to_shell(v: bool) -> &'static str {
    if v { "1" } else { "0" }
}

#[cfg(test)]
mod tests {
    use super::{
        init_bash, init_bash_with, init_fish, init_fish_with, init_zsh, init_zsh_with,
        shell_preamble_fish, shell_preamble_posix,
    };
    use crate::config::ShellConfig;

    // ── config-driven preamble ────────────────────────────────────────────

    #[test]
    fn retired_async_render_does_not_affect_other_shell_defaults() {
        let cfg: crate::config::Config =
            toml::from_str("[shell]\nasync_render = true\nlive = true\nhistory = false").unwrap();
        assert!(cfg.shell.live);
        assert!(!cfg.shell.history);
        for preamble in [
            shell_preamble_posix(&cfg.shell),
            shell_preamble_fish(&cfg.shell),
        ] {
            assert!(!preamble.contains("CHEVRON_ASYNC"), "{preamble}");
            assert!(preamble.contains("CHEVRON_LIVE"));
        }
    }

    #[test]
    fn posix_preamble_defaults_match_today() {
        let out = shell_preamble_posix(&ShellConfig::default());
        assert!(out.contains("export CHEVRON_OSC133=\"${CHEVRON_OSC133-1}\""));
        assert!(out.contains("export CHEVRON_TRANSIENT=\"${CHEVRON_TRANSIENT-1}\""));
        assert!(out.contains(
            "export CHEVRON_TRANSIENT_DURATION_MS=\"${CHEVRON_TRANSIENT_DURATION_MS-2000}\""
        ));
        assert!(out.contains("export CHEVRON_HISTORY=\"${CHEVRON_HISTORY-1}\""));
        assert!(out.contains("export CHEVRON_LIVE=\"${CHEVRON_LIVE-0}\""));
        assert!(out.contains("export CHEVRON_LIVE_SCOPE=\"${CHEVRON_LIVE_SCOPE-cwd}\""));
    }

    #[test]
    fn posix_preamble_reflects_config_overrides() {
        let cfg = ShellConfig {
            osc133: false,
            transient: false,
            transient_duration_ms: 500,
            history: false,
            live: true,
        };
        let out = shell_preamble_posix(&cfg);
        assert!(out.contains("export CHEVRON_OSC133=\"${CHEVRON_OSC133-0}\""));
        assert!(out.contains("export CHEVRON_TRANSIENT=\"${CHEVRON_TRANSIENT-0}\""));
        assert!(out.contains(
            "export CHEVRON_TRANSIENT_DURATION_MS=\"${CHEVRON_TRANSIENT_DURATION_MS-500}\""
        ));
        assert!(out.contains("export CHEVRON_HISTORY=\"${CHEVRON_HISTORY-0}\""));
        assert!(out.contains("export CHEVRON_LIVE=\"${CHEVRON_LIVE-1}\""));
    }

    #[test]
    fn posix_preamble_does_not_invoke_colon_builtin() {
        // Regression: `:` is commonly aliased to `cd ..` in dotfiles.
        // Lines starting with `:` would alias-expand and break (chevron-8dt).
        let out = shell_preamble_posix(&ShellConfig::default());
        for line in out.lines() {
            let trimmed = line.trim_start();
            assert!(
                !trimmed.starts_with(": "),
                "preamble must not start lines with `: ` (alias collision risk): {line:?}"
            );
        }
    }

    #[test]
    fn fish_preamble_uses_set_q_or_set_gx() {
        let out = shell_preamble_fish(&ShellConfig::default());
        assert!(out.contains("set -q CHEVRON_OSC133; or set -gx CHEVRON_OSC133 1"));
        assert!(out.contains("set -q CHEVRON_TRANSIENT; or set -gx CHEVRON_TRANSIENT 1"));
        assert!(out.contains(
            "set -q CHEVRON_TRANSIENT_DURATION_MS; or set -gx CHEVRON_TRANSIENT_DURATION_MS 2000"
        ));
    }

    #[test]
    fn init_zsh_with_prepends_preamble_before_body() {
        let out = init_zsh_with(&ShellConfig::default());
        let preamble_idx = out.find("export CHEVRON_OSC133").expect("preamble missing");
        let body_idx = out.find("_chevron_preexec").expect("body missing");
        assert!(preamble_idx < body_idx, "preamble must come before body");
    }

    #[test]
    fn init_bash_with_uses_posix_preamble() {
        let out = init_bash_with(&ShellConfig::default());
        assert!(out.contains("export CHEVRON_OSC133=\"${CHEVRON_OSC133-1}\""));
        assert!(out.contains("PROMPT_COMMAND=\"_chevron_precmd"));
    }

    #[test]
    fn init_fish_with_uses_fish_preamble() {
        let out = init_fish_with(&ShellConfig::default());
        assert!(out.contains("set -q CHEVRON_OSC133"));
        assert!(out.contains("function fish_prompt"));
    }

    #[test]
    fn init_zsh_zero_arg_matches_default_with() {
        assert_eq!(init_zsh(), init_zsh_with(&ShellConfig::default()));
    }

    #[test]
    fn zsh_precmd_emits_osc7_cwd_by_default() {
        // OSC 7 lets `chevron host` (and terminals) track the cwd across
        // `cd`. Default on, gated for opt-out (chevron-dw5.2.1).
        let out = init_zsh();
        assert!(
            out.contains(r"]7;file://"),
            "zsh init should emit an OSC 7 cwd report"
        );
        assert!(
            out.contains("CHEVRON_OSC7"),
            "OSC 7 emission must be opt-out-able via CHEVRON_OSC7"
        );
    }

    #[test]
    fn init_bash_zero_arg_matches_default_with() {
        assert_eq!(init_bash(), init_bash_with(&ShellConfig::default()));
    }

    #[test]
    fn init_fish_zero_arg_matches_default_with() {
        assert_eq!(init_fish(), init_fish_with(&ShellConfig::default()));
    }

    // ── instant prompt (chevron-nf8) ──────────────────────────────────────

    #[test]
    fn instant_prompt_snippet_has_detection_marker() {
        let snippet = super::init_zsh_instant_prompt();
        assert!(
            snippet.contains(super::INSTANT_PROMPT_MARKER),
            "snippet must contain the marker so doctor can detect it"
        );
    }

    #[test]
    fn instant_prompt_snippet_is_comment_only() {
        // The v1 block read `${XDG_RUNTIME_DIR:-/tmp}/chevron-$UID/last-prompt`
        // and painted its bytes with `print -P`. The replacement must contain
        // nothing zsh executes.
        let snippet = super::init_zsh_instant_prompt();
        for line in snippet.lines().filter(|l| !l.trim().is_empty()) {
            assert!(
                line.starts_with('#'),
                "executable line in the no-op snippet: {line:?}"
            );
        }
        for forbidden in ["last-prompt", "$(<", "print -", "exec ", "XDG_RUNTIME_DIR"] {
            assert!(
                !snippet.contains(forbidden),
                "no-op snippet must not contain {forbidden:?}"
            );
        }
    }

    #[test]
    fn instant_prompt_snippet_does_not_carry_the_legacy_marker() {
        // Doctor scans startup files for the v1 marker; the v2 block must
        // not trigger that scan by quoting it.
        let snippet = super::init_zsh_instant_prompt();
        assert!(!snippet.contains(super::LEGACY_INSTANT_PROMPT_MARKER));
        assert_ne!(
            super::INSTANT_PROMPT_MARKER,
            super::LEGACY_INSTANT_PROMPT_MARKER
        );
    }

    #[test]
    fn zsh_precmd_takeover_block_present_in_body() {
        // Takeover block must be inside _chevron_precmd, before the OSC 133 D
        // emission for the just-finished command.
        let out = init_zsh();
        assert!(
            out.contains("Instant-prompt takeover"),
            "takeover block must be present"
        );
        assert!(
            out.contains("if [[ -n \"$_chevron_instant_active\" ]]"),
            "takeover must gate on the activation flag"
        );
        // exit_status must be captured BEFORE takeover (cat in takeover
        // would clobber $? otherwise).
        let body = out;
        let exit_idx = body
            .find("local exit_status=$?")
            .expect("exit_status capture");
        let takeover_idx = body
            .find("if [[ -n \"$_chevron_instant_active\" ]]")
            .expect("takeover gate");
        assert!(
            exit_idx < takeover_idx,
            "exit_status must be captured before the takeover clobbers $?"
        );
    }

    #[test]
    fn zsh_precmd_takeover_emits_osc133_d_under_gate() {
        let out = init_zsh();
        assert!(
            out.contains("printf '\\e]133;D;0\\a'"),
            "takeover must emit OSC 133 D to close the instant prompt region"
        );
    }

    #[test]
    fn zsh_precmd_takeover_clears_cached_paint() {
        let out = init_zsh();
        // \r\e[2K returns to col 1 and clears the cached prompt line.
        assert!(
            out.contains("print -n -- $'\\r\\e[2K'"),
            "takeover must clear the cached prompt line"
        );
    }

    #[test]
    fn zsh_precmd_takeover_unsets_state_vars() {
        let out = init_zsh();
        assert!(out.contains("unset _chevron_instant_active"));
        assert!(out.contains("_chevron_instant_buf"));
        assert!(out.contains("_chevron_instant_orig_stdout"));
        assert!(out.contains("_chevron_instant_orig_stderr"));
    }

    // ── original body assertions (preamble doesn't affect these) ──────────

    /// Body of a `name() { ... }` zsh function in the init script, up to
    /// the first un-indented closing brace.
    fn body_of<'a>(script: &'a str, header: &str) -> &'a str {
        let start = script.find(header).expect("function exists");
        let end = script[start..]
            .find("\n}\n")
            .map(|i| start + i)
            .expect("function closes");
        &script[start..end]
    }

    #[test]
    fn zsh_query_row_skips_when_typeahead_pending() {
        // `read -d 'R'` consumes everything queued ahead of the DSR
        // response: typed-ahead commands were swallowed (parked in the
        // next edit buffer, never executed) and a typed `R` left a stale
        // response behind to mis-row the next cycle's rewrite. The probe
        // must come before the query so we never race user input.
        let out = init_zsh();
        let body = body_of(&out, "_chevron_query_row() {");
        let probe = body.find("zselect -t 0 -r").expect("pending-input probe");
        let query = body.find(r"printf '\e[6n'").expect("DSR query");
        assert!(probe < query, "probe must run before the query is emitted");
        assert!(
            out.contains("zmodload -F zsh/zselect b:zselect"),
            "zselect builtin must be loaded at init"
        );
    }

    #[test]
    fn zsh_query_row_owns_tty_state() {
        // -echo must flip BEFORE the query leaves: response bytes that
        // arrive ahead of the read are kernel-echoed at the cursor
        // (`^[[12;34R`) otherwise. precmd's query historically ran
        // without this guard — keeping the stty dance inside the helper
        // covers every caller.
        let out = init_zsh();
        let body = body_of(&out, "_chevron_query_row() {");
        let echo_off = body.find("stty -echo -icanon").expect("echo guard");
        let query = body.find(r"printf '\e[6n'").expect("DSR query");
        assert!(echo_off < query, "-echo must be set before the query");
        // `stty -`/`$(stty` rather than bare `stty`: the preexec comment
        // block legitimately mentions Ghostty.
        let pre = body_of(&out, "_chevron_preexec() {");
        assert!(
            !pre.contains("stty -") && !pre.contains("$(stty"),
            "preexec must not duplicate the tty dance outside the helper"
        );
    }

    #[test]
    fn zsh_rewrite_only_after_real_collapse() {
        // Alternate accept widgets (accept-and-hold, custom widgets
        // calling .accept-line) bypass the override: the full prompt is
        // still on screen, and a rewrite sized for the collapsed line
        // would erase the wrong span over it. The row save (and with it
        // the rewrite) must be gated on the collapse having painted.
        let out = init_zsh();
        let widget = body_of(&out, "_chevron_accept_line() {");
        assert!(
            widget.contains("_chevron_transient_collapsed=1"),
            "accept-line override must record that the collapse painted"
        );
        let pre = body_of(&out, "_chevron_preexec() {");
        assert!(
            pre.contains(r#"-n "$_chevron_transient_collapsed""#),
            "preexec row save must be gated on the collapse flag"
        );
        assert!(
            out.contains("_chevron_transient_collapsed\n")
                || out.contains("_chevron_transient_collapsed "),
            "the flag must be cleared every cycle"
        );
    }

    #[test]
    fn zsh_async_reset_prompt_skips_ps2_continuations() {
        // reset-prompt during a PS2 continuation corrupts the secondary
        // prompt — and $CONTEXT alone cannot stand guard: ZLE maps its
        // widget specials only inside widgets, so in the `zle -F` fd
        // handler CONTEXT expands empty and `!= cont` always passed
        // (chevron-ffu.2.1; e2e: shell_pty.rs::
        // live_event_during_ps2_continuation_is_harmless). The callback
        // must capture the interactive parser state (%_) on a bare stack
        // and gate the repaint on both.
        let out = init_zsh();
        let cb_start = out.find("_chevron_async_callback() {").unwrap();
        let cb_end = out[cb_start..].find("\n}\n").map(|i| cb_start + i).unwrap();
        let body = &out[cb_start..cb_end];
        let capture = body
            .find(r#"local _chevron_cb_parser_ctx="${(%):-%_}""#)
            .expect("callback must capture %_ before doing anything else");
        let read = body
            .find("cat <&$fd")
            .expect("callback reads the refresh from the fd");
        assert!(
            capture < read,
            "the %_ capture must precede the fd read (a bare stack is the point)"
        );
        assert!(
            body.contains(
                r#"[[ "$CONTEXT" == "cont" || -n "$_chevron_cb_parser_ctx" ]] && return"#
            ),
            "async callback must skip reset-prompt during PS2 (CONTEXT for \
             widget contexts, captured %_ for fd-handler contexts)"
        );
    }

    #[test]
    fn zsh_async_callback_drops_results_in_accept_window() {
        // The generation stamp only advances in precmd, so a refresh
        // landing between accept-line and the next precmd passes the
        // stale guard — and repainting there draws a full prompt over
        // the just-collapsed line (chevron-6tc). The collapse flag
        // brackets that window; the callback must drop results inside
        // it, before any PROMPT mutation.
        let out = init_zsh();
        let cb = body_of(&out, "_chevron_async_callback() {");
        let gen_guard = cb
            .find(r#"[[ "$generation" == "$_chevron_async_gen""#)
            .expect("generation stale guard");
        let collapse_guard = cb
            .find(r#"-n "$_chevron_transient_collapsed" ]] && return"#)
            .expect("accept-window guard");
        let prompt_set = cb.find("PROMPT=").expect("PROMPT assignment");
        assert!(
            gen_guard < collapse_guard && collapse_guard < prompt_set,
            "accept-window guard must sit between the stale guard and the repaint"
        );
    }

    #[test]
    fn fish_transient_gates_on_validity_and_pager() {
        // Ported from starship/oh-my-posh: Enter with the completion
        // pager open selects an entry (never collapse); an incomplete
        // buffer inserts a newline instead of executing (collapsing
        // would strand a bare chevron over a live multiline edit); a
        // cancelled line must drop the armed flag.
        let out = init_fish();
        assert!(out.contains("commandline --paging-mode"));
        assert!(out.contains("commandline --is-valid"));
        assert!(out.contains("--on-event fish_cancel"));
        assert!(
            out.contains(r"bind -M insert \r _chevron_transient_enter"),
            "vi insert mode needs its own Enter binding"
        );
    }

    #[test]
    fn zsh_tty_dances_are_interrupt_safe() {
        // ^C during the exchange unwinds the hook chain mid-function;
        // only an always-block guarantees the stty restore and fd close
        // still run. Without it the terminal is left raw with echo off,
        // and the next exchange's `stty -g` save makes the wedge
        // permanent.
        let out = init_zsh();
        let query = body_of(&out, "_chevron_query_row() {");
        assert!(
            query.contains("} always {"),
            "query helper must restore the tty via an always-block"
        );
        let precmd = body_of(&out, "_chevron_precmd() {");
        assert!(
            precmd.contains("} always {"),
            "precmd sweep must restore the tty via an always-block"
        );
    }

    #[test]
    fn zsh_query_row_probes_raw_and_lingers_for_precmd() {
        let out = init_zsh();
        let body = body_of(&out, "_chevron_query_row() {");
        // Raw mode must precede the pending-input probe: select on a
        // canonical tty reports readability only at line boundaries, so
        // a cooked probe misses partial-line typeahead (paste leftovers
        // after an interactive `read -rs`) and the query then races
        // input the probe missed.
        let raw = body.find("stty -echo -icanon").expect("raw flip");
        let probe = body.find("zselect -t 0 -r").expect("probe");
        assert!(raw < probe, "raw mode must precede the probe");
        // Truncated typeahead needs its consumed delimiter restored,
        // never silently dropped — and the plain tail absorbed behind
        // the `R` must ride along so the burst keeps its typing order
        // (a split re-inject once EXECUTED the tail as its own command).
        assert!(
            body.contains(r#"print -z -- "$resp$_chevron_delimiter$_chevron_trunc_tail""#),
            "truncated typeahead must be re-injected whole, in order"
        );
        // precmd's rewrite query must linger on timeout: no sweep runs
        // between it and ZLE, so an unabsorbed straggler kernel-echoes.
        assert!(
            out.contains("_chevron_query_row 30"),
            "precmd's query must pass a linger window"
        );
    }

    #[test]
    fn zsh_exec_never_persists_stderr_suppression() {
        // A bare `exec` makes every redirection on it permanent: `exec
        // {fd}< /dev/tty 2>/dev/null` pointed the whole shell's stderr
        // at /dev/null from the first prompt cycle — error messages
        // vanished and ncurses reset/tset (which reach the terminal via
        // fd 2) aborted silently as "reset stopped working". Error
        // suppression on an exec must be scoped via a brace group.
        let out = init_zsh();
        assert!(
            out.contains("{ exec {fd}< /dev/tty } 2>/dev/null || return"),
            "query helper's tty open must scope its 2>/dev/null"
        );
        assert!(
            out.contains("if { exec {_chevron_sweep_fd}< /dev/tty } 2>/dev/null; then"),
            "precmd sweep's tty open must scope its 2>/dev/null"
        );
        // The instant-prompt fd restores must not end with a stderr
        // redirect: redirections apply left to right, so a trailing
        // 2>/dev/null is the final word on fd 2 and exec persists it.
        assert!(
            !out.contains(r#""$_chevron_instant_orig_stderr" 2>/dev/null"#),
            "instant takeover restore must not re-point fd 2 at /dev/null"
        );
        let snippet = super::init_zsh_instant_prompt();
        assert!(
            !snippet.contains(r#""$_chevron_instant_orig_stderr" 2>/dev/null"#),
            "zshexit restore must not re-point fd 2 at /dev/null"
        );
    }

    #[test]
    fn zsh_rewrite_skips_after_resize() {
        // A resize between preexec and precmd invalidates the saved row
        // and the wrap-span math (reflowing terminals rewrap the
        // transient; a new COLUMNS makes the erase loop eat rows the
        // transient never occupied).
        let out = init_zsh();
        assert!(
            out.contains(r#"_chevron_transient_save_geom="$COLUMNS:$LINES""#),
            "preexec must stash the geometry the transient was painted under"
        );
        assert!(
            out.contains(r#""$_chevron_transient_save_geom" == "$COLUMNS:$LINES""#),
            "precmd must compare geometry before rewriting"
        );
        assert!(
            out.contains("unset _chevron_transient_save_row _chevron_transient_save_geom"),
            "both saved values must be cleared every cycle"
        );
    }

    #[test]
    fn zsh_query_row_parses_last_csi_and_validates_row() {
        // Focus reports (`\e[I`) and other unsolicited input can land
        // ahead of the DSR response; parsing the FIRST CSI fed garbage
        // into arithmetic. Parse the last CSI, require a numeric row,
        // and never print -z anything containing ESC back into the
        // edit buffer.
        let out = init_zsh();
        let body = body_of(&out, "_chevron_query_row() {");
        assert!(
            body.contains(r#"payload="${resp##*$'\e['}""#),
            "payload must come from the last CSI in the buffer"
        );
        assert!(body.contains(r#"_chevron_is_cursor_report "$resp""#));
        let validator = body_of(&out, "_chevron_is_cursor_report() {");
        assert!(
            validator.contains(r"*$'\e['<->';'<->"),
            "row and column must be numeric"
        );
        assert!(
            body.contains(r#""$pre_esc" != *[^[:print:]$'\t\r\n']*"#),
            "control bytes (ESC reports, ^C) must never be re-injected into the edit buffer"
        );
    }

    #[test]
    fn zsh_query_row_tracks_inflight_responses() {
        // A read that times out leaves the response in flight; it can
        // land while ZLE owns the terminal, where split arrival across
        // KEYTIMEOUT self-inserts its tail (`1R`) into the command
        // line (caught by CI's slow runners, invisible locally). The
        // request must be flagged before reading so a timeout or
        // interrupt leaves it pending for the sweep.
        let out = init_zsh();
        let body = body_of(&out, "_chevron_query_row() {");
        assert!(
            body.contains("_chevron_dsr_inflight=1"),
            "a request must flag its in-flight response"
        );
        assert!(
            body.contains(r#"_chevron_dsr_inflight="""#),
            "successful read must clear the flag"
        );
        assert!(
            body.contains("_chevron_drain_reports $fd"),
            "successful read must absorb trailing duplicates"
        );
    }

    #[test]
    fn zsh_precmd_sweeps_inflight_response_before_zle() {
        let out = init_zsh();
        let body = body_of(&out, "_chevron_precmd() {");
        assert!(
            body.contains(r#"[[ -n "$_chevron_dsr_inflight""#),
            "precmd must check for an in-flight response"
        );
        assert!(
            body.contains("_chevron_finish_dsr_drain $_chevron_sweep_fd 30"),
            "sweep must wait up to 300 ms for the straggler"
        );
    }

    #[test]
    fn zsh_drain_consumes_only_escape_led_data() {
        // The drain must never eat user typeahead: only ESC-led report
        // data is consumed; the first plain byte is pushed back onto
        // the buffer stack (order-preserving) and draining stops.
        let out = init_zsh();
        let body = body_of(&out, "_chevron_drain_reports() {");
        assert!(body.contains(r"== $'\e'"), "must discriminate on ESC");
        assert!(
            body.contains(r#"print -z -- "$_chevron_first""#),
            "plain bytes must be pushed back, not eaten"
        );
    }

    #[test]
    fn zsh_rewrite_skips_multiline_input() {
        // The painted transient for PS2-continued input spans the
        // buffer's rows plus PS2 prefixes whose widths we can't
        // reconstruct; measuring only line one made the rewrite erase
        // the continuation row and paint a second copy of line one
        // there — a duplicated chevron.
        let out = init_zsh();
        assert!(
            out.contains(r#""$_chevron_cmd_title" != *$'\n'*"#),
            "precmd must skip the rewrite for multi-line input"
        );
    }

    #[test]
    fn zsh_rewrite_skips_zero_width_input_without_combining_chars() {
        // ZLE without COMBINING_CHARS paints zero-width characters
        // (combining accents, ZWJ) as visible `<xxxx>` widgets, so the
        // collapsed line's painted span cannot be reconstructed from
        // ${(m)#} cell math — the rewrite erased one row of a
        // five-row span and left duplicated chevrons. The rewrite must
        // scan for zero-width input and skip unless the option says
        // the terminal composes.
        let out = init_zsh();
        assert!(
            out.contains("[[ ! -o combining_chars"),
            "zero-width scan must be gated on the COMBINING_CHARS option"
        );
        assert!(
            out.contains(r"${(s::)_chevron_rewrite_cmd}"),
            "the guard must scan the rewrite command per character"
        );
        assert!(
            out.contains(r#"[[ -z "$_chevron_zero_width" ]] &&"#),
            "the rewrite must be gated on the zero-width flag"
        );
    }

    #[test]
    fn zsh_contains_hooks() {
        let out = init_zsh();
        assert!(out.contains("add-zsh-hook precmd _chevron_precmd"));
        assert!(out.contains("add-zsh-hook preexec _chevron_preexec"));
        assert!(out.contains("EPOCHREALTIME"));
        assert!(out.contains("chevron prompt"));
        assert!(
            out.contains("@priority_title"),
            "should check priority title"
        );
        assert!(out.contains("rename-window"), "should rename tmux window");
    }

    #[test]
    fn zsh_registers_transient_accept_line_widget() {
        let out = init_zsh();
        assert!(
            out.contains("zle -N accept-line _chevron_accept_line"),
            "expected zle widget registration"
        );
        assert!(
            out.contains("zle .reset-prompt"),
            "transient widget must reset-prompt before accept"
        );
    }

    #[test]
    fn zsh_transient_respects_opt_out_env_var() {
        let out = init_zsh();
        assert!(
            out.contains("CHEVRON_TRANSIENT"),
            "expected opt-out env var check"
        );
    }

    #[test]
    fn zsh_transient_initial_render_is_neutral() {
        // The accept-line widget draws a neutral chevron because exit
        // status isn't known yet at collapse time. precmd rewrites with
        // colour once the command finishes (chevron-4xq).
        let out = init_zsh();
        assert!(
            out.contains("_chevron_transient_prompt='❯ '"),
            "transient prompt should be a plain chevron, no %F{{...}} colour"
        );
        assert!(
            !out.contains("_chevron_transient_prompt='%F{green}"),
            "no exit-based colour stashed (that was the off-by-one bug)"
        );
    }

    #[test]
    fn zsh_preexec_captures_cursor_row_via_dsr() {
        // preexec captures the cursor row (one line below the painted
        // transient) so precmd can absolute-position back. Must be in
        // preexec, NOT in the accept-line widget — saving inside the
        // widget runs before ZLE has actually painted the transient.
        let out = init_zsh();
        let preexec_start = out.find("_chevron_preexec() {").unwrap();
        let preexec_end = out[preexec_start..]
            .find("\n}\n")
            .map(|i| preexec_start + i)
            .unwrap();
        let preexec_body = &out[preexec_start..preexec_end];
        assert!(
            preexec_body.contains("_chevron_query_row"),
            "preexec must call the DSR helper to capture cursor row"
        );
        assert!(
            preexec_body.contains("_chevron_transient_save_row"),
            "preexec must store the saved row for precmd to read"
        );
        // No DECSC inside the accept-line widget.
        let widget_start = out.find("_chevron_accept_line() {").unwrap();
        let widget_end = out[widget_start..]
            .find("\n}\n")
            .map(|i| widget_start + i)
            .unwrap();
        assert!(
            !out[widget_start..widget_end].contains(r"printf '\e7'"),
            "save must NOT be in the accept-line widget"
        );
    }

    #[test]
    fn zsh_precmd_color_corrects_via_absolute_positioning() {
        let out = init_zsh();
        // Pure DSR + absolute positioning. No DECSC/DECRC anywhere
        // in the rewrite block — some terminals (notably under tmux)
        // silently drop \e8.
        assert!(
            out.contains("_chevron_R_top"),
            "should compute the top row of the wrapped transient span"
        );
        assert!(
            out.contains(r"$'\e[2K\e[B'"),
            "should erase row-by-row down the span"
        );
        assert!(
            out.contains(r"\e[3%dm❯\e[0m"),
            "should emit colour code + chevron + reset"
        );
        // The format string MUST contain at least two `\e[%d;1H` — one
        // to land on the transient span, one to land back on the
        // next-prompt row after the rewrite.
        let format_str_count = out.matches(r"\e[%d;1H").count();
        assert!(
            format_str_count >= 2,
            "should absolute-position twice (transient then next-prompt), got {format_str_count}"
        );
    }

    #[test]
    fn zsh_rewrite_erases_full_wrapped_span() {
        // A command wider than the terminal wraps the collapsed
        // transient across several rows ending at R_saved-1. Erasing
        // only that last row left the earlier rows behind — duplicated
        // chevrons — while the rewrite re-wrapped into rows the next
        // prompt half-overwrote.
        let out = init_zsh();
        assert!(
            out.contains(r"${(m)#_chevron_rewrite_cmd}"),
            "span width must be measured in display cells, not bytes"
        );
        assert!(
            out.contains("repeat $_chevron_span"),
            "must erase one row per wrapped row"
        );
        assert!(
            out.contains("_chevron_R_saved - _chevron_span"),
            "rewrite must anchor at the top of the span"
        );
    }

    #[test]
    fn zsh_rewrite_does_not_rely_on_decrc_or_scosc() {
        // Both DECRC (\e8) and SCOSC (\e[s) have known portability
        // problems: DECRC silently dropped under tmux on some setups,
        // SCOSC aliased with DECSC's save slot on many terminals.
        // Search the actual printf format strings, not the explanatory
        // comments above the rewrite block.
        let out = init_zsh();
        let rewrite_start = out
            .find("Color-correct the transient prompt")
            .expect("rewrite block exists");
        // Skip the prose-comment lines; locate the printf invocation.
        let printf_start = out[rewrite_start..]
            .find("printf '")
            .map(|i| rewrite_start + i)
            .expect("rewrite printf exists");
        let printf_end = out[printf_start..]
            .find("' \\\n")
            .map_or(out.len(), |i| printf_start + i);
        let printf_fmt = &out[printf_start..printf_end];
        assert!(
            !printf_fmt.contains(r"\e8"),
            "rewrite printf must not use DECRC: {printf_fmt}"
        );
        assert!(
            !printf_fmt.contains(r"\e[s"),
            "rewrite printf must not use SCOSC: {printf_fmt}"
        );
        assert!(
            !printf_fmt.contains(r"\e[u"),
            "rewrite printf must not use SCORC: {printf_fmt}"
        );
    }

    #[test]
    fn zsh_loads_datetime_for_duration_tag() {
        // EPOCHREALTIME expands empty unless zsh/datetime is loaded;
        // without this line the duration tag was inert in any bare
        // .zshrc (caught end-to-end by the PTY harness). The -F p:
        // form loads only the parameter — no strftime builtin.
        let out = init_zsh();
        assert!(
            out.contains("zmodload -F zsh/datetime p:EPOCHREALTIME"),
            "init must load the EPOCHREALTIME parameter"
        );
    }

    #[test]
    fn zsh_duration_measures_command_only() {
        // The DSR exchange, stty forks, and drain in preexec — and the
        // sweep/rewrite in precmd — cost tens of milliseconds. With the
        // start timestamp taken first and the duration computed last,
        // that overhead was billed to the user's command: instant
        // builtins measured ~0.2s under a lowered threshold. Start is
        // stamped at the END of preexec, end at the TOP of precmd.
        let out = init_zsh();
        let pre = body_of(&out, "_chevron_preexec() {");
        assert!(
            pre.find("_chevron_query_row").unwrap()
                < pre.find("_chevron_cmd_start=$EPOCHREALTIME").unwrap(),
            "start timestamp must be stamped after the DSR machinery"
        );
        let pc = body_of(&out, "_chevron_precmd() {");
        assert!(
            pc.find("_chevron_cmd_end=$EPOCHREALTIME").unwrap()
                < pc.find("_chevron_query_row").unwrap(),
            "end timestamp must be captured before the rewrite machinery"
        );
    }

    #[test]
    fn zsh_emits_duration_tag_for_slow_commands() {
        let out = init_zsh();
        assert!(
            out.contains("CHEVRON_TRANSIENT_DURATION_MS"),
            "expected configurable duration threshold"
        );
        // The dim ANSI escape (CSI 2m) is the marker for the duration line.
        assert!(
            out.contains(r"\033[2m"),
            "duration line should use dim styling"
        );
    }

    #[test]
    fn zsh_duration_tag_respects_minute_threshold() {
        // For >= 60s commands the format switches to `Xm Ys` so the line
        // stays compact (`125.0s` is harder to scan than `2m 5s`).
        let out = init_zsh();
        assert!(out.contains("60000"), "expected the 60s pivot");
        assert!(out.contains("%dm %ds"), "expected minutes/seconds format");
        assert!(out.contains("%d.%ds"), "expected sub-minute decimal format");
    }

    #[test]
    fn zsh_duration_tag_disabled_with_transient() {
        // CHEVRON_TRANSIENT=0 turns off both transient AND duration. The
        // tag's emission is guarded by the same env check; check the
        // duration block sits inside that guard.
        let out = init_zsh();
        assert!(
            out.contains(r#"[[ "${CHEVRON_TRANSIENT:-1}" != "0" ]] && (( duration_ms >="#),
            "duration tag should be guarded by CHEVRON_TRANSIENT"
        );
    }

    #[test]
    fn zsh_precmd_never_reads_a_prompt_cache() {
        // The retired v1 fast path read the previous cycle's rendered prompt
        // from a shared file and installed it as PROMPT before refreshing.
        // Every cycle now renders from current context, and no cache
        // identifier may survive anywhere in the generated script.
        let out = init_zsh();
        for forbidden in ["CHEVRON_CACHE_FILE", "last-prompt", "sed -n"] {
            assert!(
                !out.contains(forbidden),
                "init script must not contain {forbidden:?}"
            );
        }
        // The v1 block's variable may appear only in the read-only test
        // that detects a still-pasted block and prints the removal notice.
        assert_eq!(
            out.matches("_chevron_cache_file").count(),
            1,
            "_chevron_cache_file may only be read by the v1 notice"
        );
        assert!(out.contains(
            "if [[ -n \"${_chevron_cache_file-}\" && \"${CHEVRON_NOTICE-}\" != \"0\" ]]; then"
        ));
        let precmd = body_of(&out, "_chevron_precmd() {");
        assert!(
            precmd.contains(
                "chevron_output=\"$(CHEVRON_CMD_RAN=$cmd_ran CHEVRON_CMD_END=$_chevron_cmd_end chevron prompt 20 $exit_status $duration_ms $job_count)\""
            ),
            "precmd must render synchronously every cycle"
        );
        // A call passes quoted arguments; a comment merely naming the
        // function (the live-callback note at the end of precmd) is fine.
        assert!(
            !precmd.contains("_chevron_start_async \""),
            "precmd must not spawn a background refresh from a cached prompt"
        );
    }

    #[test]
    fn zsh_live_refresh_spawns_a_plain_render() {
        let out = init_zsh();
        let start = body_of(&out, "_chevron_start_async() {");
        assert!(
            start.contains(
                "<(chevron prompt 20 \"$exit_status\" \"$duration_ms\" \"$job_count\" 2>/dev/null)"
            ),
            "background refresh must invoke a plain render with no cache environment"
        );
    }

    #[test]
    fn zsh_async_registers_zle_fd_callback() {
        let out = init_zsh();
        assert!(
            out.contains("zle -F"),
            "async machinery uses zle -F to watch the background process's stdout fd"
        );
        assert!(
            out.contains("_chevron_async_callback"),
            "callback function must be defined and registered"
        );
        assert!(
            out.contains("zle reset-prompt"),
            "callback must reset-prompt to make the redraw visible"
        );
    }

    #[test]
    fn zsh_async_uses_process_substitution_for_pipe() {
        // Process substitution is the simplest way to get a single fd
        // attached to the background process's stdout. Avoids mkfifo + fd
        // open ordering issues.
        let out = init_zsh();
        assert!(
            out.contains("exec {_chevron_async_fd}< <("),
            "should use `exec {{fd}}< <(cmd)` process substitution"
        );
    }

    #[test]
    fn zsh_async_callback_discards_stale_generations() {
        // A refresh spawned in cycle N can finish after cycle N+1 has
        // painted its prompt (typed-ahead `cd`, fast follow-up command):
        // applying it repainted the PREVIOUS directory/status over the
        // live prompt. Each cycle bumps a generation; callbacks from
        // older generations discard their result.
        let out = init_zsh();
        assert!(
            out.contains("(( _chevron_async_gen++ ))"),
            "precmd must bump the generation every cycle"
        );
        assert!(
            out.contains("_chevron_async_generations[$_chevron_async_fd]=$_chevron_async_gen"),
            "spawn must stamp the generation it belongs to"
        );
        let cb = body_of(&out, "_chevron_async_callback() {");
        assert!(
            cb.contains(r#"[[ "$generation" == "$_chevron_async_gen" && "$request" == "$_chevron_async_request_id" ]] || return"#),
            "callback must drop results from older generations"
        );
    }

    #[test]
    fn zsh_transient_chains_prior_accept_line_override() {
        // If another prompt tool (zsh-autosuggest etc.) already wrapped
        // accept-line, we must call through to it instead of clobbering.
        let out = init_zsh();
        assert!(
            out.contains("_chevron_orig_accept_line"),
            "should preserve prior accept-line override"
        );
        assert!(
            out.contains("widgets[accept-line]"),
            "should inspect the existing widget binding"
        );
    }

    #[test]
    fn bash_contains_prompt_command() {
        let out = init_bash();
        assert!(
            out.contains("PROMPT_COMMAND=\"_chevron_precmd"),
            "expected PROMPT_COMMAND"
        );
        assert!(
            out.trim_end()
                .ends_with(r#"trap '_chevron_preexec "$_"' DEBUG"#),
            "the DEBUG trap must be the script's last statement"
        );
        assert!(
            out.contains("CHEVRON_SHELL=bash"),
            "expected CHEVRON_SHELL=bash"
        );
        assert!(
            out.contains("chevron prompt"),
            "expected chevron prompt call"
        );
        assert!(out.contains("EPOCHREALTIME"), "expected EPOCHREALTIME");
        assert!(out.contains("rename-window"), "should rename tmux window");
    }

    #[test]
    fn bash_preexec_is_armed_from_ps0() {
        let out = init_bash();
        assert!(
            out.contains(r"PS0=$_chevron_user_ps0'${_chevron_arm[$((_chevron_armed=1'"),
            "PS0 should arm the one-shot preexec flag"
        );
        // ...and where PS0 cannot (bash < 4.4, promptvars off), the tail
        // of PROMPT_COMMAND does.
        assert!(out.contains("PROMPT_COMMAND=$PROMPT_COMMAND$'\\n'_chevron_late_arm"));
    }

    #[test]
    fn bash_emits_duration_tag_for_slow_commands() {
        let out = init_bash();
        assert!(
            out.contains("CHEVRON_TRANSIENT_DURATION_MS"),
            "expected configurable duration threshold"
        );
        assert!(
            out.contains(r"\033[2m"),
            "duration line should use dim styling"
        );
    }

    #[test]
    fn bash_duration_tag_respects_minute_threshold() {
        let out = init_bash();
        assert!(out.contains("60000"), "expected 60s pivot");
        assert!(out.contains("%dm %ds"), "expected minutes/seconds format");
        assert!(out.contains("%d.%ds"), "expected sub-minute decimal format");
    }

    #[test]
    fn bash_duration_tag_disabled_with_transient() {
        let out = init_bash();
        assert!(
            out.contains(r#"[[ "${CHEVRON_TRANSIENT:-1}" != "0" ]] && (( duration_ms >="#),
            "duration tag should be guarded by CHEVRON_TRANSIENT"
        );
    }

    #[test]
    fn zsh_emits_osc133_markers_by_default() {
        let out = init_zsh();
        // C in preexec, D in precmd, A+B wrapping PROMPT.
        assert!(
            out.contains(r"printf '\e]133;C\a'"),
            "preexec should emit OSC 133 C"
        );
        assert!(
            out.contains(r"printf '\e]133;D;%d\a'"),
            "precmd should emit OSC 133 D with exit status"
        );
        assert!(
            out.contains(r"\e]133;A\a") && out.contains(r"\e]133;B\a"),
            "PROMPT helper should reference A and B markers"
        );
    }

    #[test]
    fn zsh_osc133_markers_are_width_bracketed() {
        // zsh's `%{...%}` tells the prompt-width tracker the bytes are
        // zero-width. Without it, cursor column drifts on every prompt.
        let out = init_zsh();
        assert!(
            out.contains(r"%{\e]133;A\a%}") && out.contains(r"%{\e]133;B\a%}"),
            "OSC 133 escapes inside PROMPT must be inside %{{...%}}"
        );
    }

    #[test]
    fn zsh_osc133_respects_opt_out() {
        let out = init_zsh();
        assert!(
            out.contains(r#"[[ "${CHEVRON_OSC133:-1}" != "0" ]]"#),
            "OSC 133 emission should be gated by CHEVRON_OSC133"
        );
    }

    #[test]
    fn bash_emits_osc133_markers_by_default() {
        let out = init_bash();
        assert!(
            out.contains(r"PS0+='\e]133;C\a'"),
            "PS0 should emit OSC 133 C"
        );
        assert!(
            out.contains(r"printf '\e]133;D;%d\a'"),
            "precmd should emit OSC 133 D with exit status"
        );
        // bash uses \[...\] not zsh's %{...%}. The init script's raw
        // string contains `\\[` (two backslashes) because that's the
        // escape needed to put a literal `\[` into bash's ANSI-C quoted
        // string `$'...'`, which then expands to bash's prompt
        // non-printing marker `\[`.
        assert!(
            out.contains(r"\\[\e]133;A\a\\]") && out.contains(r"\\[\e]133;B\a\\]"),
            "bash PS1 must wrap OSC escapes in \\[...\\] (via $'\\\\[...\\\\]' in the source)"
        );
    }

    #[test]
    fn bash_osc133_respects_opt_out() {
        let out = init_bash();
        assert!(
            out.contains(r#"[[ "${CHEVRON_OSC133:-1}" != "0" ]]"#),
            "OSC 133 emission should be gated by CHEVRON_OSC133"
        );
    }

    #[test]
    fn fish_emits_osc133_markers_by_default() {
        let out = init_fish();
        // C from fish_preexec, D from fish_postexec, A+B in fish_prompt.
        assert!(
            out.contains("--on-event fish_preexec"),
            "fish needs a fish_preexec handler to emit OSC 133 C"
        );
        assert!(
            out.contains(r"printf '\e]133;%s\a' $argv[1]"),
            "one helper prints every marker"
        );
        for marker in ["A", "B", "C", r#""D;$exit_status""#] {
            assert!(
                out.contains(&format!("_chevron_mark {marker}\n")),
                "missing OSC 133 {marker}"
            );
        }
    }

    #[test]
    fn fish_osc133_respects_opt_out() {
        let out = init_fish();
        assert!(
            out.contains(r#"test "$CHEVRON_OSC133" != "0""#),
            "fish should gate OSC 133 emission on CHEVRON_OSC133"
        );
    }

    #[test]
    fn fish_leaves_osc133_to_a_fish_that_marks_prompts_itself() {
        // fish 4 emits A/B/C/D natively; ours on top doubled each one.
        // Every marker goes through the one gated helper.
        let out = init_fish();
        assert!(out.contains("and not status test-feature mark-prompt 2>/dev/null\n"));
        assert_eq!(
            out.matches("]133;").count(),
            1,
            "a marker bypasses the gate"
        );
    }

    #[test]
    fn bash_deliberately_does_not_ship_transient_prompt() {
        // Bash transient via `bind -x` or DEBUG-trap cursor codes breaks on
        // multi-line input, wrapped lines, and compound commands. We
        // deliberately don't ship it. This test locks in that decision so
        // a future change that adds it must also remove this test (and the
        // comment in init_bash) — forcing the author to confront the
        // edge-case story.
        let out = init_bash();
        assert!(
            !out.contains("bind -x"),
            "bash init should not bind -x — no clean transient possible"
        );
        assert!(
            !out.contains("_chevron_transient_show") && !out.contains("_chevron_accept_line"),
            "no zsh/fish-style transient flag in bash init"
        );
    }

    #[test]
    fn fish_contains_fish_prompt() {
        let out = init_fish();
        assert!(
            out.contains("function fish_prompt"),
            "expected fish_prompt function"
        );
        assert!(
            out.contains("CHEVRON_SHELL=fish"),
            "expected CHEVRON_SHELL=fish"
        );
        assert!(
            out.contains("CMD_DURATION"),
            "expected CMD_DURATION for timing"
        );
        assert!(
            out.contains("chevron prompt"),
            "expected chevron prompt call"
        );
        assert!(out.contains("rename-window"), "should rename tmux window");
    }

    #[test]
    fn tmux_title_commands_target_their_own_pane() {
        // tmux resolves an omitted target to the session's current window
        // and its active pane, so a prompt finishing in a background pane
        // would retitle the focused one (chevron-748).
        for (shell, script, sites) in [
            ("zsh", init_zsh(), 1),
            ("bash", init_bash(), 1),
            ("fish", init_fish(), 1),
        ] {
            let mut renames = 0;
            for line in script
                .lines()
                .filter(|l| l.contains("tmux show-options") || l.contains("tmux set-option"))
            {
                for command in line.split(r"\;") {
                    assert!(
                        command.contains(r#"-t "$TMUX_PANE""#),
                        "{shell}: tmux command without the pane target: {command}"
                    );
                }
                renames += line.matches("rename-window").count();
            }
            assert_eq!(renames, sites, "{shell}: every title site must be checked");
        }
    }

    #[test]
    fn fish_binds_enter_for_transient_prompt() {
        let out = init_fish();
        assert!(
            out.contains("bind \\r _chevron_transient_enter")
                && out.contains("bind \\n _chevron_transient_enter"),
            "expected Enter and Ctrl-J bound to the transient wrapper"
        );
        assert!(
            out.contains("commandline -f repaint") && out.contains("commandline -f execute"),
            "transient wrapper should repaint then execute"
        );
    }

    #[test]
    fn fish_prompt_reads_status_first() {
        // Any statement ahead of it resets `$status` — an `if` with a
        // false condition included, which is how every fish prompt came
        // to render as exit 0. Executable counterpart (needs fish):
        // live_regression_tests::fish_prompt_reports_the_last_exit_status.
        let out = init_fish();
        let body = &out[out.find("function fish_prompt\n").unwrap()..];
        let first = body
            .lines()
            .skip(1)
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .unwrap();
        assert_eq!(first, "set -l exit_status $status");
    }

    #[test]
    fn fish_transient_branch_uses_short_chevron() {
        let out = init_fish();
        assert!(
            out.contains("set -q _chevron_transient_show"),
            "fish_prompt should branch on the transient flag"
        );
        assert!(
            out.contains("set -e _chevron_transient_show"),
            "transient branch must unset the flag so the next full prompt isn't transient too"
        );
    }

    #[test]
    fn fish_transient_stays_neutral_by_design() {
        // fish's transient chevron is intentionally never colour-
        // corrected post-hoc. The about-to-run command's exit status
        // is unknowable at collapse time, and fish lacks a timeout-
        // capable `read` builtin for the DSR-based cursor rewrite zsh
        // uses. Rather than risk a hung prompt or a misleading guess,
        // fish stays neutral. (See the comment block in the fish
        // transient branch.)
        let out = init_fish();
        assert!(
            !out.contains("_chevron_transient_pending"),
            "fish no longer tracks a pending flag — there's no rewrite to wait for"
        );
        assert!(
            !out.contains(r"\e[%d;1H\e[2K"),
            "fish must not do any cursor-rewrite — guard against accidental copies from zsh"
        );
    }

    #[test]
    fn fish_transient_respects_opt_out_env_var() {
        let out = init_fish();
        assert!(
            out.contains(r#"if test "$CHEVRON_TRANSIENT" != "0""#),
            "Enter binding should be skipped when CHEVRON_TRANSIENT=0"
        );
    }

    #[test]
    fn fish_postexec_emits_duration_tag() {
        let out = init_fish();
        assert!(
            out.contains("--on-event fish_postexec"),
            "should use fish's postexec event"
        );
        assert!(
            out.contains("CHEVRON_TRANSIENT_DURATION_MS"),
            "duration threshold configurable via env var"
        );
        assert!(out.contains(r"\033[2m"), "duration line uses dim styling");
        assert!(
            out.contains("CMD_DURATION"),
            "should read fish's $CMD_DURATION"
        );
    }

    #[test]
    fn fish_duration_format_pivots_at_minute() {
        let out = init_fish();
        assert!(out.contains("60000"), "60s pivot present");
        assert!(out.contains("%dm %ds"), "minute format present");
        assert!(out.contains("%d.%ds"), "sub-minute decimal format present");
    }

    // ── chevron-1yn Phase 1: command-lifecycle publish ──────────────────

    #[test]
    fn zsh_publishes_cmd_lifecycle_to_chevrond() {
        let out = init_zsh();
        assert!(
            out.contains("_chevron_cmd_id=$(chevron event cmd-start"),
            "preexec must capture a cmd id from chevron event cmd-start"
        );
        assert!(
            out.contains(r#"chevron event cmd-end "$_chevron_cmd_id""#),
            "precmd must publish cmd-end with the captured id"
        );
        assert!(
            out.contains("_chevron_session_id=$(chevron event new-session"),
            "init must mint a session id once per shell"
        );
    }

    #[test]
    fn zsh_lifecycle_respects_history_opt_out() {
        let out = init_zsh();
        // preexec guard: CHEVRON_HISTORY=0 short-circuits.
        assert!(
            out.contains(r#""${CHEVRON_HISTORY:-1}" != "0""#),
            "expected CHEVRON_HISTORY opt-out gate"
        );
        // Ignorespace pattern: leading-space commands are excluded.
        assert!(
            out.contains(r#""$1" != " "*"#),
            "leading-space (ignorespace) commands should be excluded"
        );
    }

    #[test]
    fn bash_publishes_cmd_lifecycle_to_chevrond() {
        let out = init_bash();
        assert!(
            out.contains("_chevron_cmd_id=$(chevron event cmd-start"),
            "DEBUG-trap preexec must capture a cmd id"
        );
        assert!(
            out.contains(r#"chevron event cmd-end "$_chevron_cmd_id""#),
            "PROMPT_COMMAND must publish cmd-end"
        );
        assert!(
            out.contains("_chevron_session_id=$(chevron event new-session"),
            "init must mint a session id"
        );
    }

    /// fish is not available to the test suite; these pin the two fixes
    /// that were verified by hand against fish 4.9 in a PTY.
    #[test]
    fn fish_duration_math_is_integral_and_not_stale() {
        let out = init_fish();
        // `math` divides in floating point and printf %d rejects the
        // fraction ("value not completely converted").
        assert_eq!(out.matches("(math \"floor(").count(), 4, "every %d operand");
        // $CMD_DURATION survives empty Enters; the prompt must not read
        // it directly.
        assert!(out.contains("set -l duration_ms $_chevron_duration"));
        assert!(out.contains("function _chevron_new_prompt --on-event fish_prompt"));
    }

    #[test]
    fn fish_publishes_cmd_lifecycle_to_chevrond() {
        let out = init_fish();
        assert!(
            out.contains("set -g _chevron_cmd_id (chevron event cmd-start"),
            "fish_preexec must capture a cmd id"
        );
        assert!(
            out.contains(r#"chevron event cmd-end "$_chevron_cmd_id""#),
            "fish_postexec must publish cmd-end"
        );
        assert!(
            out.contains("set -g _chevron_session_id (chevron event new-session"),
            "init must mint a session id"
        );
    }

    #[test]
    fn fish_lifecycle_respects_history_opt_out_and_ignorespace() {
        let out = init_fish();
        assert!(
            out.contains(r#"test "$CHEVRON_HISTORY" != "0""#),
            "fish lifecycle hook must check CHEVRON_HISTORY"
        );
        assert!(
            out.contains(r#"string match -q ' *' -- "$argv[1]""#),
            "fish lifecycle hook must skip leading-space (ignorespace) commands"
        );
    }

    // ── chevron-1yn.3 Phase 3: live prompt subscriber ───────────────────

    #[test]
    fn zsh_live_subscriber_gated_on_env() {
        let out = init_zsh();
        // Only opt-in shells start a subscriber.
        assert!(
            out.contains("${CHEVRON_LIVE:-0}"),
            "live subscriber should be gated on CHEVRON_LIVE env var"
        );
    }

    #[test]
    fn zsh_live_subscriber_spawns_chevron_subscribe() {
        let out = init_zsh();
        assert!(
            out.contains("exec {_chevron_live_fd}< <(")
                && out.contains(r#"exec chevron subscribe "${args[@]}""#),
            "live mode should spawn `chevron subscribe` via process substitution"
        );
        assert!(
            out.contains(r#"zle -F "$_chevron_live_fd" _chevron_live_callback"#),
            "live mode should register a zle -F callback on the subscriber's stdout fd"
        );
    }

    #[test]
    fn zsh_live_callback_uses_async_pipeline() {
        // The live callback reuses the existing async render
        // pipeline so we don't duplicate prompt-render logic. It
        // should call _chevron_start_async with stashed exit + duration.
        let out = init_zsh();
        let cb_start = out.find("_chevron_live_render() {").unwrap();
        let cb_end = out[cb_start..].find("\n}\n").map(|i| cb_start + i).unwrap();
        let body = &out[cb_start..cb_end];
        assert!(
            body.contains("_chevron_start_async"),
            "live callback should kick the async render path"
        );
        assert!(
            body.contains("_chevron_last_exit"),
            "live callback should use the precmd-stashed last exit"
        );
    }

    #[test]
    fn zsh_live_callback_debounces_event_bursts() {
        // A burst of FS events (git rebase, fetch + merge) shouldn't
        // trigger N renders. The callback should compare timestamps
        // and bail if within the debounce window.
        let out = init_zsh();
        let cb_start = out.find("_chevron_live_callback() {").unwrap();
        let cb_end = out[cb_start..].find("\n}\n").map(|i| cb_start + i).unwrap();
        let body = &out[cb_start..cb_end];
        assert!(
            body.contains("_chevron_live_last_ms"),
            "callback should compare against a stashed last-event timestamp"
        );
        assert!(
            body.contains("< 100"),
            "callback should debounce within 100ms"
        );
    }

    #[test]
    fn zsh_live_callback_unregisters_on_eof() {
        // When the subscriber pipe closes (daemon restart, helper
        // died), the callback should unregister itself so we don't
        // burn CPU on a busy-empty fd.
        let out = init_zsh();
        let cb_start = out.find("_chevron_live_callback() {").unwrap();
        let cb_end = out[cb_start..].find("\n}\n").map(|i| cb_start + i).unwrap();
        let body = &out[cb_start..cb_end];
        assert!(
            body.contains("zle -F \"$fd\""),
            "callback should call `zle -F fd` (no handler) on EOF to unregister"
        );
    }

    #[test]
    fn zsh_live_callback_scopes_redraws_to_cwd_by_default() {
        // Without scoping, every shell re-renders on every repo's events
        // (thundering herd). The callback must filter EVENT lines against
        // $PWD unless the user opted into cross-repo liveness for the
        // cross-pane case (CHEVRON_LIVE_SCOPE=all).
        let out = init_zsh();
        let cb_start = out.find("_chevron_live_callback() {").unwrap();
        let cb_end = out[cb_start..].find("\n}\n").map(|i| cb_start + i).unwrap();
        let body = &out[cb_start..cb_end];
        assert!(
            body.contains("CHEVRON_LIVE_SCOPE"),
            "live callback must honor the scope knob"
        );
        assert!(
            body.contains("!= all"),
            "scope must be opt-out-able via CHEVRON_LIVE_SCOPE=all (cross-pane)"
        );
        assert!(
            body.contains(r#""${PWD:A}/" == "#),
            "scoped filter must redraw only when $PWD is inside the event workdir"
        );
    }

    #[test]
    fn zsh_precmd_stashes_last_exit_and_duration() {
        // The live callback needs realistic args for _chevron_start_async.
        // precmd is the only place that knows the last command's exit
        // status and duration, so it must stash them globally for the
        // callback to read between prompts.
        let out = init_zsh();
        assert!(
            out.contains("_chevron_last_exit=$exit_status"),
            "precmd should stash exit_status into a module-scope var"
        );
        assert!(
            out.contains("_chevron_last_duration=$duration_ms"),
            "precmd should stash duration_ms into a module-scope var"
        );
    }
}

#[cfg(test)]
mod live_regression_tests;
