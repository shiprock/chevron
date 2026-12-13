//! Bounded static discovery, never shell evaluation. Module files are evidence
//! of configuration, not proof that a conditional/custom loader executed them.
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::ShellTarget;

const MAX_ENTRIES: usize = 128;
const MAX_FILE_BYTES: u64 = 64 * 1024;

pub(super) fn active_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

pub(super) fn files(home: &str, target: ShellTarget) -> Vec<(PathBuf, String)> {
    let mut queue: VecDeque<_> = target
        .candidates()
        .iter()
        .map(|p| (Path::new(home).join(p), 0))
        .collect();
    // Zsh configurations commonly use a custom module loader, as Pat's does.
    // Discover conventional module directories without interpreting that code.
    if matches!(target, ShellTarget::Zsh) {
        queue.push_back((Path::new(home).join(".zsh"), 0));
        queue.push_back((Path::new(home).join(".config/zsh"), 0));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut visited = 0;
    while let Some((path, depth)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_ENTRIES {
            break;
        }
        if depth > 8 {
            continue;
        }
        let Ok(real) = path.canonicalize() else {
            continue;
        };
        if !seen.insert(real) {
            continue;
        }
        let Ok(meta) = path.metadata() else {
            continue;
        };
        if meta.is_dir() {
            let Ok(entries) = path.read_dir() else {
                continue;
            };
            let mut paths: Vec<_> = entries
                .take(MAX_ENTRIES)
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            paths.sort();
            for child in paths {
                if child.is_dir() || child.extension().is_some_and(|e| e == "zsh" || e == "sh") {
                    queue.push_back((child, depth + 1));
                }
            }
            continue;
        }
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut contents = String::new();
        if file
            .take(MAX_FILE_BYTES + 1)
            .read_to_string(&mut contents)
            .is_err()
            || contents.len() as u64 > MAX_FILE_BYTES
        {
            continue;
        }
        for line in active_lines(&contents) {
            if let Some(source) = source_path(line, home) {
                queue.push_back((source, depth + 1));
            }
        }
        out.push((path, contents));
    }
    out
}

fn source_path(line: &str, home: &str) -> Option<PathBuf> {
    let rest = line
        .strip_prefix("source ")
        .or_else(|| line.strip_prefix(". "))?
        .trim();
    // Join adjacent literal fragments such as "$HOME"/"my prompt.sh".
    // Only expand a leading home reference, never evaluate shell code.
    let mut path = String::new();
    let mut quote = None;
    let mut home_prefix = false;
    for (i, ch) in rest.char_indices() {
        match ch {
            c if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(ch),
            ' ' | '\t' | ';' if quote.is_none() => break,
            '`' | '(' | ')' | '\\' => return None,
            '$' if path.is_empty() && quote != Some('\'') => {
                // Quotes cannot splice a variable name ($HO"ME" is not $HOME).
                if !rest[i..].starts_with("$HOME") && !rest[i..].starts_with("${HOME}") {
                    return None;
                }
                home_prefix = true;
                path.push(ch);
            }
            '$' if quote != Some('\'') => return None,
            _ => path.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    let suffix = if home_prefix {
        path.strip_prefix("$HOME/")
            .or_else(|| path.strip_prefix("${HOME}/"))
    } else if rest.starts_with("~/") {
        path.strip_prefix("~/")
    } else {
        None
    };
    let expanded = if let Some(suffix) = suffix {
        // Path::join would discard home for a repeated slash.
        Path::new(home).join(suffix.trim_start_matches('/'))
    } else {
        PathBuf::from(path)
    };
    // Relative paths depend on the shell's runtime working directory.
    expanded.is_absolute().then_some(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_literal_sources_and_stops_at_cycles_and_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        std::fs::write(
            tmp.path().join(".zshrc"),
            "source \"$HOME/prompt.sh\"\nsource \"$(touch BAD)\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("prompt.sh"),
            ". ${HOME}/.zshrc\neval \"$(chevron init zsh)\"\n",
        )
        .unwrap();
        let found = files(home, ShellTarget::Zsh);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|(_, text)| text.contains("chevron init")));
        assert_eq!(source_path("source \"$(touch BAD)\"", home), None);
        assert_eq!(source_path("source relative.sh", home), None);
    }

    #[test]
    fn respects_quotes_on_home_prefixes() {
        for line in [
            "source '$HOME/a'",
            ". '${HOME}/a'",
            "source '~/a'",
            r#"source "~/a""#,
        ] {
            assert_eq!(source_path(line, "/home/test"), None, "{line}");
        }
        for line in ["source ~/a", r#". "$HOME/a""#, "source '/home/test/a'"] {
            assert_eq!(
                source_path(line, "/home/test"),
                Some("/home/test/a".into()),
                "{line}"
            );
        }
    }

    #[test]
    fn joins_literal_source_fragments_under_home() {
        for line in [
            r#"source "$HOME"/a"#,
            r#". "${HOME}"/a"#,
            "source $HOME//a",
            "source ~//a",
            r#"source "$HOME/"a"#,
        ] {
            assert_eq!(
                source_path(line, "/home/test"),
                Some("/home/test/a".into()),
                "{line}"
            );
        }
        for line in [
            "source '$HOME'/a",
            r#"source "$HOME"/$(touch BAD)"#,
            r#"source "$HOME"/$module"#,
            r#"source $HO"ME"/a"#,
            r#"source "$HOME"/"unclosed"#,
        ] {
            assert_eq!(source_path(line, "/home/test"), None, "{line}");
        }
    }

    #[test]
    fn handles_nix_style_symlinked_module_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = tempfile::tempdir().unwrap();
        std::fs::write(
            modules.path().join("prompt.zsh"),
            "eval \"$(chevron init zsh)\"",
        )
        .unwrap();
        std::os::unix::fs::symlink(modules.path(), tmp.path().join(".zsh")).unwrap();
        let found = files(tmp.path().to_str().unwrap(), ShellTarget::Zsh);
        assert_eq!(found.len(), 1);
        assert!(found[0].0.ends_with(".zsh/prompt.zsh"));
    }
}
