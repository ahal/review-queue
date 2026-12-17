use std::io::{IsTerminal, Write};
use std::path::Path;

use anyhow::{Result, bail};
use clap::Parser;
use comfy_table::{Table, presets::UTF8_FULL_CONDENSED};

use review_queue::cli::{Cli, Command, RepoCommand, Shell};
use review_queue::config::{self, Config};
use review_queue::paths::Paths;
use review_queue::repo::{NeedsClone, OnMissing, RepoKind, RepoStore};
use review_queue::source::ReviewSource;
use review_queue::source::github::GithubSource;
use review_queue::source::identity::IdentityCache;
use review_queue::source::moz_phab::MozPhabSource;
use review_queue::state::{ReviewEntry, ReviewKey, State};
use review_queue::sync::{self, SyncReport};
use review_queue::tui;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(&cli);

    let paths = Paths::discover()?;
    let config_path = cli.config.clone().unwrap_or_else(|| paths.config_file());
    let config = Config::load(&config_path)?;
    let paths = paths.with_overrides(config.data_dir.clone());

    match cli.command.unwrap_or(Command::Show {
        json: false,
        all: false,
        plain: false,
    }) {
        Command::Show { json, all, plain } => {
            list(&paths, &config, &config_path, json, all, plain).await
        }
        Command::Path { id } => path(&paths, &id),
        Command::Fetch { id } => fetch_cmd(&paths, &config, &config_path, &id).await,
        Command::Sync { source, dry_run } => {
            sync_cmd(&paths, &config, source.as_deref(), dry_run).await
        }
        Command::Repo { command } => match command {
            RepoCommand::List => repo_list_cmd(&paths, &config),
            RepoCommand::Rm { url } => repo_rm_cmd(&paths, &config, &url),
        },
        Command::ShellInit { shell } => {
            println!("{}", shell_init_script(shell));
            Ok(())
        }
    }
}

/// Log to stderr, filtered by `RUST_LOG`. Without it, `rq sync` shows its progress at info
/// level; everything else only shows errors, since `rq show`'s TUI runs sync in-process and
/// stray log lines would draw over it.
fn init_logging(cli: &Cli) {
    let default = match cli.command {
        Some(Command::Sync { .. }) => "review_queue=info",
        _ => "error",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .without_time()
        .with_target(false)
        .init();
}

/// Build a `ReviewSource` for each configured source.
async fn build_sources(config: &Config, paths: &Paths) -> Result<Vec<Box<dyn ReviewSource>>> {
    let mut sources: Vec<Box<dyn ReviewSource>> = Vec::new();
    let identity = IdentityCache::new(paths.identity_cache_file());
    if let Some(cfg) = &config.source.github {
        sources.push(Box::new(
            GithubSource::new(cfg.clone(), identity.clone()).await?,
        ));
    }
    if let Some(cfg) = &config.source.moz_phab {
        sources.push(Box::new(
            MozPhabSource::new(
                cfg.clone(),
                Some(paths.phab_diffstat_cache_file()),
                identity,
            )
            .await?,
        ));
    }
    Ok(sources)
}

async fn sync_cmd(
    paths: &Paths,
    config: &Config,
    only_source: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let mut lock = paths.open_sync_lock()?;
    let _guard = lock.try_write().map_err(|_| {
        anyhow::anyhow!(
            "another `rq sync` is already running (lock: {})",
            paths.sync_lock_file().display()
        )
    })?;

    let sources = build_sources(config, paths).await?;
    if sources.is_empty() {
        bail!("no usable sources configured (see `config.toml`)");
    }
    if let Some(name) = only_source
        && !sources.iter().any(|s| s.name() == name)
    {
        let known: Vec<&str> = sources.iter().map(|s| s.name()).collect();
        bail!(
            "no such source `{name}` (known sources: {})",
            known.join(", ")
        );
    }
    let mut report = sync::sync(&sources, paths, only_source, dry_run).await?;
    sync::auto_workspace(&sources, paths, config, &mut report, dry_run).await?;
    print_sync_report(&report, dry_run);
    Ok(())
}

async fn fetch_cmd(paths: &Paths, config: &Config, config_path: &Path, id: &str) -> Result<()> {
    let key = resolve_key(paths, id)?;
    let sources = build_sources(config, paths).await?;
    let mut on_missing = if config.auto_clone {
        OnMissing::Clone
    } else {
        OnMissing::Ask
    };
    loop {
        match sync::fetch_local(&sources, paths, config, &key, on_missing).await {
            Ok(ws_path) => {
                if let Some(note) = State::load(&paths.state_file())
                    .ok()
                    .and_then(|st| sync::partial_note(&st, &key))
                {
                    eprintln!("warning: {note}");
                }
                println!("{}", ws_path.display());
                return Ok(());
            }
            Err(e) => {
                let Some(needs_clone) = e.downcast_ref::<NeedsClone>() else {
                    return Err(e);
                };
                on_missing = match prompt_clone_cli(&needs_clone.url, &needs_clone.dest)? {
                    CloneAnswer::Yes => OnMissing::Clone,
                    CloneAnswer::Always => {
                        config::set_auto_clone(config_path)?;
                        OnMissing::Clone
                    }
                    CloneAnswer::No => bail!("not cloning `{}`", needs_clone.url),
                };
            }
        }
    }
}

enum CloneAnswer {
    Yes,
    Always,
    No,
}

/// Ask whether to clone a review's repo into the data dir, since no local checkout was found.
fn prompt_clone_cli(url: &str, dest: &Path) -> Result<CloneAnswer> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "no local checkout of `{url}` found, and stdin isn't a terminal to ask; \
             set `auto_clone = true` in config.toml, or run this interactively"
        );
    }
    print!(
        "No local checkout of `{url}` found. Clone into {}? [Y/n/always] ",
        dest.display()
    );
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(match line.trim().to_lowercase().as_str() {
        "" | "y" | "yes" => CloneAnswer::Yes,
        "always" | "a" => CloneAnswer::Always,
        _ => CloneAnswer::No,
    })
}

/// Resolve a review id/prefix (see `State::find_by_prefix`) to its key, without holding onto the
/// borrowed `State`.
fn resolve_key(paths: &Paths, id: &str) -> Result<ReviewKey> {
    let state = State::load(&paths.state_file())?;
    match state.find_by_prefix(id).as_slice() {
        [] => bail!("no tracked review matches `{id}`"),
        [entry] => Ok(entry.key.clone()),
        many => {
            let keys: Vec<_> = many.iter().map(|e| e.key.slug()).collect();
            bail!("`{id}` matches multiple reviews: {}", keys.join(", "))
        }
    }
}

fn repo_list_cmd(paths: &Paths, config: &Config) -> Result<()> {
    let mut store = RepoStore::load(paths, config)?;
    store.rescan_if_needed()?;
    let state = State::load(&paths.state_file())?;
    let repos = store.list(&state);

    if repos.is_empty() {
        println!(
            "No canonical repos yet. Set `workdir` in config.toml, or run `rq fetch`/`rq sync`."
        );
        return Ok(());
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_header(vec!["URL", "KIND", "PATH", "WORKSPACES"]);
    for r in repos {
        table.add_row(vec![
            r.url,
            match r.kind {
                RepoKind::Discovered => "discovered".to_string(),
                RepoKind::ToolManaged => "tool-managed".to_string(),
            },
            r.path.display().to_string(),
            r.workspace_count.to_string(),
        ]);
    }
    println!("{table}");
    Ok(())
}

fn repo_rm_cmd(paths: &Paths, config: &Config, url: &str) -> Result<()> {
    let mut store = RepoStore::load(paths, config)?;
    let state = State::load(&paths.state_file())?;
    store.remove(url, &state)?;
    store.save()?;
    println!("Removed tool-managed clone for {url}");
    Ok(())
}

fn shell_init_script(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash | Shell::Zsh => {
            r#"# Requires `jq` and `fzf`. Add to your shell rc:
#   eval "$(rq shell-init bash)"   # or: rq shell-init zsh
rqcd() {
  local line
  line=$(rq show --json | jq -r '.[] | [(.key.source + "/" + .key.id), .title] | @tsv' | fzf --delimiter='\t' --with-nth=2 | cut -f1)
  [ -n "$line" ] && cd "$(rq path "$line")"
}"#
        }
        Shell::Fish => {
            r#"# Requires `jq` and `fzf`. Add to your fish config:
#   rq shell-init fish | source
function rqcd
    set -l line (rq show --json | jq -r '.[] | [(.key.source + "/" + .key.id), .title] | @tsv' | fzf --delimiter='\t' --with-nth=2 | cut -f1)
    if test -n "$line"
        cd (rq path $line)
    end
end"#
        }
    }
}

fn print_sync_report(report: &SyncReport, dry_run: bool) {
    let verb = if dry_run { "would add" } else { "added" };
    for key in &report.added {
        println!("{verb} {key}");
    }
    let verb = if dry_run { "would fetch" } else { "fetched" };
    for key in &report.fetched {
        println!("{verb} {key}");
    }
    let verb = if dry_run { "would update" } else { "updated" };
    for key in &report.updated {
        println!("{verb} {key}");
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    for key in &report.removed {
        println!("{verb} {key}");
    }
    for (key, reason) in &report.flagged {
        println!("flagged {key}: {reason}");
    }
    let verb = if dry_run { "would prune" } else { "pruned" };
    for leftover in &report.pruned {
        println!("{verb} leftover {leftover}");
    }
    for (leftover, reason) in &report.prune_flagged {
        eprintln!("warning: leftover {leftover}: {reason}");
    }
    for (key, err) in &report.errors {
        eprintln!("error syncing {key}: {err}");
    }
    for (source, err) in &report.source_errors {
        eprintln!("error syncing source `{source}`: {err}");
    }
    if report.added.is_empty()
        && report.fetched.is_empty()
        && report.updated.is_empty()
        && report.removed.is_empty()
        && report.flagged.is_empty()
        && report.pruned.is_empty()
        && report.prune_flagged.is_empty()
        && report.errors.is_empty()
        && report.source_errors.is_empty()
    {
        println!("Nothing to do.");
    }
    if !report.errors.is_empty() || !report.source_errors.is_empty() {
        std::process::exit(1);
    }
}

async fn list(
    paths: &Paths,
    config: &Config,
    config_path: &Path,
    json: bool,
    all: bool,
    plain: bool,
) -> Result<()> {
    if json {
        let state = State::load(&paths.state_file())?;
        let entries: Vec<&ReviewEntry> = state.iter().filter(|e| all || e.in_queue).collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    if !plain && std::io::stdout().is_terminal() {
        let sources = build_sources(config, paths).await?;
        return tui::run(
            paths.clone(),
            config.clone(),
            config_path.to_path_buf(),
            sources,
            all,
        );
    }

    let state = State::load(&paths.state_file())?;
    let entries = tui::list_order(
        state
            .iter()
            .filter(|e| all || e.in_queue)
            .cloned()
            .collect(),
        config.sort,
    );
    if entries.is_empty() {
        println!("No reviews tracked yet. Run `rq sync` first.");
        return Ok(());
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_header(vec![
        "KEY", "TITLE", "REVIEWER", "AUTHOR", "MODIFIED", "STATUS", "PATH",
    ]);
    let now = chrono::Utc::now();
    for e in &entries {
        let (status, path) = match state.workspace_of(e) {
            Some(ws) => (
                format!("{:?}", ws.status),
                ws.workspace_path.display().to_string(),
            ),
            None => ("not fetched".to_string(), "-".to_string()),
        };
        let mut row = vec![
            e.key.slug(),
            tui::title_without_reviewers(&e.title),
            tui::reviewer_label(e).unwrap_or_default(),
        ];
        row.extend([
            e.author.clone(),
            e.modified
                .map_or_else(|| "-".to_string(), |t| tui::format_age(t, now)),
            status,
            path,
        ]);
        table.add_row(row);
    }
    println!("{table}");
    Ok(())
}

fn path(paths: &Paths, id: &str) -> Result<()> {
    let state = State::load(&paths.state_file())?;
    let matches = state.find_by_prefix(id);
    match matches.as_slice() {
        [] => bail!("no tracked review matches `{id}`"),
        [entry] => match state.workspace_of(entry) {
            Some(ws) => {
                println!("{}", ws.workspace_path.display());
                Ok(())
            }
            None => bail!(
                "`{id}` has no local workspace yet; run `rq fetch {id}` (or press `o` in `rq show`)"
            ),
        },
        many => {
            let keys: Vec<_> = many.iter().map(|e| e.key.slug()).collect();
            bail!("`{id}` matches multiple reviews: {}", keys.join(", "))
        }
    }
}
