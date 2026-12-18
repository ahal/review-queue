//! Configurable actions for opening reviews, with validated TUI shortcuts.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use crate::config::TargetConfig;

#[derive(Debug, Clone)]
pub enum Action {
    Browser,
    Command {
        command: String,
        workspace: bool,
        wait: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Target {
    pub id: String,
    pub description: String,
    pub key: Option<char>,
    pub action: Action,
}

/// Opens the whole stack, not just the positioned patch; `RQ_SERIES` is always set for
/// workspace targets, so the `:?` only fires if computing it failed. No apostrophes in the
/// message: bash 3.2 treats one inside `"${...:?...}"` as opening a quote.
#[cfg(unix)]
const LRV_COMMAND: &str =
    r#"exec lrv --series "${RQ_SERIES:?could not determine the stack range}""#;
#[cfg(windows)]
const LRV_COMMAND: &str = r#"if not defined RQ_SERIES (echo could not determine the stack range 1>&2 & exit /b 1) else lrv --series "%RQ_SERIES:"=\"%""#;

pub fn resolve(cfg: &BTreeMap<String, TargetConfig>) -> Result<Vec<Target>> {
    resolve_with(cfg, on_path("lrv"))
}

/// `resolve`, with whether `lrv` is installed given rather than looked up.
pub(crate) fn resolve_with(cfg: &BTreeMap<String, TargetConfig>, lrv: bool) -> Result<Vec<Target>> {
    let mut targets = vec![Target {
        id: "browser".into(),
        description: "Open in browser".into(),
        key: Some('o'),
        action: Action::Browser,
    }];
    // Offered when installed, or when configured (so a missing binary fails loudly on use rather
    // than the config erroring).
    if lrv || cfg.contains_key("lrv") {
        targets.push(Target {
            id: "lrv".into(),
            description: "Open in lrv".into(),
            key: None,
            action: Action::Command {
                command: LRV_COMMAND.into(),
                workspace: true,
                wait: true,
            },
        });
    }
    for (id, config) in cfg {
        let target = if let Some(idx) = targets.iter().position(|t| t.id == *id) {
            let target = &mut targets[idx];
            match (&config.command, &mut target.action) {
                // A command replaces the built-in lrv invocation wholesale.
                (Some(command), Action::Command { .. }) => {
                    target.action = Action::Command {
                        command: command.clone(),
                        workspace: config.workspace,
                        wait: config.wait,
                    };
                }
                // Without one, only `wait` can be tuned: the built-in invocation needs the
                // workspace (for `RQ_SERIES`).
                (None, Action::Command { wait, .. }) => {
                    if config.explicit_workspace {
                        bail!("built-in target `{id}` only allows workspace with a command");
                    }
                    if config.explicit_wait {
                        *wait = config.wait;
                    }
                }
                (_, Action::Browser)
                    if config.command.is_some()
                        || config.explicit_workspace
                        || config.explicit_wait =>
                {
                    bail!("built-in target `{id}` only allows description and key");
                }
                _ => {}
            }
            target
        } else {
            let Some(command) = &config.command else {
                if id == "workspace" {
                    bail!(
                        "the built-in `workspace` target was removed; give `[targets.workspace]` \
                         a command (e.g. a tmux popup), see README"
                    );
                }
                bail!("target `{id}` requires command");
            };
            targets.push(Target {
                id: id.clone(),
                description: id.clone(),
                key: None,
                action: Action::Command {
                    command: command.clone(),
                    workspace: config.workspace,
                    wait: config.wait,
                },
            });
            targets.last_mut().unwrap()
        };
        if let Some(description) = &config.description {
            target.description.clone_from(description);
        }
        if let Some(key) = &config.key {
            let mut chars = key.chars();
            target.key = chars.next();
            if chars.next().is_some() || target.key.is_some_and(char::is_control) {
                bail!("target `{id}` key must be a single printable character or empty");
            }
        }
    }
    let mut keys = BTreeSet::new();
    for target in &targets {
        if let Some(key) = target.key {
            if "jkhlqdfrs?".contains(key) {
                bail!("target `{}` key `{key}` is reserved", target.id);
            }
            if !keys.insert(key) {
                bail!("duplicate target key `{key}`");
            }
        }
    }
    Ok(targets)
}

/// Whether an executable named `name` is on `PATH`.
fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| is_executable(&dir.join(name))))
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(path: &std::path::Path) -> bool {
    path.with_extension("exe").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn configured(text: &str) -> Result<Vec<Target>> {
        resolve_with(&toml::from_str::<Config>(text).unwrap().targets, false)
    }

    #[test]
    fn defaults() {
        let targets = resolve_with(&BTreeMap::new(), false).unwrap();
        assert_eq!(
            targets.iter().map(|t| t.key).collect::<Vec<_>>(),
            [Some('o')]
        );
    }

    #[test]
    fn overrides_and_order() {
        let targets = configured(
            r#"
[targets.z]
command = "z"
[targets.a]
command = "a"
[targets.browser]
key = "b"
description = "Browser"
[targets.workspace]
command = "tmux display-popup -E"
key = "w"
"#,
        )
        .unwrap();
        assert_eq!(
            targets.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["browser", "a", "workspace", "z"]
        );
        assert_eq!(targets[0].key, Some('b'));
        assert_eq!(targets[0].description, "Browser");
        assert_eq!(targets[2].key, Some('w'));
        assert!(matches!(
            targets[2].action,
            Action::Command {
                workspace: true,
                ..
            }
        ));
    }

    #[test]
    fn old_workspace_builtin_requires_migration() {
        let err = configured("[targets.workspace]\nkey = 'w'").unwrap_err();
        assert!(
            err.to_string()
                .contains("built-in `workspace` target was removed")
        );
    }

    #[test]
    fn lrv_builtin() {
        let ids = |targets: &[Target]| targets.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        let empty = BTreeMap::new();
        assert_eq!(ids(&resolve_with(&empty, false).unwrap()), ["browser"]);
        let targets = resolve_with(&empty, true).unwrap();
        assert_eq!(ids(&targets), ["browser", "lrv"]);
        assert_eq!(targets[1].key, None);
        assert!(matches!(
            &targets[1].action,
            Action::Command { command, workspace: true, wait: true } if command == LRV_COMMAND
        ));
        assert!(
            !LRV_COMMAND.contains('\''),
            "breaks bash 3.2's parsing of ${{...}}"
        );

        // Configuring it offers it even when not found on PATH.
        let targets = configured("[targets.lrv]\nkey = 'v'\ndescription = 'Review'").unwrap();
        assert_eq!(ids(&targets), ["browser", "lrv"]);
        assert_eq!(targets[1].key, Some('v'));
        assert_eq!(targets[1].description, "Review");

        // A command overrides the built-in invocation.
        let targets = configured("[targets.lrv]\ncommand = 'lrv'\nwait = false").unwrap();
        assert!(matches!(
            &targets[1].action,
            Action::Command { command, workspace: true, wait: false } if command == "lrv"
        ));

        // `wait` can be tuned without replacing the command; `workspace` can't.
        let targets = configured("[targets.lrv]\nwait = false").unwrap();
        assert!(matches!(
            &targets[1].action,
            Action::Command { command, workspace: true, wait: false } if command == LRV_COMMAND
        ));
        assert!(configured("[targets.lrv]\nworkspace = true").is_err());
        assert!(configured("[targets.lrv]\nworkspace = false\nwait = false").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn lrv_command_needs_the_series() {
        let out = crate::command::command_line(LRV_COMMAND)
            .env_remove("RQ_SERIES")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("could not determine the stack range")
        );

        let echo = LRV_COMMAND.replace("else lrv", "else echo lrv");
        for (series, line) in [
            ("abc..def", r#"lrv --series "abc..def""#),
            (
                r#"trunk()..(@-:: & bookmarks(glob:"review-queue/phab/D1/*"))"#,
                r#"lrv --series "trunk()..(@-:: & bookmarks(glob:\"review-queue/phab/D1/*\"))""#,
            ),
        ] {
            let out = crate::command::command_line(&echo)
                .env("RQ_SERIES", series)
                .output()
                .unwrap();
            assert!(out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), line);
        }
    }

    #[test]
    fn invalid_targets() {
        for text in [
            "[targets.browser]\nkey = 'j'",
            "[targets.browser]\nkey = 'ab'",
            "[targets.custom]\nkey = 'v'",
            "[targets.browser]\ncommand = 'echo'",
            "[targets.workspace]\nworkspace = true",
            "[targets.x]\ncommand = 'x'\nkey = 'o'",
            "[targets.browser]\nwait = true",
            "[targets.browser]\nkey = '\\n'",
        ] {
            assert!(configured(text).is_err(), "{text}");
        }
    }
}
