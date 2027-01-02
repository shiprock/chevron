use crate::color;
use crate::config::Config;
use crate::segments::{git, registry, reset, tmux_title};

pub struct PromptContext {
    pub home: String,
    pub pwd: String,
    pub max_dir_size: Option<usize>,
    pub exit_status: i32,
    pub duration_ms: u64,
    pub job_count: u32,
    pub in_tmux: bool,
    /// Set by the git segment during rendering, read by tmux title.
    pub repo_status: Option<git::RepoStatus>,
    pub config: Config,
}

/// `$HOME` in the spelling that prefixes `pwd`. `pwd` is the physical
/// cwd, so a `$HOME` with a trailing slash or one that is itself a
/// symlink (NFS/autofs homes) would never match it and `~` would never
/// collapse; resolve it only when the literal value doesn't match.
fn effective_home(home: &str, pwd: &str) -> String {
    let trimmed = match home.trim_end_matches('/') {
        "" => home,
        t => t,
    };
    if std::path::Path::new(pwd).starts_with(trimmed) {
        return trimmed.to_string();
    }
    match std::fs::canonicalize(trimmed) {
        Ok(real) if std::path::Path::new(pwd).starts_with(&real) => {
            real.to_string_lossy().into_owned()
        }
        _ => trimmed.to_string(),
    }
}

impl PromptContext {
    #[must_use]
    pub fn gather(
        max_dir_size: Option<usize>,
        exit_status: i32,
        duration_ms: u64,
        job_count: u32,
    ) -> Self {
        // A deleted cwd has no physical path; the shell's `$PWD` still
        // names where the user is (an empty pwd would render as `/`).
        let pwd = std::env::current_dir().map_or_else(
            |_| std::env::var("PWD").unwrap_or_default(),
            |p| p.to_string_lossy().to_string(),
        );
        let home = effective_home(&std::env::var("HOME").unwrap_or_default(), &pwd);
        let in_tmux = std::env::var("TMUX").is_ok();
        Self {
            home,
            pwd,
            max_dir_size,
            exit_status,
            duration_ms,
            job_count,
            in_tmux,
            repo_status: None,
            config: Config::load(),
        }
    }
}

// Only scripts/bench-prompt.py uses this build. The fixture stands in for
// the proposed SNAPSHOT request. A miss must never start a Git scan.
#[cfg(chevron_bench)]
pub fn read_benchmark_snapshot(ctx: &mut PromptContext) {
    let Some(root) = crate::cache::root() else {
        return;
    };
    ctx.repo_status = crate::cache::TextCache { limit: 4096 }
        .read(
            &root.join("snapshot.json"),
            Some(std::time::Duration::from_hours(1)),
        )
        .and_then(|text| serde_json::from_str(&text).ok());
}

#[must_use]
pub fn render(ctx: &mut PromptContext) -> String {
    let segments = registry::build_segments(&ctx.config);
    let mut out = String::with_capacity(1024);
    let mut from_bg: Option<u8> = None;

    for seg in &segments {
        #[cfg(chevron_bench)]
        match seg.name() {
            "git" => {
                let (text, bg) = git::render_segment(ctx.repo_status.as_ref(), from_bg);
                out.push_str(&color::printable_styled(&text));
                from_bg = bg;
                continue;
            }
            "path" if !crate::segments::path::resolve_repo_relative(&ctx.config) => {}
            "venv" | "username" | "hostname" | "nix_shell" | "aws" | "status" | "cmd_duration"
            | "jobs" | "character" => {}
            _ => {
                eprintln!("unsupported benchmark segment {}", seg.name());
                return String::new();
            }
        }
        // Catch panics per-segment so a bug in one segment doesn't drop the
        // entire prompt. The panicked segment renders as empty (pass-through
        // `from_bg`) and the rest of the chain continues. PromptContext
        // contains a libgit2 Repository that isn't UnwindSafe by default;
        // AssertUnwindSafe is acceptable here because we don't observe ctx
        // state after a panic (the next segment gets the same ctx, and any
        // partial mutation a panicking segment performed is bounded to fields
        // a well-behaved segment would touch).
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| seg.render(ctx, from_bg)))
                .unwrap_or_else(|_| registry::SegmentOutput {
                    text: String::new(),
                    end_bg: from_bg,
                });
        out.push_str(&color::printable_styled(&result.text));
        from_bg = result.end_bg;
    }

    out.push_str(&reset::render_final(from_bg));

    if ctx.in_tmux {
        let title = tmux_title::render_from_status(&ctx.home, &ctx.pwd, ctx.repo_status.as_ref());
        // The newline belongs to the prompt/title protocol, never to
        // segment content: `printable*` spells content newlines out.
        out.push('\n');
        out.push_str(&color::printable(&title));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{PromptContext, render};
    use crate::color::{ARROW, BRANCH_ICON, RST};
    use crate::config::Config;
    use crate::segments::testutil::init_repo;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    fn effective_home_matches_the_physical_cwd_spelling() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let real = base.join("home");
        let link = base.join("homelink");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real_s = real.to_str().unwrap();
        let pwd = real.join("src");
        let pwd = pwd.to_str().unwrap();

        assert_eq!(super::effective_home(real_s, pwd), real_s);
        assert_eq!(super::effective_home(&format!("{real_s}/"), pwd), real_s);
        assert_eq!(super::effective_home(link.to_str().unwrap(), pwd), real_s);
        // Outside home: the literal value stands.
        assert_eq!(
            super::effective_home(link.to_str().unwrap(), "/etc"),
            link.to_str().unwrap()
        );
        assert_eq!(super::effective_home("/", "/etc"), "/");
        assert_eq!(super::effective_home("", "/etc"), "");
    }

    #[test]
    #[serial]
    fn renders_path_and_git() {
        let tmp = TempDir::new().unwrap();
        // Side-effect: lays down .git/ in tmp so the daemon-or-inline path
        // can discover a repo at this cwd. The Repository handle itself is
        // no longer plumbed through PromptContext.
        let _ = init_repo(tmp.path());

        // SAFETY: test-only
        unsafe { std::env::remove_var("IN_NIX_SHELL") };

        let mut ctx = PromptContext {
            home: "/home/user".to_string(),
            pwd: tmp.path().to_string_lossy().to_string(),
            max_dir_size: None,
            exit_status: 0,
            duration_ms: 0,
            job_count: 0,
            in_tmux: false,
            repo_status: None,
            config: Config::default(),
        };

        let out = render(&mut ctx);
        assert!(out.contains(ARROW), "expected arrows in: {out}");
        assert!(out.contains(BRANCH_ICON), "expected branch icon in: {out}");
    }

    #[test]
    #[serial]
    fn renders_without_repo() {
        // SAFETY: test-only
        unsafe { std::env::remove_var("IN_NIX_SHELL") };

        let mut ctx = PromptContext {
            home: "/home/user".to_string(),
            pwd: "/tmp".to_string(),
            max_dir_size: None,
            exit_status: 0,
            duration_ms: 0,
            job_count: 0,
            in_tmux: false,
            repo_status: None,
            config: Config::default(),
        };

        let out = render(&mut ctx);
        assert!(out.contains(ARROW), "expected arrows in: {out}");
        assert!(!out.contains(BRANCH_ICON), "should not contain branch icon");
    }

    #[test]
    #[serial]
    fn tmux_mode_appends_title_line() {
        let tmp = TempDir::new().unwrap();
        // Side-effect: lays down .git/ in tmp so the daemon-or-inline path
        // can discover a repo at this cwd. The Repository handle itself is
        // no longer plumbed through PromptContext.
        let _ = init_repo(tmp.path());

        // SAFETY: test-only
        unsafe { std::env::remove_var("IN_NIX_SHELL") };

        let mut ctx = PromptContext {
            home: "/home/user".to_string(),
            pwd: tmp.path().to_string_lossy().to_string(),
            max_dir_size: None,
            exit_status: 0,
            duration_ms: 0,
            job_count: 0,
            in_tmux: true,
            repo_status: None,
            config: Config::default(),
        };

        let out = render(&mut ctx);
        let lines: Vec<&str> = out.splitn(2, '\n').collect();
        assert_eq!(lines.len(), 2, "expected two lines in tmux mode: {out}");
        assert!(
            lines[0].contains(BRANCH_ICON),
            "prompt line should have branch"
        );
        assert!(
            lines[1].contains(BRANCH_ICON),
            "tmux title should have branch: {}",
            lines[1]
        );
    }

    #[test]
    #[serial]
    fn no_tmux_single_line() {
        // SAFETY: test-only
        unsafe { std::env::remove_var("IN_NIX_SHELL") };

        let mut ctx = PromptContext {
            home: "/home/user".to_string(),
            pwd: "/tmp".to_string(),
            max_dir_size: None,
            exit_status: 0,
            duration_ms: 0,
            job_count: 0,
            in_tmux: false,
            repo_status: None,
            config: Config::default(),
        };

        let out = render(&mut ctx);
        assert!(!out.contains('\n'), "non-tmux output should be single line");
    }

    #[test]
    #[serial]
    fn full_chain_ends_with_reset() {
        // SAFETY: test-only
        unsafe { std::env::remove_var("IN_NIX_SHELL") };

        let mut ctx = PromptContext {
            home: "/home/user".to_string(),
            pwd: "/home/user/projects".to_string(),
            max_dir_size: Some(20),
            exit_status: 0,
            duration_ms: 0,
            job_count: 0,
            in_tmux: false,
            repo_status: None,
            config: Config::default(),
        };

        let out = render(&mut ctx);
        assert!(out.ends_with(RST), "should end with reset: {out}");
    }
    #[test]
    fn regression_newline_path_keeps_prompt_single_line_and_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("before\nafter");
        std::fs::create_dir(&path).unwrap();
        let config: Config = toml::from_str("[segments]\norder=[\"path\"]").unwrap();
        let mut ctx = PromptContext {
            home: tmp.path().to_string_lossy().into_owned(),
            pwd: path.to_string_lossy().into_owned(),
            max_dir_size: None,
            exit_status: 0,
            duration_ms: 0,
            job_count: 0,
            in_tmux: false,
            repo_status: None,
            config,
        };
        let out = render(&mut ctx);
        assert!(!out.contains('\n'), "path broke prompt framing: {out:?}");
        assert!(out.contains("before\\nafter"));
        assert!(out.ends_with(RST));
        ctx.in_tmux = true;
        let out = render(&mut ctx);
        let lines: Vec<_> = out.split('\n').collect();
        assert_eq!(lines.len(), 2, "only the title separator may be a newline");
        assert!(lines[0].ends_with(RST));
        assert!(lines[1].contains("before\\nafter"));
    }
}
