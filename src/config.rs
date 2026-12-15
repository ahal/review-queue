//! `config.toml` schema: review sources and where canonical repos live.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Directory rq scans for existing checkouts to use as canonical repos (see `crate::workdir`)
    /// instead of cloning its own copy.
    #[serde(default)]
    pub workdir: Option<PathBuf>,
    /// Clone into the data dir without asking, whenever a review's repo isn't found in
    /// `workdir`. Set by answering "always" to the clone prompt (see `set_auto_clone`).
    #[serde(default)]
    pub auto_clone: bool,
    /// Create workspaces during sync for every queued stack that doesn't have one.
    #[serde(default)]
    pub auto_workspace: bool,
    /// How `rq show` orders reviews; the TUI's `s` key toggles it for the session.
    #[serde(default)]
    pub sort: SortOrder,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetConfig>,

    #[serde(default)]
    pub source: SourcesConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "RawTargetConfig")]
pub struct TargetConfig {
    pub description: Option<String>,
    pub command: Option<String>,
    pub key: Option<String>,
    pub workspace: bool,
    pub wait: bool,
    // Built-ins must reject explicit workspace/wait fields they don't support, even when set to
    // their defaults.
    #[serde(skip)]
    pub(crate) explicit_workspace: bool,
    #[serde(skip)]
    pub(crate) explicit_wait: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTargetConfig {
    description: Option<String>,
    command: Option<String>,
    key: Option<String>,
    workspace: Option<bool>,
    wait: Option<bool>,
}

impl From<RawTargetConfig> for TargetConfig {
    fn from(raw: RawTargetConfig) -> Self {
        Self {
            explicit_workspace: raw.workspace.is_some(),
            explicit_wait: raw.wait.is_some(),
            description: raw.description,
            command: raw.command,
            key: raw.key,
            workspace: raw.workspace.unwrap_or(true),
            wait: raw.wait.unwrap_or(true),
        }
    }
}

/// Each source is a fixed, hardcoded slot (`[source.github]`, `[source.moz-phab]`) rather than a
/// list - there's exactly one of each kind, and its id-namespace prefix (see
/// `crate::source::github::NAME`/`crate::source::moz_phab::NAME`) is likewise hardcoded, not
/// user-configurable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourcesConfig {
    #[serde(default)]
    pub github: Option<GithubConfig>,
    /// Mozilla's Phabricator, via the `moz-phab` CLI - not a general-purpose Phabricator source.
    /// See `crate::source::moz_phab` for why.
    #[serde(rename = "moz-phab", default)]
    pub moz_phab: Option<MozPhabConfig>,
}

impl SourcesConfig {
    /// With no source configured at all, use every source with its defaults.
    fn default_if_empty(&mut self) {
        if self.github.is_none() && self.moz_phab.is_none() {
            self.github = Some(GithubConfig::default());
            self.moz_phab = Some(MozPhabConfig::default());
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MozPhabConfig {
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub token_cmd: Option<String>,
    #[serde(default = "default_true")]
    pub include_groups: bool,
}

pub const DEFAULT_PHAB_URL: &str = "https://phabricator.services.mozilla.com";

impl Default for MozPhabConfig {
    fn default() -> Self {
        Self {
            url: DEFAULT_PHAB_URL.to_string(),
            token: None,
            token_cmd: None,
            include_groups: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GithubConfig {
    /// REST API base URL. Defaults to `https://api.github.com`; set this for GitHub Enterprise
    /// (typically `https://{host}/api/v3`).
    #[serde(default)]
    pub api_url: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub token_cmd: Option<String>,
    #[serde(default)]
    pub ignore_repos: Vec<String>,
    #[serde(default)]
    pub ignore_authors: Vec<String>,
    #[serde(default)]
    pub ignore_teams: Vec<String>,
    #[serde(default)]
    pub include_drafts: bool,
}

/// Order of the review list. Either way, a stack's reviews stay together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    /// By source, then repo and id.
    #[default]
    Id,
    /// Least recently modified first; reviews with no known modification time go last. A stack
    /// sits at its oldest member.
    Modified,
}

impl SortOrder {
    pub fn toggled(self) -> Self {
        match self {
            Self::Id => Self::Modified,
            Self::Modified => Self::Id,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Modified => "modified",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VcsKind {
    Git,
    Jj,
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        // Go through serde so the field defaults live in one place.
        toml::from_str("").expect("an empty config is valid")
    }
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        if !path.exists() {
            let mut config = Self::default();
            config.source.default_if_empty();
            return Ok(config);
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let raw: toml::Value =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
        if raw.get("open_command").is_some() || raw.get("open_command_wait").is_some() {
            bail!("open_command / open_command_wait replaced by `[targets.<id>]`, see README");
        }
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;

        crate::target::resolve(&config.targets)?;
        config.source.default_if_empty();
        config.data_dir = config.data_dir.map(|p| expand_tilde(&p));
        config.workdir = config.workdir.map(|p| expand_tilde(&p));
        Ok(config)
    }
}

/// `PathBuf`'s `Deserialize` treats `~` as a literal path component, so config paths need this
/// run explicitly - nothing does it for free the way a shell would.
fn expand_tilde(path: &std::path::Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => match directories::BaseDirs::new() {
            Some(base_dirs) => base_dirs.home_dir().join(rest),
            None => path.to_path_buf(),
        },
        Err(_) => path.to_path_buf(),
    }
}

/// Record a "always clone without asking" answer to the clone prompt. Prepended (rather than
/// appended, like nothing else in this file does) because appending a bare `key = value` after
/// one of `config.toml`'s `[source.*]` tables would parse as belonging to that table instead of
/// to the top-level document.
pub fn set_auto_clone(path: &std::path::Path) -> Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, format!("auto_clone = true\n{existing}"))
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_config() {
        let text = r#"
workdir = "~/dev"

[source.moz-phab]
url = "https://phabricator.services.mozilla.com"

[source.github]
ignore_repos = ["mozilla/some-noisy-repo"]
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(
            cfg.source.moz_phab.unwrap().url,
            "https://phabricator.services.mozilla.com"
        );
        assert_eq!(
            cfg.source.github.unwrap().ignore_repos,
            vec!["mozilla/some-noisy-repo".to_string()]
        );
        assert_eq!(cfg.workdir, Some(PathBuf::from("~/dev")));
        assert!(!cfg.auto_clone);
        assert!(!cfg.auto_workspace);
    }

    #[test]
    fn parses_sort() {
        assert_eq!(Config::default().sort, SortOrder::Id);
        let cfg: Config = toml::from_str("sort = 'modified'").unwrap();
        assert_eq!(cfg.sort, SortOrder::Modified);
        assert!(toml::from_str::<Config>("sort = 'date'").is_err());
    }

    #[test]
    fn parses_auto_workspace() {
        let cfg: Config = toml::from_str("auto_workspace = true").unwrap();
        assert!(cfg.auto_workspace);
        assert!(!Config::default().auto_workspace);
    }

    #[test]
    fn parses_targets() {
        let cfg: Config = toml::from_str(
            r#"
[targets.diffview]
description = "Diffview"
command = "nvim +DiffviewOpen"
key = "v"
"#,
        )
        .unwrap();
        let target = &cfg.targets["diffview"];
        assert_eq!(target.command.as_deref(), Some("nvim +DiffviewOpen"));
        assert!(target.workspace);
        assert!(target.wait);
    }

    #[test]
    fn rejects_unknown_target_fields() {
        let err = toml::from_str::<Config>(
            r#"
[targets.diffview]
command = "nvim +DiffviewOpen"
keys = "v"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown field `keys`"));
    }

    #[test]
    fn old_open_options_require_migration() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for text in [r#"open_command = "nvim""#, "open_command_wait = false"] {
            std::fs::write(&path, text).unwrap();
            assert!(
                Config::load(&path)
                    .unwrap_err()
                    .to_string()
                    .contains("replaced by `[targets.<id>]`, see README")
            );
        }
    }

    #[test]
    fn load_validates_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[targets.browser]\nworkspace = true").unwrap();
        assert!(
            Config::load(&path)
                .unwrap_err()
                .to_string()
                .contains("built-in target")
        );
    }

    #[test]
    fn missing_file_is_default_config() {
        let cfg = Config::load(std::path::Path::new("/nonexistent/config.toml")).unwrap();
        assert!(cfg.source.github.is_some());
        assert_eq!(cfg.source.moz_phab.unwrap().url, DEFAULT_PHAB_URL);
        assert!(cfg.workdir.is_none());
    }

    #[test]
    fn no_sources_defaults_to_all() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "workdir = \"~/dev\"").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.source.github.is_some());
        let phab = cfg.source.moz_phab.unwrap();
        assert_eq!(phab.url, DEFAULT_PHAB_URL);
        assert!(phab.include_groups);
    }

    #[test]
    fn configured_sources_are_not_defaulted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[source.github]").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.source.github.is_some());
        assert!(cfg.source.moz_phab.is_none());
    }

    #[test]
    fn load_expands_tilde_in_data_dir_and_workdir_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
data_dir = "~/rq-data"
workdir = "~/dev"
"#,
        )
        .unwrap();

        let cfg = Config::load(&config_path).unwrap();
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();

        assert_eq!(cfg.data_dir, Some(home.join("rq-data")));
        assert_eq!(cfg.workdir, Some(home.join("dev")));
        assert!(
            !cfg.workdir.unwrap().starts_with("~"),
            "the literal `~` component must be gone"
        );
    }

    #[test]
    fn set_auto_clone_prepends_and_survives_a_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[source.github]
"#,
        )
        .unwrap();

        set_auto_clone(&config_path).unwrap();

        let cfg = Config::load(&config_path).unwrap();
        assert!(cfg.auto_clone);
        assert!(cfg.source.github.is_some(), "existing sources must survive");
    }

    #[test]
    fn set_auto_clone_creates_a_missing_config_file() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("nested").join("config.toml");

        set_auto_clone(&config_path).unwrap();

        assert!(Config::load(&config_path).unwrap().auto_clone);
    }
}
