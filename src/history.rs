//! `chevron history` — query CLI for the chevrond commands log
//! (chevron-1yn.2).
//!
//! Reads directly from the `SQLite` DB written by chevrond's state
//! actor. No daemon contact: under WAL the daemon's writer and our
//! read-only opener don't block each other, and skipping IPC lets
//! history queries run even when the daemon is down.
//!
//! ## Surface
//!
//! ```text
//! chevron history [FLAGS] [PATTERN]
//!
//! Filters (positive):
//!   --cwd PATH              cwd exact match
//!   --here                  shortcut for --cwd "$(pwd)"
//!   --session ID            session-id match
//!   --host NAME             hostname match
//!   --exit N                exit_status == N
//!   --failed                exit_status > 0 (NULL exits excluded)
//!   --success               exit_status == 0
//!   --since DURATION        within the last DURATION
//!   --until DURATION        older than DURATION
//!   --since-ms MS           unix-epoch-ms lower bound (escape hatch)
//!   --until-ms MS           unix-epoch-ms upper bound (escape hatch)
//!   --workspace             current git work-tree (path prefix)
//!   --grep PATTERN, -g      substring match in cmd
//!   --grep-output PAT, -G   substring match in captured output (Phase 4)
//!   --show-output ID        dump captured bytes for one cmd id (Phase 4)
//!   PATTERN                 positional shortcut for --grep
//!
//! Filters (negative):
//!   --exclude-cwd PATH
//!   --exclude-host NAME
//!   --exclude-exit N
//!   --exclude-session ID
//!
//! Preset combos (atuin-style):
//!   --filter-mode MODE      global | host | directory | workspace
//!
//! Display:
//!   --limit N, -n N         cap rows (default 25, max 10000)
//!   --reverse, -r           flip default oldest-at-top order
//!   --unique, -u            DISTINCT on cmd column
//!   --format FMT, -f FMT    human | json | cmds | ids | "<template>"
//!   -h, --help              this help
//! ```
//!
//! Default display is oldest-at-top so the bottom of the output is
//! the most recent row — matches `fc -l` / scrollback reading
//! direction. `--reverse` flips to newest-first.
//!
//! Templates: any non-keyword `--format` value is treated as a
//! template with `{id}`, `{cwd}`, `{cmd}`, `{exit}`, `{duration}`,
//! `{started_at}`, `{session}`, `{host}` substitutions plus `{n}` for
//! the row counter. Atuin compat.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};

use crate::color;
use crate::daemon::paths;

/// Hard ceiling on `--limit` so a typo'd `--limit 100000000` doesn't
/// allocate a huge result vector. 10k is well past any human-readable
/// view; pipe to a downstream tool if you genuinely want more.
const MAX_LIMIT: usize = 10_000;
const DEFAULT_LIMIT: usize = 25;

/// Schema version this CLI understands. Bumping the daemon's
/// `schema_version` requires a coordinated CLI update; older history
/// builds error out rather than silently misinterpreting columns.
const SUPPORTED_SCHEMA: &str = "2";

#[derive(Debug, Clone, Default)]
enum Format {
    #[default]
    Human,
    Json,
    Cmds,
    Ids,
    Template(String),
}

#[derive(Debug, Default)]
// CLI filter struct with one bool per opt-in flag. The lint complaining
// about "more than 3 bools" doesn't fit here — these aren't a sloppy
// way to encode an enum, they're independent toggles whose combinations
// are validated post-parse.
#[allow(clippy::struct_excessive_bools)]
struct Filters {
    cwd: Option<String>,
    session: Option<String>,
    host: Option<String>,
    exit_eq: Option<i32>,
    failed_only: bool,
    success_only: bool,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    workspace_prefix: Option<String>,
    grep: Option<String>,
    /// Phase 4 (chevron-1yn.4): match against captured output files
    /// instead of the cmd column. Implemented post-SQL by scanning
    /// the per-command output file with ANSI-stripped substring
    /// search.
    grep_output: Option<String>,
    /// Phase 4: short-circuit the normal listing and dump the
    /// captured output of one specific command id to stdout. Returns
    /// 1 if no row exists for that id or no output was captured.
    show_output: Option<String>,
    exclude_cwd: Option<String>,
    exclude_host: Option<String>,
    exclude_exit: Option<i32>,
    exclude_session: Option<String>,
    limit: usize,
    reverse: bool,
    unique: bool,
    format: Format,
}

/// CLI entry point. Returns the desired process exit code.
#[must_use]
#[allow(clippy::too_many_lines)] // arg parser; one long match is clearer than fragmenting
pub fn run(args: &[String]) -> i32 {
    let filters = match parse_args(args) {
        Ok(f) => f,
        Err(ParseOutcome::Help) => {
            crate::cli_print!("{}", help_text());
            return 0;
        }
        Err(ParseOutcome::Err(msg)) => {
            eprintln!("chevron history: {msg}");
            eprintln!();
            eprint!("{}", help_text());
            return 2;
        }
    };

    // Until a daemon that knows the state directory has started (and
    // imported it), the history is still the one a daemon from before
    // keeps in the runtime directory — when that directory is this
    // user's alone, so another user cannot supply the history shown.
    let mut db_path = paths::db_path();
    if !db_path.exists() {
        let runtime = paths::socket_dir();
        let legacy = runtime.join(paths::DB_FILE);
        if legacy.exists() && crate::private_dir::open(&runtime).is_ok() {
            db_path = legacy;
        }
    }
    if !db_path.exists() {
        eprintln!(
            "chevron history: no commands.db at {} — chevrond hasn't recorded anything yet",
            db_path.display()
        );
        return 0;
    }

    let conn = match Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("chevron history: opening {}: {e}", db_path.display());
            return 2;
        }
    };

    if let Err(msg) = check_schema(&conn) {
        eprintln!("chevron history: {msg}");
        return 2;
    }

    // Phase 4 (chevron-1yn.4): --show-output short-circuits the
    // normal listing. Dump the captured bytes (ANSI intact) for the
    // given command id directly to stdout.
    if let Some(id) = &filters.show_output {
        return show_output(id);
    }

    let now_ms = now_unix_ms();
    let use_color = stdout_is_color_tty();
    let terminal = std::io::stdout().is_terminal();

    let outputs_dir = paths::outputs_dir();
    let rows = match select_rows(&conn, &filters, &outputs_dir) {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("chevron history: query: {e}");
            return 2;
        }
    };

    // SQL returns newest-first (ORDER BY started_at DESC). For human
    // display we want oldest-at-top by default so the last printed line
    // is the most recent — reverse before formatting unless --reverse
    // re-flips it back. JSON/cmds/ids/template stay in the natural SQL
    // order (newest-first) because they're typically piped to other
    // tools that expect time-descending.
    let ordered: Vec<&Row> = match filters.format {
        Format::Human if !filters.reverse => rows.iter().rev().collect(),
        Format::Human => rows.iter().collect(),
        _ if filters.reverse => rows.iter().rev().collect(),
        _ => rows.iter().collect(),
    };

    crate::output::stream(|stdout| {
        for (idx, row) in ordered.iter().enumerate() {
            let line = format_row(row, idx, &filters.format, use_color, terminal, now_ms);
            writeln!(stdout, "{line}")?;
        }
        Ok(())
    })
    .map_or_else(|error| crate::output::error_code(&error), |()| 0)
}

// ── arg parsing ─────────────────────────────────────────────────────────────

#[derive(Debug)]
enum ParseOutcome {
    Help,
    Err(String),
}

#[allow(clippy::too_many_lines)]
fn parse_args(args: &[String]) -> Result<Filters, ParseOutcome> {
    let mut f = Filters {
        limit: DEFAULT_LIMIT,
        ..Default::default()
    };

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let take_val = |i: usize, name: &str| -> Result<String, ParseOutcome> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| ParseOutcome::Err(format!("{name} requires a value")))
        };

        match arg.as_str() {
            "-h" | "--help" => return Err(ParseOutcome::Help),
            "--cwd" => {
                f.cwd = Some(take_val(i, "--cwd")?);
                i += 1;
            }
            "--here" => {
                f.cwd = Some(current_dir_string()?);
            }
            "--session" => {
                f.session = Some(take_val(i, "--session")?);
                i += 1;
            }
            "--host" => {
                f.host = Some(take_val(i, "--host")?);
                i += 1;
            }
            "--exit" => {
                f.exit_eq = Some(parse_i32(&take_val(i, "--exit")?)?);
                i += 1;
            }
            "--failed" => f.failed_only = true,
            "--success" => f.success_only = true,
            "--since" => {
                f.since_ms = Some(parse_since(&take_val(i, "--since")?)?);
                i += 1;
            }
            "--until" => {
                f.until_ms = Some(parse_since(&take_val(i, "--until")?)?);
                i += 1;
            }
            "--since-ms" => {
                f.since_ms = Some(parse_i64(&take_val(i, "--since-ms")?)?);
                i += 1;
            }
            "--until-ms" => {
                f.until_ms = Some(parse_i64(&take_val(i, "--until-ms")?)?);
                i += 1;
            }
            "--workspace" => {
                f.workspace_prefix = Some(workspace_root_string()?);
            }
            "--grep" | "-g" => {
                f.grep = Some(take_val(i, "--grep")?);
                i += 1;
            }
            "--grep-output" | "-G" => {
                f.grep_output = Some(take_val(i, "--grep-output")?);
                i += 1;
            }
            "--show-output" => {
                f.show_output = Some(take_val(i, "--show-output")?);
                i += 1;
            }
            "--exclude-cwd" => {
                f.exclude_cwd = Some(take_val(i, "--exclude-cwd")?);
                i += 1;
            }
            "--exclude-host" => {
                f.exclude_host = Some(take_val(i, "--exclude-host")?);
                i += 1;
            }
            "--exclude-exit" => {
                f.exclude_exit = Some(parse_i32(&take_val(i, "--exclude-exit")?)?);
                i += 1;
            }
            "--exclude-session" => {
                f.exclude_session = Some(take_val(i, "--exclude-session")?);
                i += 1;
            }
            "--filter-mode" => {
                apply_filter_mode(&mut f, &take_val(i, "--filter-mode")?)?;
                i += 1;
            }
            "--limit" | "-n" => {
                let n = parse_usize(&take_val(i, "--limit")?)?;
                if n > MAX_LIMIT {
                    return Err(ParseOutcome::Err(format!(
                        "--limit {n} exceeds maximum {MAX_LIMIT}"
                    )));
                }
                f.limit = n;
                i += 1;
            }
            "--reverse" | "-r" => f.reverse = true,
            "--unique" | "-u" => f.unique = true,
            "--format" | "-f" => {
                f.format = parse_format(&take_val(i, "--format")?);
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(ParseOutcome::Err(format!("unknown flag: {other}")));
            }
            other => {
                // Positional → --grep (atuin-style). Only allowed once.
                if f.grep.is_some() {
                    return Err(ParseOutcome::Err(format!(
                        "unexpected positional argument: {other}"
                    )));
                }
                f.grep = Some(other.to_string());
            }
        }
        i += 1;
    }

    if f.failed_only && f.success_only {
        return Err(ParseOutcome::Err(
            "cannot combine --failed with --success".to_string(),
        ));
    }
    if f.failed_only && f.exit_eq == Some(0) {
        return Err(ParseOutcome::Err(
            "cannot combine --failed with --exit 0".to_string(),
        ));
    }
    if f.success_only && matches!(f.exit_eq, Some(n) if n != 0) {
        return Err(ParseOutcome::Err(
            "cannot combine --success with --exit non-zero".to_string(),
        ));
    }
    Ok(f)
}

fn parse_format(s: &str) -> Format {
    match s {
        "human" => Format::Human,
        "json" => Format::Json,
        "cmds" => Format::Cmds,
        "ids" => Format::Ids,
        // Anything else is a template; presence of `{` is a hint but
        // we accept plain strings too (silly but consistent).
        other => Format::Template(other.to_string()),
    }
}

fn apply_filter_mode(f: &mut Filters, mode: &str) -> Result<(), ParseOutcome> {
    match mode {
        "global" => {}
        "host" => f.host = Some(hostname_or_unknown()),
        "directory" => f.cwd = Some(current_dir_string()?),
        "workspace" => f.workspace_prefix = Some(workspace_root_string()?),
        // We don't have a CHEVRON_SESSION_ID env yet (see chevron-1yn.2's
        // deferred follow-up). Surface that clearly instead of silently
        // doing nothing.
        "session" => {
            return Err(ParseOutcome::Err(
                "--filter-mode session not yet supported (deferred — needs CHEVRON_SESSION_ID export from shell init)".to_string(),
            ));
        }
        other => {
            return Err(ParseOutcome::Err(format!(
                "unknown --filter-mode: {other} (expected global|host|directory|workspace)"
            )));
        }
    }
    Ok(())
}

fn parse_i32(s: &str) -> Result<i32, ParseOutcome> {
    s.parse()
        .map_err(|_| ParseOutcome::Err(format!("expected integer, got {s:?}")))
}

fn parse_i64(s: &str) -> Result<i64, ParseOutcome> {
    s.parse()
        .map_err(|_| ParseOutcome::Err(format!("expected integer, got {s:?}")))
}

fn parse_usize(s: &str) -> Result<usize, ParseOutcome> {
    s.parse()
        .map_err(|_| ParseOutcome::Err(format!("expected non-negative integer, got {s:?}")))
}

// ── duration parsing ────────────────────────────────────────────────────────

/// Parse `--since`/`--until` arguments into a unix-epoch-ms lower bound
/// (for `--since`) or upper bound (for `--until`). Both accept the same
/// grammar; semantics differ at the SQL level.
///
/// Accepted forms:
///   - `now`                         → 0 ms ago = now
///   - `Nx` where x ∈ {s, m, h, d, w} → N units ago
///   - `N <unit> ago` (long form)     → same
fn parse_since(s: &str) -> Result<i64, ParseOutcome> {
    let ms_ago = parse_duration_to_ms(s)?;
    let now = now_unix_ms();
    Ok(now.saturating_sub(ms_ago))
}

fn parse_duration_to_ms(s: &str) -> Result<i64, ParseOutcome> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("now") {
        return Ok(0);
    }
    // Long form: "N <unit> ago" (3 whitespace-separated parts).
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 3 && parts[2].eq_ignore_ascii_case("ago") {
        let n: i64 = parts[0]
            .parse()
            .map_err(|_| ParseOutcome::Err(format!("invalid count in {s:?}")))?;
        let unit_ms = unit_to_ms(parts[1])
            .ok_or_else(|| ParseOutcome::Err(format!("unknown time unit in {s:?}")))?;
        return Ok(n.saturating_mul(unit_ms));
    }
    // Compact form: "Nx" (digits, then suffix).
    let cut = s.find(|c: char| !c.is_ascii_digit()).ok_or_else(|| {
        ParseOutcome::Err(format!(
            "{s:?}: missing unit suffix (expected one of s,m,h,d,w)"
        ))
    })?;
    if cut == 0 {
        return Err(ParseOutcome::Err(format!("{s:?}: missing numeric prefix")));
    }
    let n: i64 = s[..cut]
        .parse()
        .map_err(|_| ParseOutcome::Err(format!("invalid count in {s:?}")))?;
    let suffix = &s[cut..];
    let unit_ms = unit_to_ms(suffix)
        .ok_or_else(|| ParseOutcome::Err(format!("unknown unit suffix {suffix:?} in {s:?}")))?;
    Ok(n.saturating_mul(unit_ms))
}

fn unit_to_ms(unit: &str) -> Option<i64> {
    match unit.to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1_000),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60_000),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(60 * 60_000),
        "d" | "day" | "days" => Some(24 * 60 * 60_000),
        "w" | "wk" | "wks" | "week" | "weeks" => Some(7 * 24 * 60 * 60_000),
        _ => None,
    }
}

// ── SQL composition ─────────────────────────────────────────────────────────

fn build_query(f: &Filters) -> (String, Vec<Value>) {
    build_query_with_limit(f, i64::try_from(f.limit).unwrap_or(i64::MAX), f.unique)
}

/// Run the query for `f`, newest first, capped at `f.limit` rows.
///
/// `--grep-output` is a post-SQL step rather than a SQL JOIN because
/// the output lives on disk (per-id files), not in a table. The limit
/// and deduplication then apply to matching captures. Scan newest first
/// so the first match for each command is its most recent match.
fn select_rows(conn: &Connection, f: &Filters, outputs_dir: &Path) -> rusqlite::Result<Vec<Row>> {
    let Some(pat) = &f.grep_output else {
        let (sql, params) = build_query(f);
        return execute(conn, &sql, &params);
    };
    let (sql, params) = build_query_with_limit(f, -1, false);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(&params), read_row)?;
    let mut matches = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if matches.len() == f.limit {
            break;
        }
        let row = row?;
        if f.unique && seen.contains(&row.cmd) {
            continue;
        }
        if output_contains(outputs_dir, &row.id, pat) {
            if f.unique {
                seen.insert(row.cmd.clone());
            }
            matches.push(row);
        }
    }
    Ok(matches)
}

/// `limit` is the SQL `LIMIT` operand; negative means no cap.
fn build_query_with_limit(f: &Filters, limit: i64, unique: bool) -> (String, Vec<Value>) {
    let mut where_clauses: Vec<&'static str> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    if let Some(cwd) = &f.cwd {
        where_clauses.push("cwd = ?");
        params.push(Value::Text(cwd.clone()));
    }
    if let Some(session) = &f.session {
        where_clauses.push("session_id = ?");
        params.push(Value::Text(session.clone()));
    }
    if let Some(host) = &f.host {
        where_clauses.push("hostname = ?");
        params.push(Value::Text(host.clone()));
    }
    if let Some(exit) = f.exit_eq {
        where_clauses.push("exit_status = ?");
        params.push(Value::Integer(i64::from(exit)));
    }
    if f.failed_only {
        // exit_status > 0 implicitly excludes NULL (3-valued logic).
        where_clauses.push("exit_status > 0");
    }
    if f.success_only {
        where_clauses.push("exit_status = 0");
    }
    if let Some(since) = f.since_ms {
        where_clauses.push("started_at >= ?");
        params.push(Value::Integer(since));
    }
    if let Some(until) = f.until_ms {
        where_clauses.push("started_at <= ?");
        params.push(Value::Integer(until));
    }
    if let Some(prefix) = &f.workspace_prefix {
        // Match exact-root and any subdir of it. The subdir test
        // compares against `root/`, not `root`, so a sibling sharing
        // the prefix (`repo-old` next to `repo`) stays out — and uses
        // substr rather than LIKE, which folds ASCII case.
        where_clauses.push("(cwd = ? OR substr(cwd, 1, ?) = ?)");
        let subdir = format!("{prefix}/");
        params.push(Value::Text(prefix.clone()));
        params.push(Value::Integer(
            i64::try_from(subdir.chars().count()).unwrap_or(i64::MAX),
        ));
        params.push(Value::Text(subdir));
    }
    if let Some(pat) = &f.grep {
        where_clauses.push("cmd LIKE ? ESCAPE '\\'");
        let escaped = like_escape(pat);
        params.push(Value::Text(format!("%{escaped}%")));
    }
    if let Some(cwd) = &f.exclude_cwd {
        where_clauses.push("cwd != ?");
        params.push(Value::Text(cwd.clone()));
    }
    if let Some(host) = &f.exclude_host {
        where_clauses.push("hostname != ?");
        params.push(Value::Text(host.clone()));
    }
    if let Some(exit) = f.exclude_exit {
        where_clauses.push("(exit_status != ? OR exit_status IS NULL)");
        params.push(Value::Integer(i64::from(exit)));
    }
    if let Some(session) = &f.exclude_session {
        where_clauses.push("session_id != ?");
        params.push(Value::Text(session.clone()));
    }

    // `--unique` collapses to one row per distinct cmd, keeping the
    // most recent occurrence. Implemented via an `id IN (SELECT id,
    // MAX(started_at) … GROUP BY cmd)` subquery: SQLite takes a bare
    // column next to a lone MAX() from the row holding the maximum, so
    // each group yields exactly one id. (Matching on started_at alone
    // let an older occurrence through whenever its timestamp equalled
    // some other cmd's maximum.) The filter predicate appears
    // BOTH in the outer query (so we only fetch the relevant rows) AND
    // in the subquery (so the GROUP BY only considers matching rows;
    // otherwise a popular old `cmd` not matching our filters could
    // shadow a more recent matching occurrence).
    let base_select = "SELECT id, session_id, hostname, cwd, cmd, \
        started_at, finished_at, duration_ms, exit_status FROM commands";
    let filter_join = where_clauses.join(" AND ");
    let outer_where = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {filter_join}")
    };
    let inner_where = outer_where.clone();

    let sql = if unique {
        let outer_prefix = if where_clauses.is_empty() {
            " WHERE ".to_string()
        } else {
            format!(" WHERE {filter_join} AND ")
        };
        format!(
            "{base_select}{outer_prefix}id IN (SELECT id FROM \
             (SELECT id, MAX(started_at) FROM commands{inner_where} GROUP BY cmd)) \
             ORDER BY started_at DESC LIMIT ?"
        )
    } else {
        format!("{base_select}{outer_where} ORDER BY started_at DESC LIMIT ?")
    };

    if unique {
        // Filter params appear twice (outer + subquery), then LIMIT.
        let mut doubled = params.clone();
        doubled.extend(params.iter().cloned());
        doubled.push(Value::Integer(limit));
        return (sql, doubled);
    }
    params.push(Value::Integer(limit));
    (sql, params)
}

/// LIKE-escape: `%`, `_`, and `\` become `\%`, `\_`, `\\`. Used in
/// conjunction with `LIKE ? ESCAPE '\\'` so user patterns don't carry
/// hidden wildcards. Backslash is doubled to survive Rust source
/// string parsing → SQL.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '%' || c == '_' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

// ── row execution ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Row {
    id: String,
    session_id: String,
    hostname: String,
    cwd: String,
    cmd: String,
    started_at: i64,
    finished_at: Option<i64>,
    duration_ms: Option<i64>,
    exit_status: Option<i64>,
}

fn execute(conn: &Connection, sql: &str, params: &[Value]) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(sql)?;
    stmt.query_map(rusqlite::params_from_iter(params), read_row)?
        .collect()
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: row.get(0)?,
        session_id: row.get(1)?,
        hostname: row.get(2)?,
        cwd: row.get(3)?,
        cmd: row.get(4)?,
        started_at: row.get(5)?,
        finished_at: row.get(6)?,
        duration_ms: row.get(7)?,
        exit_status: row.get(8)?,
    })
}

// ── output capture support (Phase 4) ────────────────────────────────────────

/// Per-file scan cap for `--grep-output`. A `find /` capture
/// shouldn't pin a query for tens of seconds — bail at 50 MB. Real
/// captures cap at 10 MB by default (`CHEVRON_CAPTURE_MAX_MB`) so
/// this is mostly a guard against pathological
/// `CHEVRON_CAPTURE_MAX_MB` values that escaped the per-write cap.
const MAX_GREP_OUTPUT_SCAN_BYTES: u64 = 50 * 1024 * 1024;

fn output_path_for(outputs_dir: &Path, id: &str) -> PathBuf {
    outputs_dir.join(format!("{id}.log"))
}

/// `true` if the output file for `id` contains `pattern` (substring,
/// after ANSI stripping). Returns `false` for missing files or files
/// over the scan cap.
fn output_contains(outputs_dir: &Path, id: &str, pattern: &str) -> bool {
    let path = output_path_for(outputs_dir, id);
    let Ok(bytes) = crate::file_io::open_owned(&path)
        .and_then(|file| crate::file_io::bytes(file, MAX_GREP_OUTPUT_SCAN_BYTES))
    else {
        return false;
    };
    // Strip ANSI escapes so colored "error" still matches a plain
    // "error" search. Lossy-utf8 first so we can use str search; the
    // alternative would be a byte-level memmem over stripped bytes,
    // but typical output is mostly ASCII anyway.
    let text = String::from_utf8_lossy(&bytes);
    let stripped = strip_ansi(&text);
    stripped.contains(pattern)
}

/// `chevron history --show-output <id>`: dump the captured bytes
/// (ANSI intact) to stdout. Returns 0 on success, 1 if no row or no
/// capture, 2 on I/O error.
fn show_output(id: &str) -> i32 {
    let path = output_path_for(&paths::outputs_dir(), id);
    let mut file = match crate::file_io::open_owned(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "chevron history: no captured output for {id} (never captured, or removed by retention)"
            );
            return 1;
        }
        Err(e) => {
            eprintln!("chevron history: reading {}: {e}", path.display());
            return 2;
        }
    };
    // Stream large captures rather than allocating their entire contents.
    crate::output::stream(|stdout| std::io::copy(&mut file, stdout).map(|_| ()))
        .map_or_else(|error| crate::output::error_code(&error), |()| 0)
}

/// Strip terminal escapes for substring search, keeping the original UTF-8
/// between them. An incomplete escape must not eat the next character.
fn strip_ansi(mut s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    while let Some((plain, rest)) = s.split_once('\x1b') {
        out.push_str(plain);
        s = &rest[escape_len(rest.as_bytes())..];
    }
    out.push_str(s);
    out
}

/// Bytes to skip after ESC. Only OSC can consume non-ASCII bytes, and it
/// always ends after an ASCII terminator or at the end of the input.
fn escape_len(bytes: &[u8]) -> usize {
    let mut i = 0;
    if bytes.first() == Some(&b']') {
        // OSC payloads may contain UTF-8. Stop only at BEL, ST or EOF.
        i += 1;
        while i < bytes.len() {
            if bytes[i] == 0x07 {
                i += 1;
                break;
            }
            if bytes[i..].starts_with(b"\x1b\\") {
                i += 2;
                break;
            }
            i += 1;
        }
    } else {
        // CSI has optional parameters and a narrower final-byte range.
        // Both forms allow intermediate bytes, as in ESC ( B.
        let final_min = if bytes.first() == Some(&b'[') {
            i += 1;
            while matches!(bytes.get(i), Some(0x30..=0x3f)) {
                i += 1;
            }
            0x40
        } else {
            0x30
        };
        while matches!(bytes.get(i), Some(0x20..=0x2f)) {
            i += 1;
        }
        if bytes.get(i).is_some_and(|b| (final_min..=0x7e).contains(b)) {
            i += 1;
        }
    }
    i
}

// ── output formatting ───────────────────────────────────────────────────────

fn format_row(
    row: &Row,
    idx: usize,
    fmt: &Format,
    color: bool,
    terminal: bool,
    now_ms: i64,
) -> String {
    match fmt {
        Format::Human => format_human(row, color, now_ms),
        Format::Json => format_json(row),
        Format::Cmds => shown(&format_cmds(row), terminal).into_owned(),
        Format::Ids => shown(&row.id, terminal).into_owned(),
        Format::Template(t) => format_template(row, idx, t, terminal),
    }
}

fn format_human(row: &Row, color: bool, now_ms: i64) -> String {
    let rel = relative_time(now_ms - row.started_at);
    // For a reader, never for a program: control characters are always
    // spelled out (see `shown`).
    let home = std::env::var_os("HOME").unwrap_or_default();
    let cwd = color::printable(&collapse_home(&row.cwd, &home.to_string_lossy()));
    let cmd_first_line = color::printable(row.cmd.lines().next().unwrap_or(""));
    let trailer = match row.exit_status {
        None => String::new(),
        Some(0) => match row.duration_ms {
            Some(ms) if ms >= 1000 => format!("  ({})", format_duration(ms)),
            _ => String::new(),
        },
        Some(n) => format!("  ✗ exit {n}"),
    };
    if color {
        let dim = "\x1b[2m";
        let red = "\x1b[31m";
        let reset = "\x1b[0m";
        let cyan = "\x1b[36m";
        let trailer_colored = match row.exit_status {
            Some(n) if n != 0 => format!("  {red}✗ exit {n}{reset}"),
            _ if !trailer.is_empty() => format!("{dim}{trailer}{reset}"),
            _ => String::new(),
        };
        format!("{dim}{rel:>9}{reset}  {cyan}{cwd}{reset}  {cmd_first_line}{trailer_colored}")
    } else {
        format!("{rel:>9}  {cwd}  {cmd_first_line}{trailer}")
    }
}

/// A stored value as it may be written out. What was recorded is not
/// chevron's text — a command line as it was pasted, whatever a client
/// of the socket sent — and written raw to a terminal its `ESC ] 0 ;`
/// retitled the window, its carriage return painted another command
/// over the one that ran. On a terminal every control character is
/// spelled out (line breaks stay); piped, the output stays byte-exact,
/// because there it is somebody's input.
fn shown(value: &str, terminal: bool) -> Cow<'_, str> {
    if !terminal {
        return Cow::Borrowed(value);
    }
    let lines: Vec<String> = value.split('\n').map(color::printable).collect();
    Cow::Owned(lines.join("\n"))
}

fn format_cmds(row: &Row) -> String {
    row.cmd.lines().next().unwrap_or("").to_string()
}

fn format_json(row: &Row) -> String {
    let mut out = String::with_capacity(256);
    out.push('{');
    push_json_str(&mut out, "id", &row.id);
    out.push(',');
    push_json_str(&mut out, "session_id", &row.session_id);
    out.push(',');
    push_json_str(&mut out, "hostname", &row.hostname);
    out.push(',');
    push_json_str(&mut out, "cwd", &row.cwd);
    out.push(',');
    push_json_str(&mut out, "cmd", &row.cmd);
    out.push(',');
    push_json_num(&mut out, "started_at", row.started_at);
    out.push(',');
    push_json_opt_num(&mut out, "finished_at", row.finished_at);
    out.push(',');
    push_json_opt_num(&mut out, "duration_ms", row.duration_ms);
    out.push(',');
    push_json_opt_num(&mut out, "exit_status", row.exit_status);
    out.push('}');
    out
}

fn format_template(row: &Row, idx: usize, tmpl: &str, terminal: bool) -> String {
    let mut out = String::with_capacity(tmpl.len() * 2);
    let mut rest = tmpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(end) = rest[open..].find('}') else {
            rest = &rest[open..];
            break;
        };
        substitute_field(&mut out, row, idx, &rest[open + 1..open + end], terminal);
        rest = &rest[open + end + 1..];
    }
    out.push_str(rest);
    out
}

fn substitute_field(out: &mut String, row: &Row, idx: usize, key: &str, terminal: bool) {
    use std::fmt::Write;
    match key {
        "id" => out.push_str(&shown(&row.id, terminal)),
        "session" => out.push_str(&shown(&row.session_id, terminal)),
        "host" => out.push_str(&shown(&row.hostname, terminal)),
        "cwd" => out.push_str(&shown(&row.cwd, terminal)),
        "cmd" => out.push_str(&shown(&row.cmd, terminal)),
        "started_at" => {
            let _ = write!(out, "{}", row.started_at);
        }
        "finished_at" => match row.finished_at {
            Some(n) => {
                let _ = write!(out, "{n}");
            }
            None => out.push_str("null"),
        },
        "duration" => match row.duration_ms {
            Some(n) => {
                let _ = write!(out, "{n}");
            }
            None => out.push_str("null"),
        },
        "exit" => match row.exit_status {
            Some(n) => {
                let _ = write!(out, "{n}");
            }
            None => out.push_str("null"),
        },
        "n" => {
            let _ = write!(out, "{idx}");
        }
        // Unknown placeholder: leave as-is so the user can debug.
        other => {
            out.push('{');
            out.push_str(other);
            out.push('}');
        }
    }
}

fn push_json_str(out: &mut String, key: &str, value: &str) {
    out.push('"');
    out.push_str(key);
    out.push_str("\":\"");
    json_escape_into(out, value);
    out.push('"');
}

fn push_json_num(out: &mut String, key: &str, value: i64) {
    use std::fmt::Write;
    let _ = write!(out, "\"{key}\":{value}");
}

fn push_json_opt_num(out: &mut String, key: &str, value: Option<i64>) {
    use std::fmt::Write;
    match value {
        Some(n) => {
            let _ = write!(out, "\"{key}\":{n}");
        }
        None => {
            let _ = write!(out, "\"{key}\":null");
        }
    }
}

fn json_escape_into(out: &mut String, s: &str) {
    use std::fmt::Write;
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            // DEL and C1 too: a terminal acts on those as well.
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

// ── presentation helpers ────────────────────────────────────────────────────

// Time-bucket thresholds for `relative_time`. Hoisted out of the
// function body to satisfy `clippy::items_after_statements`.
const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;
const YEAR: i64 = 365 * DAY;

fn relative_time(ago_ms: i64) -> String {
    let ago_ms = ago_ms.max(0);
    // < 60 s → "Ns"
    // < 60 m → "Nm"
    // < 24 h → "Nh"
    // < 30 d → "Nd"
    // < 365 d → "Nw"
    // else   → "Ny"
    if ago_ms < MINUTE {
        format!("{}s ago", ago_ms / SECOND)
    } else if ago_ms < HOUR {
        format!("{}m ago", ago_ms / MINUTE)
    } else if ago_ms < DAY {
        format!("{}h ago", ago_ms / HOUR)
    } else if ago_ms < 30 * DAY {
        format!("{}d ago", ago_ms / DAY)
    } else if ago_ms < YEAR {
        format!("{}w ago", ago_ms / WEEK)
    } else {
        format!("{}y ago", ago_ms / YEAR)
    }
}

fn format_duration(ms: i64) -> String {
    if ms >= 60_000 {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1_000)
    } else {
        format!("{}.{}s", ms / 1_000, (ms % 1_000) / 100)
    }
}

fn collapse_home(path: &str, home: &str) -> String {
    if !home.is_empty()
        && let Some(rest) = path.strip_prefix(home)
    {
        if rest.is_empty() {
            return "~".to_string();
        }
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

// ── environment helpers ─────────────────────────────────────────────────────

/// The cwd as the shell hooks record it: logical `$PWD` (symlinks
/// unresolved), so `--here` inside a symlinked directory finds the
/// commands run there. `$PWD` is only trusted while it still names
/// the process's actual directory.
fn current_dir_string() -> Result<String, ParseOutcome> {
    let physical = std::env::current_dir()
        .map_err(|e| ParseOutcome::Err(format!("reading current directory: {e}")))?;
    if let Some(pwd) = std::env::var_os("PWD").map(PathBuf::from)
        && pwd.is_absolute()
        && pwd.canonicalize().ok() == physical.canonicalize().ok()
    {
        return Ok(pwd.to_string_lossy().into_owned());
    }
    Ok(physical.to_string_lossy().into_owned())
}

fn workspace_root_string() -> Result<String, ParseOutcome> {
    let cwd = std::env::current_dir()
        .map_err(|e| ParseOutcome::Err(format!("reading current directory: {e}")))?;
    let repo = git2::Repository::discover(&cwd)
        .map_err(|_| ParseOutcome::Err("--workspace: not inside a git repository".to_string()))?;
    let root = repo.workdir().ok_or_else(|| {
        ParseOutcome::Err("--workspace: repository has no workdir (bare repo?)".to_string())
    })?;
    Ok(root.to_string_lossy().trim_end_matches('/').to_string())
}

fn hostname_or_unknown() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes and either
    // null-terminates the result or returns -1; passing a valid
    // &mut [u8] of the matching length is the documented contract.
    let rc = unsafe {
        libc::gethostname(
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len() as libc::size_t,
        )
    };
    if rc != 0 {
        return "unknown".to_string();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).map_or_else(|_| "unknown".to_string(), str::to_string)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn stdout_is_color_tty() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    std::io::stdout().is_terminal()
}

// ── schema check ────────────────────────────────────────────────────────────

fn check_schema(conn: &Connection) -> Result<(), String> {
    let version: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("reading commands.db schema_version: {e}"))?;
    if version != SUPPORTED_SCHEMA {
        return Err(format!(
            "unsupported commands.db schema version {version} (this chevron expects {SUPPORTED_SCHEMA}). Upgrade chevron."
        ));
    }
    Ok(())
}

// ── help ────────────────────────────────────────────────────────────────────

fn help_text() -> String {
    "Usage: chevron history [FLAGS] [PATTERN]

Query the chevrond command-lifecycle log.

Filters:
  --cwd PATH               commands run in this cwd (exact match)
  --here                   shortcut for --cwd \"$(pwd)\"
  --session ID             session-id exact match
  --host NAME              hostname exact match
  --exit N                 exit_status == N
  --failed                 exit_status > 0 (still-running rows excluded)
  --success                exit_status == 0
  --since DURATION         within the last DURATION
  --until DURATION         older than DURATION
  --since-ms MS            unix-epoch-ms lower bound
  --until-ms MS            unix-epoch-ms upper bound
  --workspace              limit to the current git work-tree
  --grep PATTERN, -g       substring match against cmd
  --grep-output PAT, -G    substring match against captured output
  --show-output ID         dump captured bytes for one command id
  PATTERN                  positional shortcut for --grep

Exclusions:
  --exclude-cwd PATH       drop rows with this cwd
  --exclude-host NAME      drop rows with this hostname
  --exclude-exit N         drop rows with this exit status
  --exclude-session ID     drop rows with this session id

Preset combos:
  --filter-mode MODE       global | host | directory | workspace

Display:
  --limit N, -n N          cap rows (default 25, max 10000)
  --reverse, -r            flip the default oldest-at-top order
  --unique, -u             one row per distinct cmd (most recent)
  --format FMT, -f FMT     human (default) | json | cmds | ids | <template>
  -h, --help               this help

Time durations:
  Ns, Nm, Nh, Nd, Nw            seconds/minutes/hours/days/weeks
  \"N <unit> ago\"                e.g. \"3 hours ago\"
  now                           zero ago

Templates:
  Any non-keyword --format value is treated as a template with
  {id}, {cwd}, {cmd}, {exit}, {duration}, {started_at}, {session},
  {host}, {n} substitutions.

Examples:
  chevron history                            last 25 commands
  chevron history --here                     in this directory
  chevron history --failed --since 1d        failures in last day
  chevron history --workspace cargo          'cargo' in this repo
  chevron history -f json | jq ...           machine-readable
  chevron history -f '{cmd}' --unique        unique cmds, one per line
"
    .to_string()
}

#[cfg(kani)]
mod proofs {
    use super::escape_len;

    #[kani::proof]
    #[kani::unwind(5)]
    fn escape_consumes_intermediates_and_final() {
        let [a, b, end, next]: [u8; 4] = kani::any();
        kani::assume((b' '..=b'/').contains(&a));
        kani::assume((b' '..=b'/').contains(&b));
        kani::assume((b'0'..=b'~').contains(&end));
        assert_eq!(escape_len(&[a, end, next]), 2);
        assert_eq!(escape_len(&[a, b, end, next]), 3);
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn escape_preserves_utf8_boundaries() {
        // Include truncated escapes and arbitrary bytes, even invalid UTF-8.
        let bytes: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let input = &bytes[..len];
        let skipped = &input[..escape_len(input)];
        if input.first() == Some(&b']') {
            assert!(
                skipped.len() == len || skipped.ends_with(b"\x07") || skipped.ends_with(b"\x1b\\")
            );
        } else {
            // A malformed escape cannot take a UTF-8 lead byte, a newline
            // or the ESC that starts the next sequence.
            assert!(skipped.iter().all(|b| (b' '..=b'~').contains(b)));
        }
    }
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    // ── duration parsing ────────────────────────────────────────────────

    #[test]
    fn duration_compact_forms() {
        assert_eq!(parse_duration_to_ms("1s").unwrap(), 1_000);
        assert_eq!(parse_duration_to_ms("30s").unwrap(), 30_000);
        assert_eq!(parse_duration_to_ms("5m").unwrap(), 5 * 60_000);
        assert_eq!(parse_duration_to_ms("2h").unwrap(), 2 * 3_600_000);
        assert_eq!(parse_duration_to_ms("1d").unwrap(), 86_400_000);
        assert_eq!(parse_duration_to_ms("1w").unwrap(), 7 * 86_400_000);
    }

    #[test]
    fn duration_long_forms() {
        assert_eq!(parse_duration_to_ms("3 hours ago").unwrap(), 3 * 3_600_000);
        assert_eq!(parse_duration_to_ms("1 day ago").unwrap(), 86_400_000);
        assert_eq!(
            parse_duration_to_ms("2 weeks ago").unwrap(),
            2 * 7 * 86_400_000
        );
        assert_eq!(parse_duration_to_ms("30 minutes ago").unwrap(), 30 * 60_000);
    }

    #[test]
    fn duration_now() {
        assert_eq!(parse_duration_to_ms("now").unwrap(), 0);
        assert_eq!(parse_duration_to_ms("NOW").unwrap(), 0);
    }

    #[test]
    fn duration_rejects_bad_unit() {
        assert!(parse_duration_to_ms("1y").is_err());
        assert!(parse_duration_to_ms("30").is_err());
        assert!(parse_duration_to_ms("abc").is_err());
        assert!(parse_duration_to_ms("d").is_err());
    }

    // ── arg parsing ─────────────────────────────────────────────────────

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn args_default_filters() {
        let f = parse_args(&args(&[])).unwrap();
        assert_eq!(f.limit, DEFAULT_LIMIT);
        assert!(!f.failed_only);
        assert!(matches!(f.format, Format::Human));
    }

    #[test]
    fn args_positional_becomes_grep() {
        let f = parse_args(&args(&["cargo"])).unwrap();
        assert_eq!(f.grep.as_deref(), Some("cargo"));
    }

    #[test]
    fn args_failed_and_success_conflict() {
        assert!(parse_args(&args(&["--failed", "--success"])).is_err());
    }

    #[test]
    fn args_failed_and_exit_zero_conflict() {
        assert!(parse_args(&args(&["--failed", "--exit", "0"])).is_err());
    }

    #[test]
    fn args_success_and_exit_nonzero_conflict() {
        assert!(parse_args(&args(&["--success", "--exit", "1"])).is_err());
    }

    #[test]
    fn args_limit_over_max_errors() {
        assert!(parse_args(&args(&["--limit", "1000000"])).is_err());
    }

    #[test]
    fn args_unknown_flag_errors() {
        assert!(parse_args(&args(&["--mystery"])).is_err());
    }

    #[test]
    fn args_help_returns_help_outcome() {
        match parse_args(&args(&["-h"])) {
            Err(ParseOutcome::Help) => {}
            other => panic!("expected Help, got {other:?}"),
        }
        match parse_args(&args(&["--help"])) {
            Err(ParseOutcome::Help) => {}
            other => panic!("expected Help, got {other:?}"),
        }
    }

    #[test]
    fn args_format_template_passes_through() {
        let f = parse_args(&args(&["--format", "{cmd}"])).unwrap();
        match f.format {
            Format::Template(s) => assert_eq!(s, "{cmd}"),
            other => panic!("expected Template, got {other:?}"),
        }
    }

    // ── like escape ─────────────────────────────────────────────────────

    #[test]
    fn like_escape_protects_wildcards() {
        assert_eq!(like_escape("foo"), "foo");
        assert_eq!(like_escape("100%"), "100\\%");
        assert_eq!(like_escape("a_b"), "a\\_b");
        assert_eq!(like_escape(r"\foo"), r"\\foo");
    }

    // ── query composition ───────────────────────────────────────────────

    #[test]
    fn build_query_no_filters() {
        let f = Filters {
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        assert!(sql.contains("ORDER BY started_at DESC"));
        assert!(sql.contains("LIMIT ?"));
        assert!(!sql.contains("WHERE"));
        // Only the LIMIT param.
        assert_eq!(params.len(), 1);
    }

    #[test]
    fn build_query_failed_emits_exit_status_clause() {
        let f = Filters {
            failed_only: true,
            limit: 10,
            ..Default::default()
        };
        let (sql, _) = build_query(&f);
        assert!(sql.contains("exit_status > 0"));
    }

    #[test]
    fn build_query_grep_uses_like_with_escape() {
        let f = Filters {
            grep: Some("cargo".to_string()),
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        assert!(sql.contains("cmd LIKE ? ESCAPE '\\'"));
        // First param is the LIKE pattern.
        assert!(matches!(&params[0], Value::Text(s) if s == "%cargo%"));
    }

    // ── end-to-end via in-memory DB ─────────────────────────────────────

    fn fixture_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES('schema_version', '2');
             CREATE TABLE commands (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                hostname TEXT NOT NULL,
                cwd TEXT NOT NULL,
                cmd TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                finished_at INTEGER,
                duration_ms INTEGER,
                exit_status INTEGER,
                output_bytes INTEGER,
                output_truncated INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn
    }

    fn insert_row(
        conn: &Connection,
        id: &str,
        cwd: &str,
        cmd: &str,
        started: i64,
        exit: Option<i32>,
    ) {
        conn.execute(
            "INSERT INTO commands (id, session_id, hostname, cwd, cmd, started_at, finished_at, duration_ms, exit_status)
             VALUES (?1, 'sess', 'host', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                cwd,
                cmd,
                started,
                exit.map(|_| started + 100),
                exit.map(|_| 100i64),
                exit.map(i64::from),
            ],
        ).unwrap();
    }

    #[test]
    fn query_filters_by_grep() {
        let conn = fixture_conn();
        insert_row(&conn, "a", "/x", "cargo test", 1_000, Some(0));
        insert_row(&conn, "b", "/x", "git status", 2_000, Some(0));
        insert_row(&conn, "c", "/x", "cargo check", 3_000, Some(0));

        let f = Filters {
            grep: Some("cargo".to_string()),
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.cmd.contains("cargo")));
    }

    #[test]
    fn query_failed_excludes_zero_and_null() {
        let conn = fixture_conn();
        insert_row(&conn, "a", "/x", "ok", 1_000, Some(0));
        insert_row(&conn, "b", "/x", "fail", 2_000, Some(1));
        insert_row(&conn, "c", "/x", "running", 3_000, None);

        let f = Filters {
            failed_only: true,
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cmd, "fail");
    }

    #[test]
    fn query_workspace_matches_subdir() {
        let conn = fixture_conn();
        insert_row(&conn, "a", "/repo", "cmd-a", 1_000, Some(0));
        insert_row(&conn, "b", "/repo/sub", "cmd-b", 2_000, Some(0));
        insert_row(&conn, "c", "/other", "cmd-c", 3_000, Some(0));

        let f = Filters {
            workspace_prefix: Some("/repo".to_string()),
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.cwd.starts_with("/repo")));
    }

    #[test]
    fn query_unique_keeps_most_recent_per_cmd() {
        let conn = fixture_conn();
        // Same cmd, three timestamps; --unique should keep the latest.
        insert_row(&conn, "a", "/x", "ls", 1_000, Some(0));
        insert_row(&conn, "b", "/x", "ls", 2_000, Some(0));
        insert_row(&conn, "c", "/x", "ls", 3_000, Some(0));
        insert_row(&conn, "d", "/x", "ps", 4_000, Some(0));

        let f = Filters {
            unique: true,
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 2, "rows: {rows:?}");
        // Most recent of `ls` is id "c".
        let ls_row = rows.iter().find(|r| r.cmd == "ls").unwrap();
        assert_eq!(ls_row.id, "c");
    }

    #[test]
    fn query_workspace_excludes_siblings_sharing_the_prefix() {
        let conn = fixture_conn();
        insert_row(&conn, "a", "/x/repo", "root", 1_000, Some(0));
        insert_row(&conn, "b", "/x/repo/sub", "sub", 2_000, Some(0));
        insert_row(&conn, "c", "/x/repo-old", "sibling", 3_000, Some(0));
        insert_row(&conn, "d", "/x/repo2/sub", "sibling-sub", 4_000, Some(0));
        // LIKE is ASCII case-insensitive; paths are not.
        insert_row(&conn, "e", "/x/Repo/sub", "other-case", 5_000, Some(0));
        // A `%` or `_` in the root must match only itself.
        insert_row(&conn, "f", "/x/re_o/sub", "wild", 6_000, Some(0));

        let f = Filters {
            workspace_prefix: Some("/x/repo".to_string()),
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        let mut ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["a", "b"], "rows: {rows:?}");

        // Multibyte root: the prefix length is in characters.
        insert_row(&conn, "g", "/x/café/sub", "accent", 7_000, Some(0));
        let f = Filters {
            workspace_prefix: Some("/x/café".to_string()),
            unique: true,
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 1, "rows: {rows:?}");
        assert_eq!(rows[0].id, "g");
    }

    #[test]
    fn query_unique_survives_timestamp_collisions() {
        let conn = fixture_conn();
        // The older `dup` shares its timestamp with the newest `other`.
        insert_row(&conn, "t1", "/t", "dup", 1_000, Some(0));
        insert_row(&conn, "t2", "/t", "other", 1_000, Some(0));
        insert_row(&conn, "t3", "/t", "dup", 2_000, Some(0));

        let f = Filters {
            unique: true,
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["t3", "t2"], "rows: {rows:?}");
    }

    #[test]
    fn grep_output_searches_past_the_limit() {
        let conn = fixture_conn();
        let tmp = tempfile::TempDir::new().unwrap();
        insert_row(&conn, "old-1", "/x", "make build", 1_000, Some(0));
        insert_row(&conn, "old-2", "/x", "make test", 2_000, Some(0));
        for i in 0..5 {
            insert_row(&conn, &format!("new-{i}"), "/x", "ls", 3_000 + i, Some(0));
        }
        std::fs::write(tmp.path().join("old-1.log"), b"needle\n").unwrap();
        std::fs::write(tmp.path().join("old-2.log"), b"needle\n").unwrap();

        // The matches are older than the newest `limit` rows.
        let f = Filters {
            grep_output: Some("needle".to_string()),
            limit: 3,
            ..Default::default()
        };
        let rows = select_rows(&conn, &f, tmp.path()).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["old-2", "old-1"]);

        // The limit still caps the matches, newest first.
        let f = Filters {
            grep_output: Some("needle".to_string()),
            limit: 1,
            ..Default::default()
        };
        let rows = select_rows(&conn, &f, tmp.path()).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["old-2"]);
    }

    #[test]
    fn grep_output_keeps_the_newest_matching_run_per_command() {
        let conn = fixture_conn();
        let tmp = tempfile::TempDir::new().unwrap();
        insert_row(&conn, "first", "/x", "make", 1_000, Some(0));
        insert_row(&conn, "second", "/x", "make", 2_000, Some(0));
        insert_row(&conn, "third", "/x", "make", 3_000, Some(0));
        insert_row(&conn, "other", "/x", "cargo test", 4_000, Some(0));
        for id in ["first", "second", "other"] {
            std::fs::write(tmp.path().join(format!("{id}.log")), b"needle\n").unwrap();
        }
        std::fs::write(tmp.path().join("third.log"), b"no match\n").unwrap();

        let filters = Filters {
            grep_output: Some("needle".into()),
            unique: true,
            limit: 2,
            ..Default::default()
        };
        let matches = select_rows(&conn, &filters, tmp.path()).unwrap();
        let ids: Vec<_> = matches.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["other", "second"]);
    }

    #[test]
    fn query_since_until_bracket_window() {
        let conn = fixture_conn();
        insert_row(&conn, "a", "/x", "old", 1_000, Some(0));
        insert_row(&conn, "b", "/x", "mid", 2_000, Some(0));
        insert_row(&conn, "c", "/x", "new", 3_000, Some(0));

        let f = Filters {
            since_ms: Some(2_000),
            until_ms: Some(2_500),
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cmd, "mid");
    }

    #[test]
    fn query_exclude_cwd_drops_matching() {
        let conn = fixture_conn();
        insert_row(&conn, "a", "/keep", "x", 1_000, Some(0));
        insert_row(&conn, "b", "/drop", "y", 2_000, Some(0));

        let f = Filters {
            exclude_cwd: Some("/drop".to_string()),
            limit: 10,
            ..Default::default()
        };
        let (sql, params) = build_query(&f);
        let rows = execute(&conn, &sql, &params).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cwd, "/keep");
    }

    // ── formatting ──────────────────────────────────────────────────────

    fn fixture_row() -> Row {
        Row {
            id: "01HW".to_string(),
            session_id: "sess".to_string(),
            hostname: "host".to_string(),
            cwd: "/home/mim/src/chevron".to_string(),
            cmd: "cargo test --features daemon".to_string(),
            started_at: 1_716_350_000_000,
            finished_at: Some(1_716_350_000_500),
            duration_ms: Some(500),
            exit_status: Some(0),
        }
    }

    #[test]
    fn human_format_no_color() {
        let row = fixture_row();
        let now = row.started_at + 5 * 60_000; // 5 m later
        let out = format_human(&row, false, now);
        assert!(out.contains("5m ago"));
        assert!(out.contains("cargo test --features daemon"));
        assert!(!out.contains('\x1b'), "no ANSI escapes in non-color mode");
    }

    #[test]
    fn human_format_marks_failures() {
        let row = Row {
            exit_status: Some(127),
            ..fixture_row()
        };
        let now = row.started_at + 30 * 1_000;
        let out = format_human(&row, false, now);
        assert!(out.contains("✗ exit 127"), "got: {out:?}");
    }

    #[test]
    fn human_format_shows_duration_for_slow_commands() {
        let row = Row {
            duration_ms: Some(2_500),
            ..fixture_row()
        };
        let now = row.started_at + 60_000;
        let out = format_human(&row, false, now);
        assert!(out.contains("2.5s") || out.contains("(2"), "got: {out:?}");
    }

    #[test]
    fn json_format_escapes_specials() {
        let row = Row {
            cmd: "echo 'hi\ttab\nnew\"quote'".to_string(),
            ..fixture_row()
        };
        let out = format_json(&row);
        assert!(out.contains(r#""cmd":"echo 'hi\ttab\nnew\"quote'""#));
        // Must be valid one-line JSON.
        assert!(!out.contains('\n'));
    }

    #[test]
    fn json_format_handles_null_completion_fields() {
        let row = Row {
            finished_at: None,
            duration_ms: None,
            exit_status: None,
            ..fixture_row()
        };
        let out = format_json(&row);
        assert!(out.contains(r#""finished_at":null"#));
        assert!(out.contains(r#""duration_ms":null"#));
        assert!(out.contains(r#""exit_status":null"#));
    }

    /// A row whose text fields carry a title change, a carriage
    /// return, an 8-bit CSI and a DEL.
    fn hostile_row() -> Row {
        Row {
            cwd: "/tmp/a\x1b]0;PWNED\x07b".into(),
            cmd: "echo real\rrm -rf x\u{9b}2J\x7f\n  second line".into(),
            ..fixture_row()
        }
    }

    /// Control characters in `out`, leaving out `allowed`.
    fn controls(out: &str, allowed: &[char]) -> Vec<char> {
        out.chars()
            .filter(|c| c.is_control() && !allowed.contains(c))
            .collect()
    }

    #[test]
    fn human_format_spells_out_control_characters() {
        let row = hostile_row();
        let now = row.started_at + 60_000;
        let plain = format_human(&row, false, now);
        assert_eq!(controls(&plain, &[]), [], "{plain:?}");
        assert!(plain.contains("/tmp/a\\u{1b}]0;PWNED\\u{7}b"), "{plain:?}");
        assert!(
            plain.contains("echo real\\rrm -rf x\\u{9b}2J\\u{7f}"),
            "{plain:?}"
        );
        // With colour, the only escapes are the ones chevron wrote.
        let coloured = format_human(&row, true, now);
        assert_eq!(crate::color::printable_styled(&coloured), coloured);
    }

    #[test]
    fn terminal_output_spells_out_control_characters_piped_output_is_exact() {
        let row = hostile_row();
        // The template's own tab and the command's line break stay.
        let shown = format_template(&row, 0, "{cwd}\t{cmd}", true);
        assert_eq!(controls(&shown, &['\t', '\n']), [], "{shown:?}");
        assert_eq!(shown.matches('\t').count(), 1);
        assert!(shown.ends_with("\\u{7f}\n  second line"), "{shown:?}");
        let piped = format_template(&row, 0, "{cwd}\t{cmd}", false);
        assert_eq!(piped, format!("{}\t{}", row.cwd, row.cmd));

        for fmt in [Format::Cmds, Format::Ids] {
            let row = Row {
                id: "01ID\x1b[2J".into(),
                ..hostile_row()
            };
            let shown = format_row(&row, 0, &fmt, false, true, 0);
            assert_eq!(controls(&shown, &[]), [], "{shown:?}");
            let piped = format_row(&row, 0, &fmt, false, false, 0);
            assert!(piped.contains('\x1b') || piped.contains('\r'), "{piped:?}");
        }
    }

    #[test]
    fn json_escapes_every_control_character() {
        let out = format_json(&hostile_row());
        assert_eq!(controls(&out, &[]), [], "{out:?}");
        assert!(out.contains("x\\u009b2J\\u007f\\n"), "{out:?}");
    }

    #[test]
    fn template_substitutes_known_fields() {
        let row = fixture_row();
        let out = format_template(&row, 0, "{cmd} -- {exit}", false);
        assert_eq!(out, "cargo test --features daemon -- 0");
    }

    #[test]
    fn template_unknown_placeholder_passes_through() {
        let row = fixture_row();
        let out = format_template(&row, 0, "{nope}", false);
        assert_eq!(out, "{nope}");
    }

    #[test]
    fn template_keeps_multibyte_literals() {
        let row = fixture_row();
        let out = format_template(&row, 0, "{exit} → {cmd} ✓", false);
        assert_eq!(out, "0 → cargo test --features daemon ✓");
    }

    #[test]
    fn template_n_is_row_index() {
        let row = fixture_row();
        let out = format_template(&row, 3, "{n}: {cmd}", false);
        assert_eq!(out, "3: cargo test --features daemon");
    }

    #[test]
    fn relative_time_buckets() {
        assert_eq!(relative_time(0), "0s ago");
        assert_eq!(relative_time(45 * 1_000), "45s ago");
        assert_eq!(relative_time(10 * 60_000), "10m ago");
        assert_eq!(relative_time(3 * 3_600_000), "3h ago");
        assert_eq!(relative_time(2 * 86_400_000), "2d ago");
        assert_eq!(relative_time(45 * 86_400_000), "6w ago");
        assert_eq!(relative_time(400i64 * 86_400_000), "1y ago");
    }

    #[test]
    fn collapse_home_replaces_prefix() {
        let home = "/Users/mim";
        assert_eq!(collapse_home("/Users/mim/src/x", home), "~/src/x");
        assert_eq!(collapse_home(home, home), "~");
        assert_eq!(collapse_home("/Users/mimi", home), "/Users/mimi");
        assert_eq!(collapse_home("/etc/hosts", home), "/etc/hosts");
        assert_eq!(collapse_home("/etc/hosts", ""), "/etc/hosts");
    }

    // ── schema check ────────────────────────────────────────────────────

    #[test]
    fn schema_check_passes_for_current_version() {
        let conn = fixture_conn();
        assert!(check_schema(&conn).is_ok());
    }

    #[test]
    fn schema_check_rejects_other_versions() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES('schema_version', '999');",
        )
        .unwrap();
        let err = check_schema(&conn).unwrap_err();
        assert!(err.contains("999"), "err: {err}");
    }

    // ── Phase 4 (chevron-1yn.4): output capture support ─────────────────

    #[test]
    fn strip_ansi_removes_csi_color_codes() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("\x1b[1;33mboldyellow\x1b[m"), "boldyellow");
        assert_eq!(
            strip_ansi("error: \x1b[1;31mpanic\x1b[0m at line 5"),
            "error: panic at line 5"
        );
    }

    #[test]
    fn strip_ansi_consumes_intermediates_and_the_final_byte() {
        assert_eq!(strip_ansi("FAI\x1b(BLED"), "FAILED");
        assert_eq!(strip_ansi("A\x1b$)CB\x1b=C"), "ABC");
    }

    #[test]
    fn strip_ansi_preserves_text_after_incomplete_escapes() {
        assert_eq!(strip_ansi("caf\x1bé"), "café");
        assert_eq!(strip_ansi("a\x1b(雪\x1b[31𐐀b"), "a雪𐐀b");
        assert_eq!(strip_ansi("a\x1b\x1b[0mb\x1b"), "ab");
    }

    #[test]
    fn strip_ansi_removes_osc_sequences() {
        // OSC 0 (window title) terminated by BEL.
        assert_eq!(strip_ansi("\x1b]0;title\x07after"), "after");
        // OSC 8 (hyperlink) terminated by ST (ESC \\).
        assert_eq!(
            strip_ansi("\x1b]8;;url\x1b\\link\x1b]8;;\x1b\\done"),
            "linkdone"
        );
    }

    #[test]
    fn strip_ansi_passes_through_plain_text() {
        let plain = "hello world\nno escapes here\t1 + 2 = 3";
        assert_eq!(strip_ansi(plain), plain);
    }

    #[test]
    fn strip_ansi_keeps_multibyte_text() {
        assert_eq!(strip_ansi("\x1b[31mcafé ✓\x1b[0m ok"), "café ✓ ok");
    }

    #[test]
    fn output_contains_matches_non_ascii_patterns() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("id-1.log"),
            "\x1b[31mcafé\x1b[0m fermé\n".as_bytes(),
        )
        .unwrap();
        assert!(output_contains(tmp.path(), "id-1", "café"));
        assert!(output_contains(tmp.path(), "id-1", "fermé"));
    }

    #[test]
    fn output_contains_finds_pattern_after_ansi_strip() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Write a file with a color-wrapped "error" in it.
        std::fs::write(
            tmp.path().join("id-1.log"),
            b"build ok\n\x1b[1;31merror:\x1b[0m linker failed\n",
        )
        .unwrap();
        assert!(output_contains(tmp.path(), "id-1", "error"));
        assert!(output_contains(tmp.path(), "id-1", "linker"));
        assert!(!output_contains(tmp.path(), "id-1", "nope"));
    }

    #[test]
    fn output_contains_handles_missing_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Just don't create any file.
        assert!(!output_contains(tmp.path(), "missing-id", "anything"));
    }

    #[test]
    fn output_contains_skips_files_over_cap() {
        use std::io::{Seek as _, SeekFrom};

        // Manually exercise the cap branch: write a file with a known
        // sentinel content but size exceeding the cap. (The cap is
        // 50 MB so this test only runs if MAX_GREP_OUTPUT_SCAN_BYTES
        // is reasonable; skip if it'd be slow.)
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("huge.log");
        // Use sparse-file semantics so we don't actually allocate
        // 51 MB of disk. seek-and-write is fast.
        let mut f = std::fs::File::create(&path).unwrap();
        f.seek(SeekFrom::Start(MAX_GREP_OUTPUT_SCAN_BYTES + 1))
            .unwrap();
        f.write_all(b"x").unwrap();
        drop(f);
        assert!(!output_contains(tmp.path(), "huge", "x"));
    }
}
