use std::fmt::Write;

use crate::color::{arrow, fg};
use crate::segments::find_ancestor_file;
use crate::segments::prompt::PromptContext;
use crate::segments::registry::{Segment, SegmentOutput};

const MY_BG: u8 = 208;
const MY_FG: u8 = 0;
const ICON: &str = "\u{E7A8}"; // Nerd Font Rust icon

pub struct RustToolchainSegment;

impl Segment for RustToolchainSegment {
    fn name(&self) -> &'static str {
        "rust_toolchain"
    }

    fn render(&self, ctx: &mut PromptContext, from_bg: Option<u8>) -> SegmentOutput {
        let empty = SegmentOutput {
            text: String::new(),
            end_bg: from_bg,
        };

        // Only show in Rust projects
        if find_ancestor_file(&ctx.pwd, "Cargo.toml", 5).is_none() {
            return empty;
        }

        let Some(toolchain) = read_rust_toolchain(&ctx.pwd) else {
            return empty;
        };

        let mut out = String::with_capacity(128);
        let _ = write!(
            out,
            "{} {}{ICON} {toolchain} ",
            arrow(from_bg, MY_BG),
            fg(MY_FG),
        );
        SegmentOutput {
            text: out,
            end_bg: Some(MY_BG),
        }
    }
}

fn read_rust_toolchain(pwd: &str) -> Option<String> {
    std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| project_toolchain(pwd))
}

fn project_toolchain(pwd: &str) -> Option<String> {
    // Match rustup's nearest-file search. Within one directory the
    // extensionless name wins and supports both TOML and a plain channel.
    for dir in std::path::Path::new(pwd).ancestors().take(6) {
        if let Some(contents) = super::read_version_file(&dir.join("rust-toolchain")) {
            let line = contents.trim();
            if !line.is_empty()
                && !line.contains(char::is_whitespace)
                && !line.starts_with(['[', '#'])
            {
                return Some(line.to_owned());
            }
            return parse_toolchain_toml(&contents);
        }
        if let Some(contents) = super::read_version_file(&dir.join("rust-toolchain.toml")) {
            return parse_toolchain_toml(&contents);
        }
    }
    None
}

/// Extract `channel` from the `[toolchain]` table of a
/// `rust-toolchain.toml` file.
fn parse_toolchain_toml(contents: &str) -> Option<String> {
    let table: toml::Table = toml::from_str(contents).ok()?;
    let channel = table.get("toolchain")?.get("channel")?.as_str()?;
    (!channel.is_empty()).then(|| channel.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    fn parse_toolchain_toml_extracts_channel() {
        let contents = "[toolchain]\nchannel = \"nightly-2024-01-01\"\n";
        assert_eq!(
            parse_toolchain_toml(contents).unwrap(),
            "nightly-2024-01-01"
        );
    }

    #[test]
    fn parse_toolchain_toml_stable() {
        let contents = "[toolchain]\nchannel = \"stable\"\ncomponents = [\"rustfmt\"]\n";
        assert_eq!(parse_toolchain_toml(contents).unwrap(), "stable");
    }

    #[test]
    fn parse_toolchain_toml_ignores_other_sections() {
        let contents = "[other]\nchannel = \"wrong\"\n\n[toolchain]\nchannel = \"nightly\"\n";
        assert_eq!(parse_toolchain_toml(contents).unwrap(), "nightly");
    }

    #[test]
    fn parse_toolchain_toml_ignores_comments_and_lookalike_keys() {
        let contents = "[toolchain]\nchannels = \"wrong\"\n\
                        channel = \"nightly-2026-01-01\" # pinned for foo\n";
        assert_eq!(
            parse_toolchain_toml(contents).unwrap(),
            "nightly-2026-01-01"
        );
    }

    #[test]
    fn parse_toolchain_toml_missing_channel() {
        let contents = "[toolchain]\ncomponents = [\"rustfmt\"]\n";
        assert!(parse_toolchain_toml(contents).is_none());
    }

    #[test]
    fn nearest_toolchain_file_accepts_toml_without_extension() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(
            tmp.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel='stable'",
        )
        .unwrap();
        std::fs::write(
            nested.join("rust-toolchain"),
            "[toolchain]\nchannel='nightly'",
        )
        .unwrap();
        assert_eq!(
            project_toolchain(nested.to_str().unwrap()).as_deref(),
            Some("nightly")
        );
    }

    #[test]
    fn reads_toolchain_toml_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable\"\n",
        )
        .unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        assert_eq!(project_toolchain(&pwd).unwrap(), "stable");
    }

    #[test]
    fn reads_legacy_rust_toolchain_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("rust-toolchain"), "nightly\n").unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        assert_eq!(project_toolchain(&pwd).unwrap(), "nightly");
    }

    #[test]
    fn extensionless_file_wins_in_same_directory() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable\"\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("rust-toolchain"), "nightly\n").unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        assert_eq!(project_toolchain(&pwd).unwrap(), "nightly");
    }

    #[test]
    #[serial]
    fn reads_rustup_toolchain_env() {
        let tmp = TempDir::new().unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        std::fs::write(tmp.path().join("rust-toolchain"), "nightly").unwrap();
        unsafe { std::env::set_var("RUSTUP_TOOLCHAIN", "beta") };
        assert_eq!(read_rust_toolchain(&pwd).unwrap(), "beta");
        unsafe { std::env::remove_var("RUSTUP_TOOLCHAIN") };
    }

    #[test]
    #[serial]
    fn no_toolchain_returns_none() {
        let tmp = TempDir::new().unwrap();
        let pwd = tmp.path().to_string_lossy().to_string();
        unsafe { std::env::remove_var("RUSTUP_TOOLCHAIN") };
        assert!(read_rust_toolchain(&pwd).is_none());
    }
}
