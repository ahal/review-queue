//! `rq show`'s interactive TUI: a `cursive` (crossterm backend) `SelectView` of tracked reviews.
//! Up/down and `j`/`k` move the cursor between *reviews*, skipping over an expanded review's
//! diffstat lines rather than stepping into them (see `move_selection`) - arrow keys are
//! intercepted via an `OnEventView` since `SelectView`'s own built-in handling would otherwise
//! land on those lines like any other row. Left/right (and `h`/`l`) expand/collapse the selected
//! review's diffstat (fetched by `rq sync` and read straight out of `state.json` - no network
//! calls here). Enter opens a picker of named targets; `o` opens the browser. rq never starts an
//! interactive shell itself (EDR flags that as a reverse shell), so opening a workspace is a
//! configured target such as a tmux popup. In the picker, arrows or `j`/`k` navigate, Enter or `l`
//! runs the selection, and Esc closes it; other characters are ignored. Configured targets run
//! commands, optionally fetching first
//! and suspending the TUI until they exit. On return, `recheck_dispatched` asks the sources in the
//! background whether the review and the rest of its stack still need you, and drops those that
//! don't from the list. See `run_event_loop` for why suspension tears down
//! and recreates the backend. `rq sync` creates workspaces for queued reviews only with
//! `auto_workspace` enabled.
//! `d` deletes the selected workspace after confirmation, or cancels an in-flight fetch.
//! Fetching runs on a background thread with a row spinner; choosing a target is the
//! confirmation to create its workspace. The underlying `git`/`jj` calls cannot
//! be interrupted, so cancellation detaches from the operation and turns the spinner red.
//! `finish_fetch` removes newly created workspaces after cancellation. `f` fetches or refreshes
//! in the background without running a target. `r` runs a full `rq sync` in the background
//! (under `sync.lock`), then reloads the list from `state.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use cursive::Cursive;
use cursive::event::{Event, EventResult, Key};
use cursive::theme::{BaseColor, Color, Effect, Theme};
use cursive::traits::*;
use cursive::utils::markup::StyledString;
use cursive::views::{Dialog, LinearLayout, OnEventView, SelectView, TextView};

use crate::config::{self, Config, SortOrder};
use crate::paths::Paths;
use crate::repo::{NeedsClone, OnMissing};
use crate::source::{ReviewKind, ReviewSource};
use crate::stacks;
use crate::state::{ReviewEntry, ReviewKey, State};
use crate::sync;
use crate::target::{self, Action, Target};
use crate::vcs;

/// Frames for the spinner shown while a review is fetched on a background thread.
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const HELP: &str = "[?] Help";

const HELP_NAVIGATION: &str = "↑/↓ or j/k    move
←/→ or h/l    expand/collapse
enter         choose target…
f             fetch
d             delete workspace
r             sync & reload
s             sort by id/modified
q / esc       quit
?             show this help";

struct Ctx {
    paths: Paths,
    config: Config,
    config_path: PathBuf,
    sources: Arc<Vec<Box<dyn ReviewSource>>>,
    handle: tokio::runtime::Handle,
    all: bool,
    sort: SortOrder,
    /// Spinner frame of the background `rq sync` started by `r`, while one is running.
    syncing: Option<usize>,
    /// Reviews currently expanded to show their diffstat - any number at once, independently.
    expanded: BTreeSet<ReviewKey>,
    /// Waiting target command queued by `launch`, drained by `run_event_loop`,
    /// which is the only place allowed to suspend the terminal.
    pending_run: Option<PendingRun>,
    /// Resolved built-in and configured targets, indexed by the picker and global shortcuts.
    targets: Arc<Vec<Target>>,
    /// Reviews `begin_fetch` currently has a background fetch running for - guards against
    /// starting two `fetch_local` calls against the same workspace path.
    fetching: BTreeMap<ReviewKey, Fetch>,
}

/// A background fetch `begin_fetch` has running for a review, shown as a spinner in that review's
/// row until it finishes.
struct Fetch {
    /// Flipped by `cancel_fetch`. The underlying `fetch_local` can't be interrupted, so this only
    /// tells `finish_fetch` to clean up instead of opening the workspace.
    cancelled: Arc<AtomicBool>,
    frame: usize,
    /// Stack whose workspace lock the worker is waiting for.
    waiting: Option<String>,
    /// A workspace deletion (`begin_delete`) rather than a fetch - shares the spinner but can't
    /// be cancelled.
    deleting: bool,
}

/// What `row_label` needs to draw a fetch's spinner in place of the workspace icon.
#[derive(Debug, Clone, Copy)]
struct Spin {
    frame: usize,
    cancelling: bool,
}

type Spinners = BTreeMap<ReviewKey, Spin>;

/// A row in the `reviews` `SelectView`: either a review itself, or one of the diffstat lines
/// shown underneath it while expanded. Both carry the owning review's key so opening/collapsing
/// act on the right review regardless of which line the cursor happens to sit on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Entry(ReviewKey),
    Detail(ReviewKey),
}

impl Row {
    fn key(&self) -> &ReviewKey {
        match self {
            Row::Entry(k) | Row::Detail(k) => k,
        }
    }
}

/// Run the TUI until the user quits. Blocks the current thread; call from within a Tokio runtime
/// (needed for the open-locally hotkey, which drives `sync::fetch_local` to completion
/// synchronously).
pub fn run(
    paths: Paths,
    config: Config,
    config_path: PathBuf,
    sources: Vec<Box<dyn ReviewSource>>,
    all: bool,
) -> Result<()> {
    let targets = Arc::new(target::resolve(&config.targets)?);
    let sort = config.sort;
    let (entries, unapplied) = load_rows(&paths, all, sort)?;
    if entries.is_empty() {
        println!("No reviews tracked yet. Run `rq sync` first.");
        return Ok(());
    }
    let (key_w, author_w) = column_widths(&entries);

    let mut siv = Cursive::new();
    // Inherit the terminal's own colors. The palette's `Highlight` styles already use reverse video,
    // so the selected row stays visible without hardcoding any colors.
    siv.set_theme(Theme::terminal_default());
    siv.set_user_data(Ctx {
        paths,
        config,
        config_path,
        sources: Arc::new(sources),
        handle: tokio::runtime::Handle::current(),
        all,
        sort,
        syncing: None,
        expanded: BTreeSet::new(),
        pending_run: None,
        targets: targets.clone(),
        fetching: BTreeMap::new(),
    });

    let mut select = SelectView::<Row>::new();
    for (label, row) in build_rows(
        &entries,
        key_w,
        author_w,
        &BTreeSet::new(),
        terminal_width(),
        &Spinners::new(),
        &unapplied,
    ) {
        select.add_item(label, row);
    }
    select.set_on_submit(|s, row: &Row| show_targets(s, row.key().clone()));

    // `OnEventView` intercepts the arrow keys before `SelectView`'s own built-in handling sees
    // them, so they go through `move_selection`/`set_expanded` too instead of stopping on a
    // diffstat line or falling through to `SelectView`'s own (unwanted) left/right handling.
    // `j`/`k`/`h`/`l` must be bound here rather than as global callbacks: those run outside the
    // view tree, so the enclosing `ScrollView` never scrolls to keep the selection visible.
    let select = OnEventView::new(select.with_name("reviews"))
        .on_event(Key::Down, |s| move_selection(s, true))
        .on_event('j', |s| move_selection(s, true))
        .on_event(Key::Up, |s| move_selection(s, false))
        .on_event('k', |s| move_selection(s, false))
        .on_event(Key::Right, |s| set_expanded(s, true))
        .on_event('l', |s| set_expanded(s, true))
        .on_event(Key::Left, |s| set_expanded(s, false))
        .on_event('h', |s| set_expanded(s, false));

    let layout = LinearLayout::vertical()
        .child(select.scrollable().full_height())
        .child(TextView::new("").with_name("status"))
        .child(TextView::new(StyledString::styled(HELP, Effect::Dim)));
    siv.add_fullscreen_layer(layout);

    siv.add_global_callback('q', |s| s.quit());
    siv.add_global_callback('?', show_help);
    siv.add_global_callback(Key::Esc, |s| s.quit());
    for (idx, target) in targets.iter().enumerate() {
        if let Some(key) = target.key {
            siv.add_global_callback(key, move |s| run_target_selected(s, idx));
        }
    }
    siv.add_global_callback('d', delete_workspace_selected);
    siv.add_global_callback('f', fetch_selected);
    siv.add_global_callback('r', sync_and_reload);
    siv.add_global_callback('s', toggle_sort);
    // Rows are pre-rendered strings padded/truncated to `terminal_width()`, so a resize would
    // otherwise just re-lay-out the stale labels. A pre-event callback rather than a global one:
    // cursive's own `WindowResize` pre-callback (which clears the screen) consumes the event, so
    // a post-event callback would never fire. All matching pre-callbacks run.
    siv.set_on_pre_event(Event::WindowResize, reload);

    run_event_loop(siv)
}

/// Drives the event loop by hand instead of the usual `siv.run()`, so an open-locally request can
/// tear the whole backend down before dropping the user into a subshell, then build a fresh one
/// on return. `Cursive`'s screen diffing has no way to know the subshell scribbled all over the
/// terminal, so patching the existing backend back to raw/alternate-screen mode leaves stale
/// content behind wherever the next frame doesn't happen to differ from the last one drawn before
/// suspending. Recreating the backend (and with it, a `CursiveRunner` with a blank diff buffer)
/// sidesteps that entirely - the next `refresh()` is indistinguishable from a fresh start, so it
/// draws every cell instead of only the ones it thinks changed.
fn run_event_loop(mut siv: Cursive) -> Result<()> {
    enum Outcome {
        Quit,
        RunTarget(Box<PendingRun>),
    }

    loop {
        let backend = cursive::backends::crossterm::Backend::init()?;
        let outcome = {
            let mut runner = siv.runner(backend);
            runner.refresh();
            loop {
                runner.step();
                if let Some(run) = runner
                    .user_data::<Ctx>()
                    .and_then(|ctx| ctx.pending_run.take())
                {
                    break Outcome::RunTarget(Box::new(run));
                }
                if !runner.is_running() {
                    break Outcome::Quit;
                }
            }
            // `runner` drops here, tearing the backend fully down (leaves the alternate screen,
            // disables raw mode, shows the cursor) before we touch the terminal for anything else.
        };

        match outcome {
            Outcome::Quit => return Ok(()),
            Outcome::RunTarget(run) => {
                let (label, mut cmd) = build_command(&run);
                let result = cmd.status();
                let key = &run.key;
                let path = &run.cwd;
                let msg = match result {
                    Ok(status) if status.success() => {
                        with_note(format!("back from {key} ({})", path.display()), &run.note)
                    }
                    Ok(status) => format!("`{label}` exited with {status} in {}", path.display()),
                    Err(e) => {
                        set_status(
                            &mut siv,
                            format!("failed to launch `{label}` in {}: {e}", path.display()),
                        );
                        continue;
                    }
                };
                set_status(&mut siv, msg.clone());
                recheck_dispatched(&mut siv, run.dispatched, msg);
            }
        }
    }
}

/// A target command and review context waiting for the terminal to suspend.
struct PendingRun {
    key: ReviewKey,
    cwd: PathBuf,
    workspace: Option<PathBuf>,
    url: String,
    command: String,
    /// The workspace's whole-stack revision range, exported as `RQ_SERIES`.
    series: Option<String>,
    /// Appended to the status line, e.g. that the stack only partially applied.
    note: Option<String>,
    /// Queued reviews the command was opened for, rechecked once it returns.
    dispatched: Vec<ReviewKey>,
}

fn with_note(msg: String, note: &Option<String>) -> String {
    match note {
        Some(note) => format!("{msg} - {note}"),
        None => msg,
    }
}

/// Builds a target command with the review's environment.
fn build_command(run: &PendingRun) -> (String, std::process::Command) {
    let mut cmd = crate::command::command_line(&run.command);
    cmd.current_dir(&run.cwd)
        .env("RQ_REVIEW", run.key.slug())
        .env("RQ_SOURCE", &run.key.source)
        .env("RQ_ID", &run.key.id)
        .env("RQ_URL", &run.url);
    if let Some(path) = &run.workspace {
        cmd.env("RQ_WORKSPACE", path);
    } else {
        cmd.env_remove("RQ_WORKSPACE");
    }
    if let Some(series) = &run.series {
        cmd.env("RQ_SERIES", series);
    } else {
        cmd.env_remove("RQ_SERIES");
    }
    (run.command.clone(), cmd)
}

/// Queues a target for terminal suspension, or starts it detached and reaps it in a thread.
fn launch(s: &mut Cursive, key: ReviewKey, workspace: Option<PathBuf>, idx: usize) {
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    let state = State::load(&ctx.paths.state_file()).ok();
    let url = state
        .as_ref()
        .and_then(|st| st.get(&key).map(|e| e.url.clone()));
    let note = state.as_ref().and_then(|st| sync::partial_note(st, &key));
    let dispatched = state
        .as_ref()
        .map(|st| sync::dispatched_reviews(st, &key))
        .unwrap_or_default();
    let series = workspace
        .is_some()
        .then(|| state.as_ref().and_then(|st| workspace_series(st, &key)))
        .flatten();
    let Some(url) = url else {
        set_status(s, format!("`{key}` is no longer tracked"));
        return;
    };
    let (command, wait) = match &ctx.targets[idx].action {
        Action::Command { command, wait, .. } => (command.clone(), *wait),
        Action::Browser => return,
    };
    let cwd = match workspace
        .clone()
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
    {
        Ok(cwd) => cwd,
        Err(e) => {
            set_status(s, format!("failed to get current directory: {e}"));
            return;
        }
    };
    let run = PendingRun {
        key: key.clone(),
        cwd,
        workspace,
        url,
        command,
        series,
        note,
        dispatched,
    };
    if wait {
        ctx.pending_run = Some(run);
        return;
    }
    let (label, mut cmd) = build_command(&run);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::command::detach(&mut cmd);
    match cmd.spawn() {
        Ok(mut child) => {
            set_status(
                s,
                with_note(format!("opened {key} ({})", run.cwd.display()), &run.note),
            );
            // Reap the child so it doesn't linger as a zombie, and surface a failure.
            let sink = s.cb_sink().clone();
            std::thread::spawn(move || {
                if let Ok(status) = child.wait()
                    && !status.success()
                {
                    let _ = sink.send(Box::new(move |s| {
                        set_status(s, format!("`{label}` exited with {status} for {key}"))
                    }));
                }
            });
        }
        Err(e) => set_status(
            s,
            format!("failed to launch `{label}` in {}: {e}", run.cwd.display()),
        ),
    }
}

/// After a waiting target returns, checks in the background whether the reviews it was opened
/// for are still waiting on you, and drops the ones that aren't (say, approved from the target)
/// from the list rather than leaving them until the next sync. `msg` is the status the return set,
/// extended with what changed.
fn recheck_dispatched(s: &mut Cursive, keys: Vec<ReviewKey>, msg: String) {
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    if keys.is_empty() {
        return;
    }
    let sources = ctx.sources.clone();
    let paths = ctx.paths.clone();
    let handle = ctx.handle.clone();
    let sink = s.cb_sink().clone();
    std::thread::spawn(move || {
        let result = handle.block_on(sync::drop_unrequested(&sources, &paths, &keys));
        let _ = sink.send(Box::new(move |s| finish_recheck(s, result, msg)));
    });
}

fn finish_recheck(s: &mut Cursive, result: Result<(Vec<ReviewKey>, Vec<String>)>, msg: String) {
    let mut parts = vec![msg];
    match result {
        Ok((dropped, errors)) => {
            if !dropped.is_empty() {
                let ids: Vec<_> = dropped.iter().map(ToString::to_string).collect();
                parts.push(format!("no longer requested: {}", ids.join(", ")));
                reload(s);
            }
            if let Some(first) = errors.first() {
                parts.push(format!("recheck failed for {first}"));
            }
        }
        Err(e) => parts.push(format!("recheck failed: {e:#}")),
    }
    if parts.len() > 1 {
        set_status(s, parts.join(" - "));
    }
}

/// `RQ_SERIES` for `key`'s workspace. A failure only costs targets that use it, so it's logged
/// rather than blocking the launch.
fn workspace_series(state: &State, key: &ReviewKey) -> Option<String> {
    let id = state.get(key)?.stack_id.as_deref()?;
    let ws = state.workspace(id)?;
    vcs::series(ws.vcs, &ws.repo_path, id, &ws.head_id)
        .inspect_err(|e| tracing::warn!("computing the stack range for {key}: {e:#}"))
        .ok()
}

/// The reviews to list, plus those missing from a partially applied workspace.
fn load_rows(
    paths: &Paths,
    all: bool,
    sort: SortOrder,
) -> Result<(Vec<ReviewEntry>, BTreeSet<ReviewKey>)> {
    let state = State::load(&paths.state_file())?;
    let unapplied = state
        .workspaces()
        .flat_map(|(_, ws)| ws.unapplied.iter().cloned())
        .collect();
    let entries = list_order(
        state
            .iter()
            .filter(|e| all || e.in_queue)
            .cloned()
            .collect(),
        sort,
    );
    Ok((entries, unapplied))
}

/// `entries` (in key order, as `State` yields them) in the order `rq show` lists them.
pub fn list_order(mut entries: Vec<ReviewEntry>, sort: SortOrder) -> Vec<ReviewEntry> {
    if sort == SortOrder::Modified {
        // Stable, so ties (and the `None`s at the end) keep their key order. Sorting before
        // `order_by_stack` puts each stack where its oldest member landed.
        entries.sort_by(|a, b| match (a.modified, b.modified) {
            (Some(a), Some(b)) => a.cmp(&b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        });
    }
    order_by_stack(entries)
}

fn toggle_sort(s: &mut Cursive) {
    let Some(sort) = s.user_data::<Ctx>().map(|ctx| {
        ctx.sort = ctx.sort.toggled();
        ctx.sort
    }) else {
        return;
    };
    reload(s);
    set_status(s, format!("sorted by {}", sort.name()));
}

/// Reorders `entries` so every stack's reviews sit together, bottom-most first. A stack shows up
/// where its first member did, so unstacked reviews keep their relative order.
fn order_by_stack(entries: Vec<ReviewEntry>) -> Vec<ReviewEntry> {
    let stacks = stacks::group(entries.iter());
    let mut by_key: BTreeMap<ReviewKey, ReviewEntry> =
        entries.iter().map(|e| (e.key.clone(), e.clone())).collect();
    let mut emitted: BTreeSet<ReviewKey> = BTreeSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for e in &entries {
        if emitted.contains(&e.key) {
            continue;
        }
        let members = stacks::stack_containing(&stacks, &e.key)
            .map(|s| s.members.clone())
            .unwrap_or_else(|| vec![e.key.clone()]);
        for key in members {
            if emitted.insert(key.clone())
                && let Some(entry) = by_key.remove(&key)
            {
                out.push(entry);
            }
        }
    }
    out
}

fn column_widths(entries: &[ReviewEntry]) -> (usize, usize) {
    let key_w = entries
        .iter()
        .map(|e| e.key.slug().len())
        .max()
        .unwrap_or(3)
        .max(3);
    let author_w = entries
        .iter()
        .map(|e| e.author.chars().count())
        .max()
        .unwrap_or(6)
        .clamp(6, 20);
    (key_w, author_w)
}

fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        format!("{s:<width$}")
    } else {
        let head: String = s.chars().take(width.saturating_sub(1)).collect();
        format!("{head}\u{2026}")
    }
}

/// Width of the last-modified column (`59m`, `23h`, `11mo`, ...).
const AGE_W: usize = 4;

/// How long ago `then` was, as a compact age: `now`, `5m`, `3h`, `2d`, `6w`, `4mo`, `2y`.
pub fn format_age(
    then: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let secs = (now - then).num_seconds().max(0);
    let (mins, hours, days) = (secs / 60, secs / 3600, secs / 86400);
    if mins < 1 {
        "now".to_string()
    } else if hours < 1 {
        format!("{mins}m")
    } else if days < 1 {
        format!("{hours}h")
    } else if days < 14 {
        format!("{days}d")
    } else if days < 60 {
        format!("{}w", days / 7)
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

/// Columns a connector takes after the id: a space and the glyph.
const LINK_W: usize = 2;

/// Where a review sits in its stack, drawn as a connector in the gutter so the stack's members
/// read as one linked chain even though the rows are flat. Members are bottom-most first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Bottom,
    Middle,
    Top,
}

impl Link {
    fn glyph(self) -> &'static str {
        match self {
            Link::Bottom => "\u{2510}",
            Link::Middle => "\u{2524}",
            Link::Top => "\u{2518}",
        }
    }
}

fn ansi(c: BaseColor) -> Color {
    Color::Dark(c)
}

#[allow(clippy::too_many_arguments)]
fn row_label(
    e: &ReviewEntry,
    key_w: usize,
    author_w: usize,
    title_w: Option<usize>,
    expanded: bool,
    link: Option<Link>,
    spin: Option<Spin>,
    unapplied: bool,
) -> StyledString {
    let marker = if expanded { '\u{25be}' } else { '\u{25b8}' };

    let mut out = StyledString::new();
    out.append_styled(format!("{marker} "), Effect::Dim);
    if let Some(spin) = spin {
        let color = if spin.cancelling {
            BaseColor::Red
        } else {
            BaseColor::Yellow
        };
        out.append_styled(
            SPINNER_FRAMES[spin.frame % SPINNER_FRAMES.len()],
            ansi(color),
        );
    } else if unapplied {
        // In a workspace whose stack only applied partway, but this review's patch didn't.
        out.append_styled("\u{2717}", ansi(BaseColor::Red));
    } else if e.stack_id.is_some() {
        out.append_styled("\u{2913}", ansi(BaseColor::Cyan));
    } else {
        out.append_plain(" ");
    }
    out.append_plain(" ");
    let slug = e.key.slug();
    out.append_styled(&slug, ansi(BaseColor::Cyan));
    // The connector hangs off the id; the padding keeps authors aligned across stacked and
    // unstacked rows.
    let mut pad = key_w.saturating_sub(slug.chars().count()) + LINK_W;
    if let Some(link) = link {
        out.append_plain(" ");
        out.append_styled(link.glyph(), ansi(BaseColor::Magenta));
        pad -= LINK_W;
    }
    out.append_plain(" ".repeat(pad));
    out.append_plain("  ");
    out.append_plain(truncate(&e.author, author_w));
    out.append_plain("  ");
    let age = e
        .modified
        .map_or_else(|| "-".to_string(), |t| format_age(t, chrono::Utc::now()));
    out.append_styled(format!("{age:>AGE_W$}"), Effect::Dim);
    out.append_plain("  ");
    // `title_w` is where the reviewer column starts: every title is padded or cut to it so they
    // all end at the same place and the reviewers line up. The title's own `r=`/`r?` list is
    // dropped since the column replaces it; the expanded view still shows the title exactly.
    let title = title_without_reviewers(&e.title);
    match title_w {
        Some(title_w) => {
            out.append_plain(truncate(&title, title_w));
            if let Some(reviewer) = reviewer_label(e) {
                out.append_plain("  ");
                out.append_styled(reviewer, Effect::Dim);
            }
        }
        None => out.append_plain(title),
    }
    out
}

/// Columns a title keeps before the reviewer column however narrow the terminal is.
const MIN_TITLE_W: usize = 20;

/// Columns a row takes before its title.
fn title_offset(key_w: usize, author_w: usize) -> usize {
    // marker + space, icon + space, id + connector, two spaces, author, two spaces, age, two
    // spaces.
    2 + 2 + key_w + LINK_W + 2 + author_w + 2 + AGE_W + 2
}

/// Where the reviewer column starts, measured from the title: just past the longest title, or
/// earlier if that would push the widest reviewer off a `width`-column screen. `None` when no
/// review in `entries` has a reviewer to show.
fn reviewer_column(
    entries: &[ReviewEntry],
    key_w: usize,
    author_w: usize,
    width: usize,
) -> Option<usize> {
    let reviewer_w = entries
        .iter()
        .filter_map(|e| reviewer_label(e).map(|r| r.chars().count()))
        .max()?;
    let longest = entries
        .iter()
        .map(|e| title_without_reviewers(&e.title).chars().count())
        .max()
        .unwrap_or(0);
    let room = width.saturating_sub(title_offset(key_w, author_w) + 2 + reviewer_w);
    Some(longest.min(room).max(MIN_TITLE_W))
}

/// Why `e` is in my queue: the group it was requested through, in its source's own mention
/// syntax (`@org/team` on GitHub, `#project` on Phabricator, less any `-reviewers` suffix), or `@` and my own username for a
/// direct request. `None` for a direct request saved before rq recorded the username.
pub fn reviewer_label(e: &ReviewEntry) -> Option<String> {
    match &e.kind {
        // GitHub teams are mentioned as `@org/team`. Phabricator accepts `#build` for
        // `#build-reviewers`, so the suffix is dropped to save room.
        ReviewKind::Group(group) if e.key.source == crate::source::github::NAME => {
            Some(format!("@{group}"))
        }
        ReviewKind::Group(group) => Some(format!(
            "#{}",
            group.strip_suffix("-reviewers").unwrap_or(group)
        )),
        ReviewKind::Direct => e.reviewer.as_ref().map(|r| format!("@{r}")),
    }
}

/// `title` without its reviewer list (`r=alice,#group`, `r?bob`), with whitespace collapsed.
pub fn title_without_reviewers(title: &str) -> String {
    title
        .split_whitespace()
        .filter(|token| !token.starts_with("r=") && !token.starts_with("r?"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Colors a diffstat line: the `+`/`-` graph after a file's `|` becomes green/red, and in the
/// `N insertions(+), M deletions(-)` summary the matching segments get the same treatment.
fn style_detail(line: &str) -> StyledString {
    let mut out = StyledString::new();
    if let Some((name, graph)) = line.split_once('|') {
        out.append_plain(format!("{name}|"));
        if graph.contains("Bin ") {
            out.append_plain(graph);
            return out;
        }
        for c in graph.chars() {
            match c {
                '+' => out.append_styled(c.to_string(), ansi(BaseColor::Green)),
                '-' => out.append_styled(c.to_string(), ansi(BaseColor::Red)),
                _ => out.append_plain(c.to_string()),
            }
        }
    } else {
        for (i, part) in line.split(',').enumerate() {
            if i > 0 {
                out.append_plain(",");
            }
            if part.ends_with("(+)") {
                out.append_styled(part, ansi(BaseColor::Green));
            } else if part.ends_with("(-)") {
                out.append_styled(part, ansi(BaseColor::Red));
            } else {
                out.append_plain(part);
            }
        }
    }
    out
}

/// The diffstat lines shown under an expanded review - `rq sync` fetches this from the review's
/// source and stores it on the `ReviewEntry`, so this is a plain read with no network call.
fn detail_lines(e: &ReviewEntry) -> Vec<String> {
    match &e.diff_stat {
        None => vec!["      (no diffstat - run `rq sync`)".to_string()],
        Some(stat) if stat.trim().is_empty() => vec!["      (no changes)".to_string()],
        Some(stat) => stat.lines().map(|l| format!("      {l}")).collect(),
    }
}

/// Indent for the expanded lines under a review (matches the diffstat).
const DETAIL_INDENT: &str = "      ";

/// Width to wrap at when the terminal size can't be read.
const DEFAULT_WIDTH: usize = 100;

/// The terminal's current width. `SelectView` rows are single-line and can't wrap themselves, so
/// expanded text is wrapped up front to fit; a resize is picked up the next time rows are rebuilt.
fn terminal_width() -> usize {
    cursive::backends::crossterm::crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(DEFAULT_WIDTH)
}

/// Word-wraps `text` to `width` columns, keeping blank lines and each line's leading indent.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim_end();
        let indent = raw.len() - raw.trim_start().len();
        let mut line = " ".repeat(indent);
        let mut has_word = false;
        for word in raw.split_whitespace() {
            if has_word && line.chars().count() + 1 + word.chars().count() > width {
                lines.push(std::mem::replace(&mut line, " ".repeat(indent)));
                has_word = false;
            }
            if has_word {
                line.push(' ');
            }
            line.push_str(word);
            has_word = true;
        }
        lines.push(line);
    }
    lines
}

/// The full title, then the PR description / commit message, shown under an expanded review.
/// The title is repeated in full since the review's own row truncates it to the terminal width.
/// Wrapped to `width` and each block followed by a blank line.
fn description_lines(e: &ReviewEntry, width: usize) -> Vec<String> {
    let wrap = width.saturating_sub(DETAIL_INDENT.len() + 2).max(20);
    let mut lines = wrap_text(&e.title, wrap);
    lines.push(String::new());
    if let Some(desc) = e
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        lines.extend(wrap_text(desc, wrap));
        lines.push(String::new());
    }
    lines
        .into_iter()
        .map(|l| format!("{DETAIL_INDENT}{l}"))
        .collect()
}

fn build_rows(
    entries: &[ReviewEntry],
    key_w: usize,
    author_w: usize,
    expanded: &BTreeSet<ReviewKey>,
    width: usize,
    spinners: &Spinners,
    unapplied: &BTreeSet<ReviewKey>,
) -> Vec<(StyledString, Row)> {
    // Which multi-review stack (by index into `stacks`) each review belongs to. A lone review
    // isn't drawn as a stack.
    let stacks: Vec<_> = stacks::group(entries.iter())
        .into_iter()
        .filter(|s| s.members.len() > 1)
        .collect();
    let stack_of: BTreeMap<&ReviewKey, usize> = stacks
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.members.iter().map(move |k| (k, i)))
        .collect();

    let title_w = reviewer_column(entries, key_w, author_w, width);
    let mut rows = Vec::new();
    for e in entries {
        let stack = stack_of.get(&e.key).map(|&i| &stacks[i]);
        let link = stack.map(|st| {
            if st.members.first() == Some(&e.key) {
                Link::Bottom
            } else if st.members.last() == Some(&e.key) {
                Link::Top
            } else {
                Link::Middle
            }
        });
        let is_expanded = expanded.contains(&e.key);
        // A stack shares one workspace, so its spinner runs on every member.
        let spin = spinners.get(stack.map_or(&e.key, |st| &st.tip)).copied();
        rows.push((
            row_label(
                e,
                key_w,
                author_w,
                title_w,
                is_expanded,
                link,
                spin,
                unapplied.contains(&e.key),
            ),
            Row::Entry(e.key.clone()),
        ));
        if is_expanded {
            for line in description_lines(e, width) {
                rows.push((StyledString::plain(line), Row::Detail(e.key.clone())));
            }
            for line in detail_lines(e) {
                rows.push((style_detail(&line), Row::Detail(e.key.clone())));
            }
        }
    }
    rows
}

fn set_status(s: &mut Cursive, msg: impl Into<String>) {
    s.call_on_name("status", |v: &mut TextView| v.set_content(msg.into()));
}

/// Moves to the next/previous review, skipping over any diffstat detail lines in between so the
/// cursor only ever lands on a `Row::Entry` - backs both the arrow keys and `j`/`k`.
fn move_selection(s: &mut Cursive, down: bool) {
    s.call_on_name("reviews", |v: &mut SelectView<Row>| {
        loop {
            let before = v.selected_id();
            let _ = if down {
                v.select_down(1)
            } else {
                v.select_up(1)
            };
            if v.selected_id() == before {
                break; // hit the top/bottom of the list; nowhere left to go
            }
            if !matches!(v.selection().as_deref(), Some(Row::Detail(_))) {
                break;
            }
        }
    });
}

fn selected_row(s: &mut Cursive) -> Option<Row> {
    s.call_on_name("reviews", |v: &mut SelectView<Row>| v.selection())
        .flatten()
        .map(|row| (*row).clone())
}

fn selected_key(s: &mut Cursive) -> Option<ReviewKey> {
    selected_row(s).map(|row| row.key().clone())
}

/// `set_expanded(s, true/false)` backs left/right and the `l`/`h` vim-style bindings - directional
/// rather than a toggle, so repeating one is idempotent instead of flipping back and forth.
fn set_expanded(s: &mut Cursive, expand: bool) {
    let Some(row) = selected_row(s) else {
        return;
    };
    if let Some(ctx) = s.user_data::<Ctx>() {
        match row {
            Row::Entry(key) | Row::Detail(key) => {
                if expand {
                    ctx.expanded.insert(key);
                } else {
                    ctx.expanded.remove(&key);
                }
            }
        }
    }
    reload(s);
}

/// Lets `h`/`l` move between a dialog's buttons like Left/Right do. Without this the dialog
/// ignores them and they fall through to the global callbacks, moving the review list behind it.
/// `j`/`k` are swallowed for the same reason - a dialog has nothing to scroll.
fn vim_keys(dialog: Dialog) -> OnEventView<Dialog> {
    OnEventView::new(dialog)
        .on_pre_event_inner(Event::Char('h'), |d, _| {
            Some(d.on_event(Event::Key(Key::Left)))
        })
        .on_pre_event_inner(Event::Char('l'), |d, _| {
            Some(d.on_event(Event::Key(Key::Right)))
        })
        .on_pre_event_inner(Event::Char('j'), |_, _| Some(EventResult::consumed()))
        .on_pre_event_inner(Event::Char('k'), |_, _| Some(EventResult::consumed()))
}

fn show_help(s: &mut Cursive) {
    let text = help_text(&s.user_data::<Ctx>().unwrap().targets);
    let dialog = Dialog::text(text).title("Shortcuts").button("Close", |s| {
        s.pop_layer();
    });
    // Esc would otherwise fall through to the global quit callback.
    s.add_layer(
        vim_keys(dialog)
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            })
            .on_event('?', |s| {
                s.pop_layer();
            }),
    );
}

fn help_text(targets: &[Target]) -> String {
    let mut text = HELP_NAVIGATION.to_string();
    for target in targets {
        if let Some(key) = target.key {
            text.push_str(&format!("\n{key}             {}", target.description));
        }
    }
    text
}

fn show_targets(s: &mut Cursive, key: ReviewKey) {
    let targets = s.user_data::<Ctx>().unwrap().targets.clone();
    let mut select = SelectView::<usize>::new();
    for (idx, target) in targets.iter().enumerate() {
        select.add_item(target.description.clone(), idx);
    }
    let submit_key = key.clone();
    select.set_on_submit(move |s, idx| {
        s.pop_layer();
        run_target(s, submit_key.clone(), *idx);
    });
    let dialog = OnEventView::new(
        Dialog::around(select.with_name("targets").scrollable()).title(format!("Open {key}")),
    )
    // Consume all characters so target shortcuts and global callbacks stay on the review list.
    .on_pre_event_inner(
        |event: &Event| matches!(event, Event::Char(_)),
        |d, event| {
            Some(match event {
                Event::Char('j') => d.on_event(Event::Key(Key::Down)),
                Event::Char('k') => d.on_event(Event::Key(Key::Up)),
                Event::Char('l') => d.on_event(Event::Key(Key::Enter)),
                _ => EventResult::consumed(),
            })
        },
    )
    .on_event(Key::Esc, |s| {
        s.pop_layer();
    });
    s.add_layer(dialog);
}

fn run_target_selected(s: &mut Cursive, idx: usize) {
    if let Some(key) = selected_key(s) {
        run_target(s, key, idx);
    }
}

fn open_in_browser(s: &mut Cursive, key: &ReviewKey) {
    let url = s.user_data::<Ctx>().and_then(|ctx| {
        State::load(&ctx.paths.state_file())
            .ok()
            .and_then(|st| st.get(key).map(|e| e.url.clone()))
    });
    match url {
        Some(url) => match open::that(&url) {
            Ok(()) => set_status(s, format!("opened {url}")),
            Err(e) => set_status(s, format!("failed to open {url}: {e}")),
        },
        None => set_status(s, format!("`{key}` is no longer tracked")),
    }
}

fn delete_workspace_selected(s: &mut Cursive) {
    let Some(key) = selected_key(s) else {
        return;
    };
    // Nothing to delete yet while it's still being fetched - `d` cancels it instead.
    let guard = fetch_guard(s, &key);
    if s.user_data::<Ctx>()
        .is_some_and(|ctx| ctx.fetching.contains_key(&guard))
    {
        cancel_fetch(s, &guard);
        return;
    }
    // A workspace is shared by every review in its stack, so deleting it takes them all along.
    let sharing = s
        .user_data::<Ctx>()
        .and_then(|ctx| State::load(&ctx.paths.state_file()).ok())
        .and_then(|st| {
            let id = st.get(&key)?.stack_id.clone()?;
            st.workspace(&id)?;
            Some(st.members_of(&id).len())
        });
    if let Some(sharing) = sharing {
        prompt_delete_workspace(s, key, sharing);
    } else {
        set_status(s, format!("`{key}` has no local workspace"));
    }
}

/// Confirms before deleting a workspace.
fn prompt_delete_workspace(s: &mut Cursive, key: ReviewKey, sharing: usize) {
    let text = if sharing > 1 {
        format!(
            "Delete the workspace for {key} and the {} other reviews in its stack?",
            sharing - 1
        )
    } else {
        format!("Delete workspace for {key}?")
    };
    let dialog = Dialog::text(text)
        .title("Delete workspace?")
        .button("No", |s| {
            s.pop_layer();
        })
        .button("Yes", move |s| {
            s.pop_layer();
            begin_delete(s, key.clone());
        });
    s.add_layer(vim_keys(dialog));
}

/// Only whole syncs share the run lock; fetches and deletes acquire their own narrower locks.
fn with_run_lock<T>(paths: &Paths, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let mut lock = paths.open_sync_lock()?;
    let _guard = lock.write()?;
    f()
}

/// Runs `sync::remove_workspace` on a background thread, showing the same row spinner as a
/// fetch while it works - deleting a big worktree can take a while.
fn begin_delete(s: &mut Cursive, key: ReviewKey) {
    begin_workspace_removal(s, key, false);
}

/// Keep cancellation cleanup off the UI thread too: repo operations may still be busy.
fn begin_workspace_removal(s: &mut Cursive, key: ReviewKey, cleanup: bool) {
    let guard = fetch_guard(s, &key);
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    ctx.fetching.insert(
        guard.clone(),
        Fetch {
            cancelled: Arc::new(AtomicBool::new(false)),
            frame: 0,
            waiting: None,
            deleting: true,
        },
    );
    let paths = ctx.paths.clone();
    reload(s);

    let done = Arc::new(AtomicBool::new(false));
    spawn_spinner_ticker(s, guard.clone(), done.clone());

    let cb_sink = s.cb_sink().clone();
    std::thread::spawn(move || {
        let result = sync::remove_workspace(&paths, &key);
        done.store(true, Ordering::SeqCst);
        let _ = cb_sink.send(Box::new(move |s| {
            finish_delete(s, key, guard, result, cleanup)
        }));
    });
}

fn finish_delete(
    s: &mut Cursive,
    key: ReviewKey,
    guard: ReviewKey,
    result: Result<()>,
    cleanup: bool,
) {
    if let Some(ctx) = s.user_data::<Ctx>() {
        ctx.fetching.remove(&guard);
    }
    match (result, cleanup) {
        (Ok(()), true) => set_status(s, format!("cancelled fetching {key}; workspace cleaned up")),
        (Err(e), true) => set_status(
            s,
            format!("cancelled fetching {key}; cleanup failed: {e:#}"),
        ),
        (Ok(()), false) => set_status(s, format!("deleted workspace for {key}")),
        (Err(e), false) => set_status(s, format!("failed to delete workspace for {key}: {e:#}")),
    }
    reload(s);
}

/// `f`: fetches (or refreshes) the selected review in the background with no confirmation and
/// without running a target.
fn fetch_selected(s: &mut Cursive) {
    let Some(key) = selected_key(s) else {
        return;
    };
    let guard = fetch_guard(s, &key);
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    let on_missing = if ctx.config.auto_clone {
        OnMissing::Clone
    } else {
        OnMissing::Ask
    };
    if let Some(f) = ctx.fetching.get(&guard) {
        let msg = busy_message(&guard, f);
        set_status(s, msg);
        return;
    }
    begin_fetch(s, key, on_missing, None);
}

fn run_target(s: &mut Cursive, key: ReviewKey, idx: usize) {
    let action = s.user_data::<Ctx>().unwrap().targets[idx].action.clone();
    match action {
        Action::Browser => {
            open_in_browser(s, &key);
            return;
        }
        Action::Command {
            workspace: false, ..
        } => {
            launch(s, key, None, idx);
            return;
        }
        _ => {}
    }
    let guard = fetch_guard(s, &key);
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    let on_missing = if ctx.config.auto_clone {
        OnMissing::Clone
    } else {
        OnMissing::Ask
    };
    if let Some(f) = ctx.fetching.get(&guard) {
        let msg = busy_message(&guard, f);
        set_status(s, msg);
        return;
    }
    begin_fetch(s, key, on_missing, Some(idx));
}

/// Fetches in the background, then runs the chosen target if one was requested.
fn begin_fetch(s: &mut Cursive, key: ReviewKey, on_missing: OnMissing, then: Option<usize>) {
    let cancelled = Arc::new(AtomicBool::new(false));
    let guard = fetch_guard(s, &key);
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    ctx.fetching.insert(
        guard.clone(),
        Fetch {
            cancelled: cancelled.clone(),
            frame: 0,
            waiting: None,
            deleting: false,
        },
    );
    let sources = ctx.sources.clone();
    let paths = ctx.paths.clone();
    let config = ctx.config.clone();
    let handle = ctx.handle.clone();
    let had_workspace = State::load(&ctx.paths.state_file())
        .ok()
        .is_some_and(|st| st.workspace_for(&key).is_some());
    reload(s);

    let done = Arc::new(AtomicBool::new(false));
    spawn_spinner_ticker(s, guard.clone(), done.clone());

    let cb_sink = s.cb_sink().clone();
    let worker_key = key.clone();
    std::thread::spawn(move || {
        let result = handle.block_on(sync::fetch_local_with_wait(
            &sources,
            &paths,
            &config,
            &worker_key,
            on_missing,
            |waiting| {
                let waiting = waiting.map(str::to_string);
                let key = worker_key.clone();
                let guard = guard.clone();
                let _ = cb_sink.send(Box::new(move |s| {
                    let active = s.user_data::<Ctx>().and_then(|ctx| {
                        let fetch = ctx.fetching.get_mut(&guard)?;
                        fetch.waiting = waiting.clone();
                        Some(!fetch.cancelled.load(Ordering::SeqCst))
                    });
                    if active == Some(true) {
                        let msg = waiting.map_or_else(
                            || format!("fetching {key}"),
                            |stack| waiting_message(&stack),
                        );
                        set_status(s, msg);
                    }
                }));
            },
        ));
        done.store(true, Ordering::SeqCst);
        let _ = cb_sink.send(Box::new(move |s| {
            finish_fetch(s, worker_key, guard, result, cancelled, then, had_workspace)
        }));
    });
}

/// The `Ctx::fetching` key for `key`'s operations: its stack's tip, since a stack shares one
/// workspace and so one in-flight fetch/delete - starting a second on another member of the same
/// stack would race the first.
fn fetch_guard(s: &mut Cursive, key: &ReviewKey) -> ReviewKey {
    s.user_data::<Ctx>()
        .and_then(|ctx| State::load(&ctx.paths.state_file()).ok())
        .and_then(|st| {
            let stacks = stacks::group(st.iter());
            stacks::stack_containing(&stacks, key).map(|stack| stack.tip.clone())
        })
        .unwrap_or_else(|| key.clone())
}

/// Explain workspace contention consistently in callbacks and the sync ticker.
fn waiting_message(stack: &str) -> String {
    format!("waiting for sync to finish with {stack}")
}

fn busy_message(key: &ReviewKey, f: &Fetch) -> String {
    if f.deleting {
        format!("{key} is being deleted")
    } else {
        format!("already fetching {key}")
    }
}

/// Cancels a review's in-flight fetch (`d` on its row, see `delete_workspace_selected`).
/// `fetch_local`'s `git`/`jj` calls have no cancellation points, so the operation keeps running in
/// the background: the spinner turns red until it completes, and `finish_fetch` then removes
/// whatever workspace it created.
fn cancel_fetch(s: &mut Cursive, key: &ReviewKey) {
    if s.user_data::<Ctx>()
        .and_then(|ctx| ctx.fetching.get(key))
        .is_some_and(|f| f.deleting)
    {
        set_status(s, format!("{key} is being deleted - can't cancel"));
        return;
    }
    let flagged = s
        .user_data::<Ctx>()
        .and_then(|ctx| ctx.fetching.get(key))
        .map(|f| f.cancelled.swap(true, Ordering::SeqCst));
    match flagged {
        Some(false) => {
            set_status(
                s,
                format!(
                    "cancelling {key} - it will be cleaned up once the running operation stops"
                ),
            );
            reload(s);
        }
        Some(true) => set_status(s, format!("already cancelling {key}")),
        None => set_status(s, format!("`{key}` isn't being fetched")),
    }
}

/// Advances `key`'s row spinner roughly every 120ms until `done` is set, so `begin_fetch`'s
/// background fetch has some visible sign of life.
fn spawn_spinner_ticker(s: &Cursive, key: ReviewKey, done: Arc<AtomicBool>) {
    let cb_sink = s.cb_sink().clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(120));
            if done.load(Ordering::SeqCst) {
                break;
            }
            let tick_key = key.clone();
            if cb_sink
                .send(Box::new(move |s| {
                    let ticked = s
                        .user_data::<Ctx>()
                        .and_then(|ctx| ctx.fetching.get_mut(&tick_key))
                        .map(|f| f.frame = f.frame.wrapping_add(1))
                        .is_some();
                    if ticked {
                        reload(s);
                    }
                }))
                .is_err()
            {
                break; // UI gone.
            }
        }
    });
}

/// Runs once `begin_fetch`'s background thread finishes, back on the main thread via `cb_sink`.
/// If `cancelled` was flipped in the meantime, the operation itself was never interrupted (see the
/// module docs), so a successful fetch's workspace is removed here instead of being opened -
/// unless it already existed before the fetch (`had_workspace`), in which case it's the user's and
/// is left alone; nothing needs cleaning up on a failed one.
fn finish_fetch(
    s: &mut Cursive,
    key: ReviewKey,
    guard: ReviewKey,
    result: Result<PathBuf>,
    cancelled: Arc<AtomicBool>,
    then: Option<usize>,
    had_workspace: bool,
) {
    if let Some(ctx) = s.user_data::<Ctx>() {
        ctx.fetching.remove(&guard);
    }

    if cancelled.load(Ordering::SeqCst) {
        let status = match &result {
            Ok(_) if had_workspace => format!("cancelled fetching {key}; existing workspace kept"),
            Ok(_) => {
                set_status(
                    s,
                    format!("cancelled fetching {key}; cleaning up workspace"),
                );
                begin_workspace_removal(s, key, true);
                return;
            }
            Err(_) => format!("cancelled fetching {key}"),
        };
        set_status(s, status);
        reload(s);
        return;
    }

    match result {
        Ok(path) => {
            if let Some(idx) = then {
                launch(s, key, Some(path), idx);
            } else {
                let note = s.user_data::<Ctx>().and_then(|ctx| {
                    State::load(&ctx.paths.state_file())
                        .ok()
                        .and_then(|st| sync::partial_note(&st, &key))
                });
                set_status(
                    s,
                    with_note(format!("fetched {key} ({})", path.display()), &note),
                );
            }
            reload(s);
        }
        Err(e) => match e.downcast::<NeedsClone>() {
            Ok(needs_clone) => prompt_clone(s, key, needs_clone.url, needs_clone.dest, then),
            Err(e) => {
                set_status(s, format!("error fetching {key}: {e:#}"));
                reload(s);
            }
        },
    }
}

/// Raw stdin can't be read while cursive owns the screen, so the CLI's `Y/n/always` prompt
/// becomes a dialog here instead.
fn prompt_clone(s: &mut Cursive, key: ReviewKey, url: String, dest: PathBuf, then: Option<usize>) {
    let yes_key = key.clone();
    let always_key = key.clone();
    let dialog = Dialog::text(format!(
        "No local checkout of `{url}` found.\nClone into {}?",
        dest.display()
    ))
    .title("Clone repo?")
    .button("No", |s| {
        s.pop_layer();
        set_status(s, "skipped - not cloned");
    })
    .button("Yes", move |s| {
        s.pop_layer();
        begin_fetch(s, yes_key.clone(), OnMissing::Clone, then);
    })
    .button("Always", move |s| {
        s.pop_layer();
        let saved = s.user_data::<Ctx>().map(|ctx| {
            let result = config::set_auto_clone(&ctx.config_path);
            if result.is_ok() {
                ctx.config.auto_clone = true;
            }
            result
        });
        if let Some(Err(e)) = saved {
            set_status(s, format!("failed to save auto_clone: {e:#}"));
            return;
        }
        begin_fetch(s, always_key.clone(), OnMissing::Clone, then);
    });
    s.add_layer(vim_keys(dialog));
}

/// `r`: runs a full `rq sync` on a background thread, animating a spinner in the status line,
/// then reloads the list and summarizes what changed. Takes `sync.lock` like fetches/deletes, so
/// it waits behind any in-flight one (or a cron `rq sync`) rather than racing it.
fn sync_and_reload(s: &mut Cursive) {
    let Some(ctx) = s.user_data::<Ctx>() else {
        return;
    };
    if ctx.syncing.is_some() {
        set_status(s, "sync already in progress");
        return;
    }
    ctx.syncing = Some(0);
    let sources = ctx.sources.clone();
    let paths = ctx.paths.clone();
    let config = ctx.config.clone();
    let handle = ctx.handle.clone();
    set_status(s, format!("{} syncing…", SPINNER_FRAMES[0]));

    let done = Arc::new(AtomicBool::new(false));
    let ticker_done = done.clone();
    let ticker_sink = s.cb_sink().clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(120));
            if ticker_done.load(Ordering::SeqCst) {
                break;
            }
            let sent = ticker_sink.send(Box::new(|s| {
                let progress = s.user_data::<Ctx>().and_then(|ctx| {
                    let f = ctx.syncing.as_mut()?;
                    *f = f.wrapping_add(1);
                    let waiting = ctx.fetching.values().find_map(|fetch| {
                        (!fetch.cancelled.load(Ordering::SeqCst))
                            .then_some(fetch.waiting.as_deref())
                            .flatten()
                    });
                    Some(waiting.map_or_else(
                        || {
                            let spin = SPINNER_FRAMES[*f % SPINNER_FRAMES.len()];
                            format!("{spin} syncing…")
                        },
                        waiting_message,
                    ))
                });
                if let Some(progress) = progress {
                    set_status(s, progress);
                }
            }));
            if sent.is_err() {
                break; // UI gone.
            }
        }
    });

    let cb_sink = s.cb_sink().clone();
    std::thread::spawn(move || {
        let result = with_run_lock(&paths, || {
            handle.block_on(async {
                let mut report = sync::sync(&sources, &paths, None, false).await?;
                sync::auto_workspace(&sources, &paths, &config, &mut report, false).await?;
                Ok(report)
            })
        });
        done.store(true, Ordering::SeqCst);
        let _ = cb_sink.send(Box::new(move |s| finish_sync(s, result)));
    });
}

fn finish_sync(s: &mut Cursive, result: Result<sync::SyncReport>) {
    if let Some(ctx) = s.user_data::<Ctx>() {
        ctx.syncing = None;
    }
    let msg = match result {
        Ok(report) => sync_summary(&report),
        Err(e) => format!("sync failed: {e:#}"),
    };
    reload(s);
    set_status(s, msg);
}

/// One-line status-bar summary of a `SyncReport`, surfacing the first error in full since the
/// status line is the only place it'll show up.
fn sync_summary(report: &sync::SyncReport) -> String {
    let mut parts = Vec::new();
    for (n, what) in [
        (report.added.len(), "added"),
        (report.fetched.len(), "fetched"),
        (report.updated.len(), "updated"),
        (report.removed.len(), "removed"),
        (report.flagged.len(), "flagged"),
        (report.pruned.len(), "pruned"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    let mut msg = if parts.is_empty() {
        "synced: no changes".to_string()
    } else {
        format!("synced: {}", parts.join(", "))
    };
    let n_errors = report.errors.len() + report.source_errors.len();
    if n_errors > 0 {
        let first = report
            .source_errors
            .first()
            .map(|(src, e)| format!("source `{src}`: {e}"))
            .or_else(|| report.errors.first().map(|(k, e)| format!("{k}: {e}")))
            .unwrap_or_default();
        msg.push_str(&format!(" ({n_errors} error(s); {first})"));
    }
    msg
}

fn reload(s: &mut Cursive) {
    let loaded = s.user_data::<Ctx>().map(|ctx| {
        (
            load_rows(&ctx.paths, ctx.all, ctx.sort),
            ctx.expanded.clone(),
            ctx.fetching
                .iter()
                .map(|(k, f)| {
                    let spin = Spin {
                        frame: f.frame,
                        cancelling: f.cancelled.load(Ordering::SeqCst),
                    };
                    (k.clone(), spin)
                })
                .collect::<Spinners>(),
        )
    });
    let Some((loaded, expanded, spinners)) = loaded else {
        return;
    };
    let (entries, unapplied) = match loaded {
        Ok(loaded) => loaded,
        Err(e) => {
            set_status(s, format!("reload failed: {e:#}"));
            return;
        }
    };
    // Recomputed every time so reviews added by a sync widen the columns instead of truncating.
    let (key_w, author_w) = column_widths(&entries);

    s.call_on_name("reviews", |v: &mut SelectView<Row>| {
        let selected = v.selection().map(|row| (*row).clone());
        v.clear();
        let rows = build_rows(
            &entries,
            key_w,
            author_w,
            &expanded,
            terminal_width(),
            &spinners,
            &unapplied,
        );
        for (label, row) in rows {
            v.add_item(label, row);
        }
        if let Some(selected) = selected
            && let Some(idx) =
                (0..v.len()).find(|&i| v.get_item(i).is_some_and(|(_, row)| *row == selected))
        {
            v.set_selection(idx);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::LockGuard;
    use crate::source::{Checkout, Lifecycle, Queue, RepoRef, Review, ReviewKind};
    use crate::state::{Status, Workspace};

    fn entry(id: &str, diff_stat: Option<&str>) -> ReviewEntry {
        ReviewEntry {
            key: ReviewKey::new("moz", id),
            title: "Fix the thing".into(),
            author: "someone".into(),
            url: format!("https://example.com/{id}"),
            repo: RepoRef {
                urls: vec!["https://example.com/o/r".into()],
                display_name: "o/r".into(),
                unsupported: None,
            },
            kind: ReviewKind::Direct,
            reviewer: None,
            version: "1".into(),
            in_queue: true,
            resolved: false,
            last_synced: chrono::Utc::now(),
            stack_id: None,
            workspace_dismissed: false,
            ancestors: Vec::new(),
            diff_stat: diff_stat.map(String::from),
            description: None,
            modified: None,
        }
    }

    /// Existing-workspace opens must stay local, even when they wait for another process.
    struct LocalOnlySource;

    #[async_trait::async_trait]
    impl ReviewSource for LocalOnlySource {
        fn name(&self) -> &str {
            "moz"
        }

        async fn fetch_queue(&self) -> Result<Queue> {
            panic!("unexpected network call")
        }

        async fn checkout_spec(&self, _: &Review, _: &std::path::Path) -> Result<Checkout> {
            panic!("existing workspace should not be rebuilt")
        }

        async fn fetch_status(
            &self,
            _: &[String],
        ) -> Result<Vec<(String, std::result::Result<Lifecycle, String>)>> {
            panic!("unexpected network call")
        }
    }

    #[tokio::test]
    async fn existing_workspace_open_waits_in_background_and_can_be_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::CursiveRunnable::new::<std::io::Error, _>(|| {
            Ok(cursive::backends::puppet::Backend::init(None))
        });
        let key = ReviewKey::new("moz", "D1");
        let mut first = entry("D1", None);
        first.stack_id = Some(key.slug());
        let mut ctx = ctx_with_state(tmp.path(), vec![first, entry("D2", None)]);
        ctx.sources = Arc::new(vec![Box::new(LocalOnlySource)]);
        ctx.targets = Arc::new(vec![Target {
            id: "workspace".into(),
            description: "Open workspace".into(),
            key: None,
            action: Action::Command {
                command: "true".into(),
                workspace: true,
                wait: true,
            },
        }]);
        let paths = ctx.paths.clone();
        let ws_path = paths.workspace_dir(&key.slug());
        std::fs::create_dir_all(&ws_path).unwrap();
        State::update(&paths, |state| {
            state.insert_workspace(
                key.slug(),
                Workspace {
                    repo_path: tmp.path().join("repo"),
                    vcs: crate::config::VcsKind::Git,
                    workspace_path: ws_path.clone(),
                    head_id: "missing".into(),
                    status: Status::Ready,
                    tip: key.clone(),
                    version: "1".into(),
                    unapplied: Vec::new(),
                },
            )
        })
        .unwrap();
        let held = LockGuard::workspace(&paths, &key.slug()).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // Release even if an inline-open regression blocks the test's UI thread.
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(held);
        });
        siv.set_user_data(ctx);
        siv.add_layer(
            LinearLayout::vertical()
                .child(SelectView::<Row>::new().with_name("reviews"))
                .child(TextView::new("").with_name("status")),
        );
        reload(&mut siv);
        let start = std::time::Instant::now();
        run_target(&mut siv, key.clone(), 0);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "open blocked the UI thread"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            siv.runner().process_events();
            if siv
                .user_data::<Ctx>()
                .unwrap()
                .fetching
                .get(&key)
                .is_some_and(|f| f.waiting.is_some())
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no waiting notification"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = siv
            .call_on_name("status", |v: &mut TextView| {
                v.get_content().source().to_string()
            })
            .unwrap();
        assert_eq!(status, "waiting for sync to finish with moz/D1");
        move_selection(&mut siv, true);
        assert_eq!(selected_row(&mut siv).key().id, "D2");
        cancel_fetch(&mut siv, &key);
        assert!(
            siv.user_data::<Ctx>().unwrap().fetching[&key]
                .cancelled
                .load(Ordering::SeqCst)
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !siv.user_data::<Ctx>().unwrap().fetching.is_empty() {
            siv.runner().process_events();
            assert!(
                std::time::Instant::now() < deadline,
                "background open did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(siv.user_data::<Ctx>().unwrap().pending_run.is_none());
        assert!(
            ws_path.exists(),
            "cancellation must keep an existing workspace"
        );
    }

    fn command_targets() -> Arc<Vec<Target>> {
        let config: Config = toml::from_str(
            r#"
[targets.url]
description = "Write URL"
command = "echo $RQ_URL"
workspace = false
key = "u"
"#,
        )
        .unwrap();
        Arc::new(target::resolve_with(&config.targets, false).unwrap())
    }

    #[tokio::test]
    async fn enter_opens_picker_and_shortcut_queues_command_without_fetching() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::dummy();
        let mut ctx = ctx_with_state(tmp.path(), vec![entry("D1", None)]);
        ctx.targets = command_targets();
        siv.set_user_data(ctx);
        let key = ReviewKey::new("moz", "D1");
        let mut reviews = SelectView::<Row>::new();
        reviews.add_item("D1", Row::Entry(key.clone()));
        reviews.set_on_submit(|s, row: &Row| show_targets(s, row.key().clone()));
        siv.add_layer(reviews.with_name("reviews"));
        siv.add_global_callback('u', |s| run_target_selected(s, 1));
        siv.add_global_callback('q', |s| s.quit());
        for ch in ['d', 'f', 'r', '?', 'o', 'w', 'h', 'x', 'λ'] {
            siv.add_global_callback(ch, |_| {
                panic!("picker leaked a character to a global callback")
            });
        }
        siv.runner().refresh();
        siv.on_event(Event::Key(Key::Enter));
        assert_eq!(siv.screen().len(), 2);
        let labels = siv
            .call_on_name("targets", |v: &mut SelectView<usize>| {
                v.iter()
                    .map(|(label, _)| label.to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap();
        assert_eq!(labels, ["Open in browser", "Write URL"]);
        siv.runner().refresh();
        for ch in ['u', 'q', 'd', 'f', 'r', '?', 'o', 'w', 'h', 'x', 'λ'] {
            siv.on_event(Event::Char(ch));
            assert_eq!(siv.screen().len(), 2);
            assert!(siv.is_running());
            assert_eq!(
                siv.call_on_name("targets", |v: &mut SelectView<usize>| v.selected_id())
                    .unwrap(),
                Some(0)
            );
            let ctx = siv.user_data::<Ctx>().unwrap();
            assert!(ctx.pending_run.is_none());
            assert!(ctx.fetching.is_empty());
        }
        siv.on_event(Event::Key(Key::Esc));
        assert_eq!(siv.screen().len(), 1);
        assert!(siv.is_running());
        siv.on_event(Event::Char('u'));
        assert_eq!(siv.screen().len(), 1);
        let ctx = siv.user_data::<Ctx>().unwrap();
        assert!(ctx.fetching.is_empty());
        let run = ctx.pending_run.as_ref().unwrap();
        assert_eq!(run.key, key);
        assert_eq!(run.command, "echo $RQ_URL");
        assert_eq!(run.url, "https://example.com/D1");
        assert_eq!(run.cwd, std::env::current_dir().unwrap());
        assert!(run.workspace.is_none());
        let (_, command) = build_command(run);
        assert!(command.get_envs().any(|(key, value)| key == "RQ_URL"
            && value == Some(std::ffi::OsStr::new("https://example.com/D1"))));
    }

    #[tokio::test]
    async fn picker_navigation_enter_and_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::dummy();
        let mut ctx = ctx_with_state(tmp.path(), vec![entry("D1", None)]);
        ctx.targets = command_targets();
        siv.set_user_data(ctx);
        siv.add_layer(TextView::new("reviews"));
        siv.add_global_callback(Key::Esc, |s| s.quit());
        let key = ReviewKey::new("moz", "D1");
        show_targets(&mut siv, key.clone());
        siv.runner().refresh();
        siv.on_event(Event::Char('j'));
        siv.on_event(Event::Key(Key::Up));
        siv.on_event(Event::Key(Key::Down));
        siv.on_event(Event::Char('k'));
        siv.on_event(Event::Char('j'));
        assert_eq!(
            siv.call_on_name("targets", |v: &mut SelectView<usize>| v.selected_id())
                .unwrap(),
            Some(1)
        );
        siv.on_event(Event::Key(Key::Esc));
        assert_eq!(siv.screen().len(), 1);
        assert!(siv.is_running());
        assert!(siv.user_data::<Ctx>().unwrap().pending_run.is_none());
        for submit in [Event::Key(Key::Enter), Event::Char('l')] {
            show_targets(&mut siv, key.clone());
            siv.runner().refresh();
            siv.on_event(Event::Char('j'));
            siv.on_event(submit);
            assert_eq!(siv.screen().len(), 1);
            assert!(siv.is_running());
            let ctx = siv.user_data::<Ctx>().unwrap();
            assert!(ctx.fetching.is_empty());
            let run = ctx.pending_run.take().unwrap();
            assert_eq!(run.key, key);
            assert_eq!(run.command, "echo $RQ_URL");
        }
    }

    #[test]
    fn command_environment() {
        let mut run = PendingRun {
            key: ReviewKey::new("moz", "D1"),
            cwd: PathBuf::from("/tmp"),
            workspace: Some(PathBuf::from("/tmp")),
            url: "https://example.com/D1".into(),
            command: "echo hello".into(),
            series: Some("a..b".into()),
            note: None,
            dispatched: Vec::new(),
        };
        let (_, cmd) = build_command(&run);
        #[cfg(unix)]
        {
            assert_eq!(cmd.get_program(), "sh");
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-c", "echo hello"]);
        }
        #[cfg(windows)]
        {
            assert_eq!(cmd.get_program(), "cmd");
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                ["/S", "/C", "\"echo hello\""]
            );
        }
        assert_eq!(cmd.get_current_dir(), Some(std::path::Path::new("/tmp")));
        let vars: BTreeMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.map(|v| v.to_str().unwrap())))
            .collect();
        assert_eq!(vars["RQ_REVIEW"], Some("moz/D1"));
        assert_eq!(vars["RQ_SOURCE"], Some("moz"));
        assert_eq!(vars["RQ_ID"], Some("D1"));
        assert_eq!(vars["RQ_URL"], Some("https://example.com/D1"));
        assert_eq!(vars["RQ_WORKSPACE"], Some("/tmp"));
        assert_eq!(vars["RQ_SERIES"], Some("a..b"));
        run.workspace = None;
        run.series = None;
        let (_, cmd) = build_command(&run);
        for var in ["RQ_WORKSPACE", "RQ_SERIES"] {
            assert!(cmd.get_envs().any(|(k, v)| k == var && v.is_none()));
        }
    }

    #[test]
    fn help_includes_custom_bound_targets() {
        let text = help_text(&command_targets());
        assert!(text.contains("choose target…"));
        assert!(text.contains("u             Write URL"));
        assert!(text.contains("o             Open in browser"));
    }

    fn stacked(id: &str, ancestors: &[&str]) -> ReviewEntry {
        let mut e = entry(id, None);
        e.ancestors = ancestors
            .iter()
            .map(|a| ReviewKey::new("moz", *a))
            .collect();
        e
    }

    #[test]
    fn a_stack_is_grouped_bottom_first_where_its_first_member_sat() {
        // D2 sorts between D1 and D3 but belongs with D3's stack; D1 is on its own.
        let entries = vec![
            stacked("D1", &[]),
            stacked("D2", &[]),
            stacked("D3", &["D2"]),
            stacked("D4", &[]),
        ];
        let ordered = order_by_stack(entries);
        let ids: Vec<_> = ordered.iter().map(|e| e.key.id.as_str()).collect();
        assert_eq!(ids, ["D1", "D2", "D3", "D4"]);

        let entries = vec![
            stacked("D1", &["D9"]),
            stacked("D2", &[]),
            stacked("D9", &[]),
        ];
        let ordered = order_by_stack(entries);
        let ids: Vec<_> = ordered.iter().map(|e| e.key.id.as_str()).collect();
        assert_eq!(
            ids,
            ["D9", "D1", "D2"],
            "D9 is D1's parent, so it comes first"
        );
    }

    #[test]
    fn sorting_by_modified_puts_oldest_first_and_keeps_stacks_together() {
        let now = chrono::Utc::now();
        let at = |id: &str, ancestors: &[&str], hours: Option<i64>| {
            let mut e = stacked(id, ancestors);
            e.modified = hours.map(|h| now - chrono::Duration::hours(h));
            e
        };
        let entries = vec![
            at("D1", &[], Some(5)),
            at("D2", &[], None),
            at("D3", &[], Some(1)),
            at("D4", &["D3"], Some(9)),
            at("D5", &[], Some(3)),
            at("D6", &[], None),
        ];
        let ids = |sort| {
            list_order(entries.clone(), sort)
                .iter()
                .map(|e| e.key.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(SortOrder::Id), ["D1", "D2", "D3", "D4", "D5", "D6"]);
        // D3 is the newest but rides along with D4, its stack's oldest member.
        assert_eq!(
            ids(SortOrder::Modified),
            ["D3", "D4", "D1", "D5", "D2", "D6"]
        );
    }

    #[test]
    fn stacked_members_are_flat_rows_linked_by_a_connector() {
        let entries = order_by_stack(vec![
            stacked("D1", &[]),
            stacked("D2", &["D1"]),
            stacked("D3", &["D1", "D2"]),
            stacked("D9", &[]),
        ]);
        let spinners = Spinners::from([(
            ReviewKey::new("moz", "D3"),
            Spin {
                frame: 0,
                cancelling: false,
            },
        )]);
        let rows = build_rows(
            &entries,
            6,
            6,
            &BTreeSet::new(),
            100,
            &spinners,
            &BTreeSet::new(),
        );

        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter().all(|(_, r)| matches!(r, Row::Entry(_))),
            "no header rows"
        );

        let plain = |i: usize| rows[i].0.source().to_string();
        // The connector hangs directly off the id: marker, icon, space, then the id.
        let id_len = "moz/D1".len();
        let slot = |i: usize| plain(i).chars().nth(4 + id_len + 1).unwrap().to_string();
        assert_eq!(slot(0), Link::Bottom.glyph());
        assert_eq!(slot(1), Link::Middle.glyph());
        assert_eq!(slot(2), Link::Top.glyph());
        assert!(plain(3).starts_with("▸   moz/D9 "), "{}", plain(3));
        // The stack's shared spinner shows on every member, not the unstacked review.
        for i in 0..3 {
            assert!(plain(i).contains(SPINNER_FRAMES[0]));
        }
        assert!(!plain(3).contains(SPINNER_FRAMES[0]));
    }

    #[test]
    fn stacked_and_unstacked_rows_keep_author_and_title_aligned() {
        let entries = order_by_stack(vec![
            stacked("D1", &[]),
            stacked("D2", &["D1"]),
            stacked("D3", &[]),
        ]);
        let (key_w, author_w) = column_widths(&entries);
        let rows = build_rows(
            &entries,
            key_w,
            author_w,
            &BTreeSet::new(),
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        );
        let author_col: Vec<usize> = rows
            .iter()
            .filter(|(_, r)| matches!(r, Row::Entry(_)))
            .map(|(l, _)| {
                let src = l.source();
                src[..src.find("someone").unwrap()].chars().count()
            })
            .collect();
        assert_eq!(author_col.len(), 3);
        assert!(
            author_col.iter().all(|c| *c == author_col[0]),
            "{author_col:?}"
        );
    }

    #[test]
    fn collapsed_entries_produce_one_row_each() {
        let entries = vec![entry("D1", None), entry("D2", None)];
        let rows = build_rows(
            &entries,
            5,
            6,
            &BTreeSet::new(),
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        );
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0].1, Row::Entry(k) if k.id == "D1"));
        assert!(matches!(&rows[1].1, Row::Entry(k) if k.id == "D2"));
    }

    #[test]
    fn expanding_a_review_inserts_detail_rows_owned_by_its_key() {
        let entries = vec![
            entry("D1", Some("a.rs | 1 +\nb.rs | 2 ++")),
            entry("D2", None),
        ];
        let expanded = ReviewKey::new("moz", "D1");
        let rows = build_rows(
            &entries,
            5,
            6,
            &BTreeSet::from([expanded.clone()]),
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        );

        // D1's entry row, its title + blank line, its two diffstat lines, then D2's entry row.
        assert_eq!(rows.len(), 6);
        assert!(matches!(&rows[0].1, Row::Entry(k) if *k == expanded));
        for (_, row) in &rows[1..5] {
            assert_eq!(row, &Row::Detail(expanded.clone()));
        }
        assert!(matches!(&rows[5].1, Row::Entry(k) if k.id == "D2"));
    }

    #[test]
    fn multiple_reviews_can_be_expanded_at_once() {
        let entries = vec![
            entry("D1", Some("a.rs | 1 +")),
            entry("D2", Some("b.rs | 2 ++")),
        ];
        let d1 = ReviewKey::new("moz", "D1");
        let d2 = ReviewKey::new("moz", "D2");
        let rows = build_rows(
            &entries,
            5,
            6,
            &BTreeSet::from([d1.clone(), d2.clone()]),
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        );

        // D1's entry + title/blank + its diffstat line, then the same for D2 - expanding D2 must
        // not have collapsed D1.
        assert_eq!(rows.len(), 8);
        assert!(matches!(&rows[0].1, Row::Entry(k) if *k == d1));
        for (_, row) in &rows[1..4] {
            assert_eq!(row, &Row::Detail(d1.clone()));
        }
        assert!(matches!(&rows[4].1, Row::Entry(k) if *k == d2));
        for (_, row) in &rows[5..8] {
            assert_eq!(row, &Row::Detail(d2.clone()));
        }
    }

    #[tokio::test]
    async fn set_expanded_can_expand_multiple_reviews_independently() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::dummy();
        siv.set_user_data(ctx_with_state(
            tmp.path(),
            vec![entry("D1", None), entry("D2", None)],
        ));
        let mut select = SelectView::<Row>::new();
        select.add_item("D1", Row::Entry(ReviewKey::new("moz", "D1")));
        select.add_item("D2", Row::Entry(ReviewKey::new("moz", "D2")));
        siv.add_layer(select.with_name("reviews"));

        // Expand D1, then move to D2 (skipping over D1's now-visible detail line, same as any
        // other navigation) and expand it too - must not collapse D1.
        set_expanded(&mut siv, true);
        move_selection(&mut siv, true);
        set_expanded(&mut siv, true);

        let ctx = siv.user_data::<Ctx>().unwrap();
        assert_eq!(
            ctx.expanded,
            BTreeSet::from([ReviewKey::new("moz", "D1"), ReviewKey::new("moz", "D2")]),
            "expanding D2 must not collapse the already-expanded D1"
        );

        // Collapse D1 - must not touch D2.
        move_selection(&mut siv, false);
        set_expanded(&mut siv, false);

        let ctx = siv.user_data::<Ctx>().unwrap();
        assert_eq!(
            ctx.expanded,
            BTreeSet::from([ReviewKey::new("moz", "D2")]),
            "collapsing D1 must not touch D2"
        );
    }

    #[test]
    fn expanding_a_review_shows_title_and_wrapped_description_before_the_diffstat() {
        let mut e = entry("D1", Some("a.rs | 1 +"));
        e.description = Some(format!("first para\n\n{}", "word ".repeat(60)));
        let lines = description_lines(&e, 100);

        assert_eq!(lines[0], "      Fix the thing");
        assert_eq!(lines[1], "      ");
        assert_eq!(lines[2], "      first para");
        assert_eq!(lines[3], "      ");
        assert!(lines.len() > 6, "long paragraph should wrap: {lines:?}");
        assert!(lines.iter().all(|l| l.chars().count() <= 100));
        assert_eq!(lines.last().unwrap(), "      ");

        let expanded = BTreeSet::from([e.key.clone()]);
        let rows = build_rows(
            &[e],
            5,
            6,
            &expanded,
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        );
        // entry + title/description lines + diffstat line
        assert_eq!(rows.len(), 1 + lines.len() + 1);
    }

    #[test]
    fn a_long_title_is_wrapped_in_full_to_the_given_width() {
        let mut e = entry("D1", None);
        e.title = "word ".repeat(30);
        let lines = description_lines(&e, 40);
        assert!(lines.len() > 4, "{lines:?}");
        assert!(lines.iter().all(|l| l.chars().count() <= 40));
        assert_eq!(
            lines[..lines.len() - 1]
                .join(" ")
                .split_whitespace()
                .count(),
            30
        );
    }

    #[test]
    fn ages_are_compact_and_fit_the_column() {
        let now = chrono::Utc::now();
        let ago = |secs: i64| format_age(now - chrono::Duration::seconds(secs), now);
        assert_eq!(ago(10), "now");
        assert_eq!(ago(5 * 60), "5m");
        assert_eq!(ago(3 * 3600), "3h");
        assert_eq!(ago(2 * 86400), "2d");
        assert_eq!(ago(20 * 86400), "2w");
        assert_eq!(ago(359 * 86400), "11mo");
        assert_eq!(ago(800 * 86400), "2y");
        // Clock skew putting `then` in the future shouldn't render a negative age.
        assert_eq!(ago(-30), "now");
        for secs in [59, 3599, 86399, 13 * 86400, 59 * 86400, 364 * 86400] {
            assert!(ago(secs).chars().count() <= AGE_W, "{}", ago(secs));
        }
    }

    #[test]
    fn reviewers_line_up_in_a_column_after_the_titles() {
        let mut direct = entry("D1", None);
        direct.title = "Bug 2 - Tidy up r?ahal".into();
        direct.reviewer = Some("ahal".into());
        let mut phab = entry("D2", None);
        phab.title = "Bug 1 - Fix it r=alice,#build-reviewers".into();
        phab.kind = ReviewKind::Group("build-reviewers".into());
        let mut gh = entry("x", None);
        gh.key = ReviewKey::new("gh", "o/r/1");
        gh.kind = ReviewKind::Group("mozilla/build".into());
        // Saved before rq recorded the username: no reviewer to show.
        let old = entry("D3", None);

        let entries = [direct, phab, gh, old];
        let (key_w, author_w) = column_widths(&entries);
        let rows = build_rows(
            &entries,
            key_w,
            author_w,
            &[ReviewKey::new("moz", "D2")].into(),
            DEFAULT_WIDTH,
            &Spinners::new(),
            &BTreeSet::new(),
        );
        let labels: Vec<String> = rows.iter().map(|(l, _)| l.source().to_string()).collect();
        let entry_rows: Vec<&String> = rows
            .iter()
            .zip(&labels)
            .filter(|((_, row), _)| matches!(row, Row::Entry(_)))
            .map(|(_, l)| l)
            .collect();
        // All titles are shorter than `MIN_TITLE_W`, so the column starts 20 columns in.
        let at = title_offset(key_w, author_w) + MIN_TITLE_W + 2;
        let column = |l: &str| l.chars().skip(at).collect::<String>();
        assert_eq!(column(entry_rows[0]), "@ahal");
        assert_eq!(column(entry_rows[1]), "#build");
        assert_eq!(column(entry_rows[2]), "@mozilla/build");
        // No reviewer to show, but the title is still padded to the same width.
        assert!(
            entry_rows[3].ends_with(&format!("  {:<MIN_TITLE_W$}", "Fix the thing")),
            "{}",
            entry_rows[3]
        );
        assert!(
            entry_rows[0].contains("  Bug 2 - Tidy up  "),
            "{}",
            entry_rows[0]
        );
        assert!(
            entry_rows[1].contains("  Bug 1 - Fix it  "),
            "{}",
            entry_rows[1]
        );
        // The expanded view keeps the exact title.
        assert!(labels.contains(&format!(
            "{DETAIL_INDENT}Bug 1 - Fix it r=alice,#build-reviewers"
        )));
    }

    #[test]
    fn the_reviewer_column_follows_the_longest_title_but_stays_on_screen() {
        let mut long = entry("D1", None);
        long.title = "word ".repeat(30).trim_end().to_string();
        let mut group = entry("D2", None);
        group.kind = ReviewKind::Group("build-reviewers".into());
        let mut medium = entry("D3", None);
        medium.title = "a".repeat(30);

        // Without the long title the column sits just past the 30-column one.
        assert_eq!(
            reviewer_column(&[group.clone(), medium], 6, 6, 200),
            Some(30)
        );
        // The long title would push it off an 80-column screen, so it stops where the group
        // still fits.
        let title_w = reviewer_column(&[long.clone(), group.clone()], 6, 6, 80).unwrap();
        // The long direct title is cut at the same place.
        let cut = row_label(&long, 6, 6, Some(title_w), false, None, None, false);
        assert_eq!(cut.width(), title_offset(6, 6) + title_w);
        assert!(cut.source().ends_with('\u{2026}'));
        assert_eq!(title_offset(6, 6) + title_w + 2 + "#build".len(), 80);
        group.title = "x".repeat(100);
        let label = row_label(&group, 6, 6, Some(title_w), false, None, None, false);
        assert_eq!(label.width(), 80);
        assert!(label.source().ends_with("\u{2026}  #build"));
    }

    #[test]
    fn reviewer_lists_are_stripped_from_the_title() {
        assert_eq!(title_without_reviewers("Fix it r=#build"), "Fix it");
        assert_eq!(title_without_reviewers("Fix it. r?ahal!"), "Fix it.");
        assert_eq!(
            title_without_reviewers("Bug 1 - Fix it r=alice,#build DONTBUILD"),
            "Bug 1 - Fix it DONTBUILD"
        );
        assert_eq!(
            title_without_reviewers("Fix the r=x  parser"),
            "Fix the parser"
        );
        assert_eq!(title_without_reviewers("Use r = 2"), "Use r = 2");
    }

    #[test]
    fn a_row_shows_how_long_ago_the_review_was_modified() {
        let mut e = entry("D1", None);
        let unknown = row_label(&e, 5, 6, None, false, None, None, false)
            .source()
            .to_string();
        e.modified = Some(chrono::Utc::now() - chrono::Duration::hours(3));
        let known = row_label(&e, 5, 6, None, false, None, None, false)
            .source()
            .to_string();
        assert!(unknown.contains("   -  Fix the thing"), "{unknown}");
        assert!(known.contains("  3h  Fix the thing"), "{known}");
    }

    #[test]
    fn a_fetching_row_shows_a_spinner_instead_of_the_workspace_icon() {
        let e = entry("D1", None);
        let plain = row_label(&e, 5, 6, None, false, None, None, false)
            .source()
            .to_string();
        let spin = Spin {
            frame: 0,
            cancelling: false,
        };
        let spinning = row_label(&e, 5, 6, None, false, None, Some(spin), false)
            .source()
            .to_string();
        assert!(spinning.contains(SPINNER_FRAMES[0]));
        assert!(!plain.contains(SPINNER_FRAMES[0]));
        assert_eq!(plain.chars().count(), spinning.chars().count());
    }

    #[test]
    fn a_review_missing_from_a_partial_workspace_is_marked() {
        let mut e = entry("D1", None);
        e.stack_id = Some("moz/D1".into());
        let fetched = row_label(&e, 5, 6, None, false, None, None, false)
            .source()
            .to_string();
        let missing = row_label(&e, 5, 6, None, false, None, None, true)
            .source()
            .to_string();
        assert!(fetched.contains('\u{2913}'));
        assert!(missing.contains('\u{2717}') && !missing.contains('\u{2913}'));
        assert_eq!(fetched.chars().count(), missing.chars().count());
    }

    #[tokio::test]
    async fn cancel_fetch_flags_only_a_review_that_is_being_fetched() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::dummy();
        siv.set_user_data(ctx_with_state(tmp.path(), vec![entry("D1", None)]));
        let key = ReviewKey::new("moz", "D1");
        let flag = Arc::new(AtomicBool::new(false));
        siv.user_data::<Ctx>().unwrap().fetching.insert(
            key.clone(),
            Fetch {
                cancelled: flag.clone(),
                frame: 0,
                waiting: None,
                deleting: false,
            },
        );

        cancel_fetch(&mut siv, &ReviewKey::new("moz", "D2"));
        assert!(!flag.load(Ordering::SeqCst));
        cancel_fetch(&mut siv, &key);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn h_and_l_move_between_dialog_buttons_without_touching_the_list() {
        use cursive::views::DialogFocus;

        let mut siv = cursive::dummy();
        let mut select = SelectView::<Row>::new();
        select.add_item("D1", Row::Entry(ReviewKey::new("moz", "D1")));
        select.add_item("D2", Row::Entry(ReviewKey::new("moz", "D2")));
        siv.add_layer(select.with_name("reviews"));
        siv.add_global_callback('j', |s| move_selection(s, true));
        siv.add_global_callback('l', |s| set_expanded(s, true));
        siv.add_layer(
            vim_keys(
                Dialog::text("x")
                    .button("No", |_| {})
                    .button("Yes", |_| {})
                    .button("Always", |_| {}),
            )
            .with_name("dlg"),
        );
        let focus = |siv: &mut Cursive| {
            siv.call_on_name("dlg", |v: &mut OnEventView<Dialog>| v.get_inner().focus())
                .unwrap()
        };

        siv.runner().refresh(); // lay the dialog out so its buttons have areas to move between
        assert_eq!(focus(&mut siv), DialogFocus::Button(0));
        siv.on_event(Event::Char('l'));
        assert_eq!(focus(&mut siv), DialogFocus::Button(1));
        siv.on_event(Event::Char('l'));
        assert_eq!(focus(&mut siv), DialogFocus::Button(2));
        siv.on_event(Event::Char('h'));
        assert_eq!(focus(&mut siv), DialogFocus::Button(1));

        // `j` must not reach the global callback and move the list underneath.
        siv.on_event(Event::Char('j'));
        assert!(matches!(selected_row(&mut siv), Row::Entry(k) if k.id == "D1"));
    }

    #[test]
    fn a_review_without_a_description_still_shows_its_title() {
        let mut e = entry("D1", None);
        e.description = Some("  \n".into());
        assert_eq!(
            description_lines(&e, 100),
            vec!["      Fix the thing", "      "]
        );
    }

    #[test]
    fn detail_lines_with_no_diff_stat_say_to_run_sync() {
        let e = entry("D1", None);
        let lines = detail_lines(&e);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("run `rq sync`"));
    }

    #[test]
    fn detail_lines_with_an_empty_diff_stat_say_no_changes() {
        let e = entry("D1", Some(""));
        let lines = detail_lines(&e);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("no changes"));
    }

    #[test]
    fn detail_lines_render_each_line_of_the_stored_diff_stat() {
        let e = entry(
            "D1",
            Some("a.rs | 1 +\nb.rs | 2 ++\n2 files changed, 3 insertions(+)"),
        );
        let lines = detail_lines(&e);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("a.rs | 1 +"));
        assert!(lines[1].contains("b.rs | 2 ++"));
        assert!(lines[2].contains("2 files changed"));
    }

    fn selected_row(siv: &mut Cursive) -> Row {
        (*siv
            .call_on_name("reviews", |v: &mut SelectView<Row>| v.selection())
            .flatten()
            .unwrap())
        .clone()
    }

    #[test]
    fn move_selection_skips_detail_rows_in_both_directions() {
        let mut siv = cursive::dummy();
        let entries = vec![
            entry("D1", Some("a.rs | 1 +\nb.rs | 2 ++")),
            entry("D2", None),
        ];
        let mut select = SelectView::<Row>::new();
        let expanded = ReviewKey::new("moz", "D1");
        for (label, row) in build_rows(
            &entries,
            5,
            6,
            &BTreeSet::from([expanded]),
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        ) {
            select.add_item(label, row);
        }
        siv.add_layer(select.with_name("reviews"));

        // Starts on D1's entry row; moving down must skip both of its detail lines and land
        // directly on D2, not stop partway through the diffstat.
        move_selection(&mut siv, true);
        assert!(matches!(selected_row(&mut siv), Row::Entry(k) if k.id == "D2"));

        // And back up, skipping the same detail lines in the other direction.
        move_selection(&mut siv, false);
        assert!(matches!(selected_row(&mut siv), Row::Entry(k) if k.id == "D1"));
    }

    #[test]
    fn move_selection_stops_at_the_last_row_even_if_it_is_a_detail_line() {
        let mut siv = cursive::dummy();
        let entries = vec![entry("D1", Some("a.rs | 1 +"))];
        let mut select = SelectView::<Row>::new();
        let expanded = ReviewKey::new("moz", "D1");
        for (label, row) in build_rows(
            &entries,
            5,
            6,
            &BTreeSet::from([expanded]),
            100,
            &Spinners::new(),
            &BTreeSet::new(),
        ) {
            select.add_item(label, row);
        }
        siv.add_layer(select.with_name("reviews"));

        move_selection(&mut siv, true); // land on the one detail row
        assert!(matches!(selected_row(&mut siv), Row::Detail(_)));

        // No review below it to skip forward to - must not hang looping at the boundary.
        move_selection(&mut siv, true);
        assert!(matches!(selected_row(&mut siv), Row::Detail(_)));
    }

    /// A `Ctx` whose `paths` point at a fresh tempdir seeded with `entries` in `state.json`, so
    /// `reload` (which `set_expanded` calls) has real, stable rows to rebuild the `reviews` view
    /// from instead of reading whatever's on the real machine's disk.
    fn ctx_with_state(tmp: &std::path::Path, entries: Vec<ReviewEntry>) -> Ctx {
        let paths = crate::paths::Paths::discover()
            .unwrap()
            .with_overrides(Some(tmp.join("data")));
        let mut state = crate::state::State::default();
        for e in entries {
            state.insert(e);
        }
        state.save(&paths.state_file()).unwrap();
        Ctx {
            paths,
            config: Config::default(),
            config_path: PathBuf::new(),
            sources: Arc::new(Vec::new()),
            handle: tokio::runtime::Handle::current(),
            all: true,
            sort: SortOrder::Id,
            syncing: None,
            expanded: BTreeSet::new(),
            pending_run: None,
            targets: Arc::new(target::resolve_with(&BTreeMap::new(), false).unwrap()),
            fetching: BTreeMap::new(),
        }
    }

    #[test]
    fn sync_summary_reports_changes_and_first_error() {
        let mut report = sync::SyncReport::default();
        assert_eq!(sync_summary(&report), "synced: no changes");
        report.added.push(ReviewKey::new("moz", "D1"));
        report.removed.push(ReviewKey::new("moz", "D2"));
        report.removed.push(ReviewKey::new("moz", "D3"));
        report.fetched.push(ReviewKey::new("moz", "D1"));
        assert_eq!(
            sync_summary(&report),
            "synced: 1 added, 1 fetched, 2 removed"
        );
        report
            .errors
            .push((ReviewKey::new("moz", "D4"), "boom".into()));
        report
            .source_errors
            .push(("moz".into(), "fetching queue: 429".into()));
        assert_eq!(
            sync_summary(&report),
            "synced: 1 added, 1 fetched, 2 removed (2 error(s); source `moz`: fetching queue: 429)"
        );
    }

    #[tokio::test]
    async fn set_expanded_is_directional_not_a_toggle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::dummy();
        siv.set_user_data(ctx_with_state(tmp.path(), vec![entry("D1", None)]));
        let mut select = SelectView::<Row>::new();
        select.add_item("D1", Row::Entry(ReviewKey::new("moz", "D1")));
        siv.add_layer(select.with_name("reviews"));

        // Pressing `l` twice must stay expanded, not toggle back to collapsed.
        set_expanded(&mut siv, true);
        set_expanded(&mut siv, true);
        assert!(
            siv.user_data::<Ctx>()
                .unwrap()
                .expanded
                .contains(&ReviewKey::new("moz", "D1"))
        );

        // Pressing `h` twice must stay collapsed.
        set_expanded(&mut siv, false);
        set_expanded(&mut siv, false);
        assert!(
            !siv.user_data::<Ctx>()
                .unwrap()
                .expanded
                .contains(&ReviewKey::new("moz", "D1"))
        );
    }

    #[tokio::test]
    async fn set_expanded_targets_whichever_review_owns_the_selected_row() {
        let tmp = tempfile::tempdir().unwrap();
        let mut siv = cursive::dummy();
        siv.set_user_data(ctx_with_state(
            tmp.path(),
            vec![entry("D1", Some("a.rs | 1 +")), entry("D2", None)],
        ));
        let mut select = SelectView::<Row>::new();
        // Selection starts on D1's lone detail line, not its entry row.
        select.add_item("D1", Row::Entry(ReviewKey::new("moz", "D1")));
        select.add_item("  a.rs | 1 +", Row::Detail(ReviewKey::new("moz", "D1")));
        select.add_item("D2", Row::Entry(ReviewKey::new("moz", "D2")));
        select.set_selection(1);
        siv.add_layer(select.with_name("reviews"));

        set_expanded(&mut siv, true);

        assert_eq!(
            siv.user_data::<Ctx>().unwrap().expanded,
            BTreeSet::from([ReviewKey::new("moz", "D1")]),
            "the detail row's owning key (D1) should be expanded, not D2"
        );
    }
}
