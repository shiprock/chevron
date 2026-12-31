use std::fmt::Write;

use crate::color::{arrow, fg};
use crate::segments::prompt::PromptContext;
use crate::segments::registry::{Segment, SegmentOutput};

const MY_BG: u8 = 27;
const MY_FG: u8 = 15;
const ICON: &str = "\u{2388}"; // Helm symbol

pub struct K8sSegment;

impl Segment for K8sSegment {
    fn name(&self) -> &'static str {
        "k8s"
    }

    fn render(&self, _ctx: &mut PromptContext, from_bg: Option<u8>) -> SegmentOutput {
        let Some(context) = read_kube_context() else {
            return SegmentOutput {
                text: String::new(),
                end_bg: from_bg,
            };
        };

        let mut out = String::with_capacity(128);
        let _ = write!(
            out,
            "{} {}{ICON} {context} ",
            arrow(from_bg, MY_BG),
            fg(MY_FG),
        );
        SegmentOutput {
            text: out,
            end_bg: Some(MY_BG),
        }
    }
}

#[derive(serde::Deserialize)]
struct KubeConfig {
    #[serde(rename = "current-context")]
    current_context: Option<String>,
}

fn context_in(path: &std::path::Path) -> Option<String> {
    let contents = crate::file_io::read_text(path, 4 * 1024 * 1024).ok()?;
    serde_saphyr::from_str::<KubeConfig>(&contents)
        .ok()?
        .current_context
        .filter(|name| !name.is_empty())
}

fn read_kube_context() -> Option<String> {
    if let Some(paths) = std::env::var_os("KUBECONFIG").filter(|v| !v.is_empty()) {
        // The first file to define the context wins. Ignore empty filenames.
        return std::env::split_paths(&paths)
            .filter(|path| !path.as_os_str().is_empty())
            .find_map(|path| context_in(&path));
    }
    context_in(&crate::config::env_dir("HOME")?.join(".kube/config"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    #[serial]
    fn no_kubeconfig_returns_none() {
        let tmp = TempDir::new().unwrap();
        let fake = tmp.path().join("nonexistent");
        unsafe { std::env::set_var("KUBECONFIG", fake.to_str().unwrap()) };
        assert!(read_kube_context().is_none());
        unsafe { std::env::remove_var("KUBECONFIG") };
    }

    #[test]
    #[serial]
    fn reads_current_context() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config");
        std::fs::write(
            &config,
            "apiVersion: v1\ncurrent-context: my-cluster\nkind: Config\n",
        )
        .unwrap();
        unsafe { std::env::set_var("KUBECONFIG", config.to_str().unwrap()) };
        assert_eq!(read_kube_context().unwrap(), "my-cluster");
        unsafe { std::env::remove_var("KUBECONFIG") };
    }

    #[test]
    #[serial]
    fn reads_quoted_context() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config");
        std::fs::write(
            &config,
            "current-context: \"arn:aws:eks:us-east-1:123:cluster/prod\"\n",
        )
        .unwrap();
        unsafe { std::env::set_var("KUBECONFIG", config.to_str().unwrap()) };
        assert_eq!(
            read_kube_context().unwrap(),
            "arn:aws:eks:us-east-1:123:cluster/prod"
        );
        unsafe { std::env::remove_var("KUBECONFIG") };
    }

    #[test]
    fn context_parsing_accepts_aliases_and_json_and_skips_invalid_files() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config");
        for (contents, expected) in [
            (
                "contexts:\n- name: &name 'dev: east'\n  context: {cluster: east}\ncurrent-context: *name\n",
                Some("dev: east"),
            ),
            (r#"{"current-context":"prod","users":[]}"#, Some("prod")),
            ("current-context: null\n", None),
            ("current-context: one\ncurrent-context: two\n", None),
            ("current-context: prod\nusers: [", None),
        ] {
            std::fs::write(&path, contents).unwrap();
            assert_eq!(context_in(&path).as_deref(), expected, "{contents}");
        }
    }

    #[test]
    #[serial]
    fn merges_contexts_in_order_and_decodes_yaml() {
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("one");
        let second = tmp.path().join("two");
        std::fs::write(&first, "extension:\n  current-context: ignored\n").unwrap();
        std::fs::write(&second, "current-context: 'qa #1' # comment\n").unwrap();
        let paths = std::env::join_paths([std::path::Path::new(""), &first, &second]).unwrap();
        unsafe { std::env::set_var("KUBECONFIG", paths) };
        assert_eq!(read_kube_context().as_deref(), Some("qa #1"));
        std::fs::write(&first, "current-context: prod\n").unwrap();
        assert_eq!(read_kube_context().as_deref(), Some("prod"));
        unsafe { std::env::remove_var("KUBECONFIG") };
    }

    #[test]
    #[serial]
    fn empty_context_returns_none() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config");
        std::fs::write(&config, "current-context:\n").unwrap();
        unsafe { std::env::set_var("KUBECONFIG", config.to_str().unwrap()) };
        assert!(read_kube_context().is_none());
        unsafe { std::env::remove_var("KUBECONFIG") };
    }
}
