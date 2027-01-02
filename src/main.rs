#![deny(clippy::print_stdout)]
use std::env;
use std::path::Path;

#[cfg(feature = "banner")]
use chevron::banner;
#[cfg(feature = "weather")]
use chevron::weather;
use chevron::{color, configure, doctor, health, repo_status, segments, shell};

fn main() {
    chevron::init_probe_launcher();
    #[cfg(feature = "daemon")]
    chevron::daemon::init_cli();
    std::process::exit(dispatch());
}

/// Let go of what the spawning process handed down. A daemon started
/// from a prompt inherits that shell's working directory and every
/// descriptor the shell left inheritable — among them the read end of
/// its live-prompt pipe, which then never reports the shell's death to
/// the helper writing into it, while the directory pins its volume
/// against unmounting for as long as the daemon lives.
#[cfg(feature = "daemon")]
fn detach_from_spawner() {
    let _ = std::env::set_current_dir("/");
    let Ok(entries) = std::fs::read_dir("/dev/fd") else {
        return;
    };
    // Collect first: the listing itself holds a descriptor.
    let inherited: Vec<libc::c_int> = entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in inherited {
        #[expect(
            clippy::disallowed_methods,
            reason = "inherited descriptors have no Rust owner to drop"
        )]
        // SAFETY: CLI dispatch precedes opening any files or spawning
        // threads. No Rust handle owns an inherited fd above stdio.
        unsafe {
            libc::close(fd);
        }
    }
}

#[allow(clippy::too_many_lines)]
fn dispatch() -> i32 {
    // Lossy, not `env::args()`: that panics on a non-UTF-8 argument, and
    // the shell hooks pass `$PWD` and the raw command line as argv.
    let args: Vec<String> = env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    match args.get(1).map(String::as_str) {
        Some("path") => {
            let home = env::var("HOME").unwrap_or_default();
            let pwd = env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let max_dir_size = args.get(2).and_then(|s| s.parse::<usize>().ok());
            // render_aware discovers any git repo so the path collapses
            // to a repo-relative form when applicable (chevron-ir6).
            let segment = segments::path::render_aware(&home, &pwd, max_dir_size);
            chevron::cli_print!("{}", color::printable_styled(&segment));
        }
        Some("git") => {
            let segment = segments::git::render(Path::new("."));
            chevron::cli_print!("{}", color::printable_styled(&segment));
        }
        Some("nix-shell") => {
            chevron::cli_print!(
                "{}",
                color::printable_styled(&segments::nix_shell::render())
            );
        }
        Some("aws") => chevron::cli_print!("{}", color::printable_styled(&segments::aws::render())),
        Some("prompt") => {
            let max_dir_size = args.get(2).and_then(|s| s.parse().ok());
            let exit_status = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
            let duration_ms = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(0);
            let job_count = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
            #[cfg(chevron_bench)]
            let start = std::time::Instant::now();
            let mut ctx = segments::prompt::PromptContext::gather(
                max_dir_size,
                exit_status,
                duration_ms,
                job_count,
            );
            #[cfg(chevron_bench)]
            let (cache_start, render_start) = {
                let cache_start = std::time::Instant::now();
                segments::prompt::read_benchmark_snapshot(&mut ctx);
                (cache_start, std::time::Instant::now())
            };
            let raw = segments::prompt::render(&mut ctx);
            let shell = env::var("CHEVRON_SHELL").unwrap_or_default();
            // Only the prompt line gets escape wrapping; tmux title is plain.
            let printed = if let Some((prompt, title)) = raw.split_once('\n') {
                format!("{}\n{}", color::wrap_for_shell(&shell, prompt), title)
            } else {
                color::wrap_for_shell(&shell, &raw)
            };
            #[cfg(chevron_bench)]
            let printed = format!(
                "{printed}\nbench {} {} {}",
                cache_start.duration_since(start).as_nanos(),
                render_start.duration_since(cache_start).as_nanos(),
                render_start.elapsed().as_nanos(),
            );
            chevron::cli_print!("{printed}");
        }
        Some("tmux-title") => {
            let home = env::var("HOME").unwrap_or_default();
            let pwd = env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let title = segments::tmux_title::render(&home, &pwd);
            chevron::cli_print!("{}\n", color::printable(&title));
        }
        Some("init") => {
            // `--instant-prompt` short-circuits config loading — the snippet
            // is pure shell with no config dependence.
            if args.get(3).map(String::as_str) == Some("--instant-prompt") {
                if args.get(2).map(String::as_str) == Some("zsh") {
                    chevron::cli_print!("{}", shell::init_zsh_instant_prompt());
                } else {
                    eprintln!("Usage: chevron init zsh --instant-prompt (zsh-only feature)");
                    return 1;
                }
            } else {
                // Read config so the init script's `[shell]` defaults are
                // baked in. Env vars set before sourcing still win.
                let cfg = chevron::config::Config::load();
                match args.get(2).map(String::as_str) {
                    Some("zsh") => {
                        retire_legacy_prompt_cache();
                        chevron::cli_print!("{}", shell::init_zsh_with(&cfg.shell));
                    }
                    Some("bash") => chevron::cli_print!("{}", shell::init_bash_with(&cfg.shell)),
                    Some("fish") => chevron::cli_print!("{}", shell::init_fish_with(&cfg.shell)),
                    _ => {
                        eprintln!("Usage: chevron init <zsh|bash|fish>");
                        return 1;
                    }
                }
            }
        }
        Some("status") => return repo_status::run(),
        Some("health") => return health::run(&args[2..]),
        Some("doctor") => return doctor::run(&args[2..]),
        Some("configure") => return configure::run(&args[2..]),
        #[cfg(feature = "daemon")]
        Some(chevron::daemon::git_scan::COMMAND) => {
            if chevron::daemon::git_scan::run(env::args_os().skip(2)).is_err() {
                return 1;
            }
        }
        #[cfg(feature = "daemon")]
        Some("capture") => return chevron::capture::run(&args[2..]),
        #[cfg(feature = "daemon")]
        Some("event") => return chevron::event::run(&args[2..]),
        #[cfg(feature = "daemon")]
        Some("history") => return chevron::history::run(&args[2..]),
        #[cfg(feature = "daemon")]
        Some("subscribe") => return chevron::subscribe::run(&args[2..]),
        #[cfg(feature = "daemon")]
        Some("daemon") => match args.get(2).map(String::as_str) {
            Some("serve") => {
                detach_from_spawner();
                if let Err(e) = chevron::daemon::lifecycle::serve() {
                    eprintln!("chevrond: {e}");
                    return 1;
                }
            }
            Some("start") => {
                if let Err(e) = chevron::daemon::client::try_spawn_async() {
                    eprintln!("chevrond: refusing to start: {e}");
                    return 1;
                }
            }
            Some("stop") => return chevron::daemon::lifecycle::stop(),
            Some("status") => return chevron::daemon::lifecycle::status(),
            Some("stats") => return chevron::daemon::client::print_stats(&args[3..]),
            Some("version") => return chevron::daemon::client::print_version(),
            _ => {
                eprintln!("Usage: chevron daemon <serve|start|stop|status|stats|version>");
                return 1;
            }
        },
        #[cfg(feature = "host")]
        Some("host") => return chevron::host::run(&args[2..]),
        Some("version" | "--version" | "-V") => {
            chevron::cli_print!(
                "chevron {} ({})\n",
                env!("CARGO_PKG_VERSION"),
                env!("CHEVRON_BUILD_ID")
            );
        }
        #[cfg(feature = "banner")]
        Some("banner") => {
            // `banner text`: the card drawn as text; otherwise the image,
            // as `banner [scale] [palette] [type] [title]`.
            let result = if args.get(2).map(String::as_str) == Some("text") {
                banner::print_text()
            } else {
                let scale = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2u32);
                let palette = args.get(3).map_or("cyber", String::as_str);
                let banner_type = args.get(4).map(String::as_str);
                let title = args.get(5).map(String::as_str);
                banner::generate(scale, palette, banner_type, title)
            };
            if let Err(error) = result {
                return chevron::output::error_code(&error);
            }
        }
        #[cfg(feature = "weather")]
        Some("weather") => weather::run(&args[2..]),
        _ => {
            let features: &[&str] = &[
                "path",
                "git",
                "nix-shell",
                "aws",
                "prompt",
                "tmux-title",
                "init",
                "status",
                "health",
                "doctor",
                "configure",
                #[cfg(feature = "daemon")]
                "daemon",
                #[cfg(feature = "daemon")]
                "capture",
                #[cfg(feature = "daemon")]
                "event",
                #[cfg(feature = "daemon")]
                "history",
                #[cfg(feature = "daemon")]
                "subscribe",
                #[cfg(feature = "host")]
                "host",
                "version",
                #[cfg(feature = "banner")]
                "banner",
                #[cfg(feature = "weather")]
                "weather",
            ];
            eprintln!("Usage: chevron <{}>", features.join("|"));
            return 1;
        }
    }
    0
}

/// Remove the retired v1 rendered-prompt cache on Zsh startup so a
/// still-pasted v1 instant-prompt block finds nothing to paint. Silent except
/// for a parent directory the cleanup refuses to touch: on that host another
/// user may control what that block paints, which is worth one line of stderr
/// per shell start. `CHEVRON_NOTICE=0` silences the line; `chevron doctor`
/// carries the detail either way.
fn retire_legacy_prompt_cache() {
    if let chevron::legacy_cache::Cleanup::UnsafeParent(reason) = chevron::legacy_cache::retire()
        && env::var("CHEVRON_NOTICE").ok().as_deref() != Some("0")
    {
        eprintln!("chevron: {reason}; run `chevron doctor` for details");
    }
}
