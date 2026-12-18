//! Mozilla's Phabricator, via the `moz-phab` CLI. Not a general-purpose Phabricator source -
//! see the module name. `moz-phab` is the tool every Mozilla contributor already uses to submit
//! and apply patches; delegating the actual checkout to it, rather than reimplementing diff
//! fetching and application ourselves, was a deliberate pivot after an earlier from-scratch
//! implementation turned out to duplicate work `moz-phab` already does more robustly. Everything
//! below the "Checkout" heading was verified empirically against the real, live Mozilla
//! Phabricator and a real `moz-phab` install (not just read from its source), specifically
//! because the earlier from-scratch approach had exactly this kind of thing wrong.
//!
//! Auth: POST form-encoded to `{url}/api/{method}` with `api.token=...`. Nested params flatten
//! to `constraints[members][0]=...` (see `flatten_params`). Token comes from, in order: config
//! `token`, `token_cmd`, then `~/.arcrc` (`hosts["{url}/api/"].token`, which `moz-phab` already
//! writes, so it usually works with no setup). The same resolved token is passed to `moz-phab`
//! itself via `MOZPHAB_PHABRICATOR_API_TOKEN`, so both halves always agree on identity rather
//! than `moz-phab` silently falling back to its own (possibly different) `~/.arcrc` lookup.
//!
//! Queue: `user.whoami` -> `project.search {constraints:{members:[me]}}` (my groups, unless
//! `include_groups` is off) -> `differential.revision.search {queryKey:"active",
//! attachments:{reviewers:true}}`, paginating on `cursor.after`. Bucketed locally (mirroring
//! Phabricator's own `DifferentialRevisionRequiredActionResultBucket`, which Conduit doesn't
//! expose - this part is transcribed from myqonly's real, working
//! `addon/services/phabricator-service.mjs`):
//! - skip if `fields.authorPHID` is me
//! - skip if my (or my group's) reviewer entry has `status == "resigned"`
//! - require `fields.status.value == "needs-review"`
//! - require a reviewer entry of mine (or a group I'm in) with status in
//!   `blocking|rejected|rejected-older|added|commented` (`accepted` is deliberately excluded -
//!   nothing left to do)
//!
//! Author PHIDs are resolved to usernames with one batched `user.search
//! {constraints:{phids:[...]}}` call over every distinct author in the page, rather than showing
//! raw PHIDs in `rq show`/`rq path`.
//!
//! Every per-revision Conduit lookup after the initial queue fetch is batched across *all*
//! actionable revisions rather than issued once per revision - a queue of N revisions used to cost
//! roughly `N + N * stack_depth` extra calls (one `diffusion.repository.search` per revision, plus
//! a `edge.search`/`differential.revision.search` pair per stack hop per revision), which is easy
//! to trip Phabricator's rate limit on. Now:
//! - Repos: one `diffusion.repository.search {constraints:{phids:[...]}}` over every distinct
//!   `repositoryPHID` among actionable revisions (`repo_refs_for`).
//! - Stacks: `resolve_stacks` walks every actionable revision's parent chain together, one
//!   `edge.search` + `differential.revision.search` pair per round covering every stack still in
//!   flight, instead of per revision. Parents that are themselves in the queue are followed
//!   without another lookup, so a round is only needed per ancestor *outside* the queue: a
//!   20-revision stack that's entirely in the queue costs one round, not twenty.
//! - Diffstats: `diff_stats_for` resolves every actionable revision's `diffPHID` through one
//!   batched `differential.diff.search` call, then fetches each resulting diff's raw text via
//!   `differential.getrawdiff` - unlike the above, this one *is* one call per revision, since
//!   `getrawdiff` has no batch form; see `diff_stats_for`'s own doc comment for why (and for why
//!   it's `getrawdiff`, not the more obvious-looking `differential.querydiffs`). Diffs are
//!   immutable, so results are cached by diff PHID and only new diffs are fetched.
//! - Rate limiting: a `429` makes every call for the next few minutes fail fast with
//!   `crate::source::RateLimited`, so a throttled sync stops instead of making more requests.
//!
//! `fetch_queue` fetches each `Review`'s diffstat itself (via `diff_stats_for`, above) rather than
//! `rq show`'s TUI fetching it lazily on expand, so the TUI never blocks on Conduit.
//!
//! `version` is the comma-joined *`dateModified`* of every revision in the stack (walked via
//! `edge.search`, same as before), not diff ids - `moz-phab` re-resolves the live diff/base
//! itself on every invocation regardless of what we pass it, so this only needs to answer "has
//! anything about this stack changed since we last synced," and `dateModified` answers that with
//! zero extra Conduit calls: the queue fetch returns it for revisions in the queue, and
//! `resolve_stacks`' own `differential.revision.search` calls return it for the rest.
//!
//! # Checkout
//!
//! `checkout_spec` returns `Checkout::ExternalCommand { program: "moz-phab", args: ["patch",
//! "D<id>", "--apply-to", "base", "--yes", "--no-branch"], env }`. `moz-phab patch` handles
//! everything the earlier implementation did by hand, and does it better:
//! - Walks the full dependency stack itself (confirmed live: patching a revision automatically
//!   discovered and applied its parent too, unprompted).
//! - Resolves the actual base commit itself, including a fallback our own `fields.refs`-based
//!   base lookup never had: if the recorded base isn't a public/landed commit (e.g. it belongs
//!   to another unlanded stack, or needs a git-cinnabar hg<->git translation), it walks forward
//!   to the latest landed ancestor and applies there instead ("Base revision ... is not public
//!   ... Applying the patch at ... instead" - observed live against `mozilla-central`).
//! - `--yes` fully suppresses its interactive "patch the full stack?" prompt.
//! - `--no-branch` stops it creating a git branch / jj bookmark for the patched stack: the `Vcs`
//!   backends already pin every head under `review-queue/<name>/*`, so an extra `phab-D<id>` ref
//!   would just be clutter (and on jj, a bookmark the user may later push by accident). Despite
//!   `moz-phab patch --help` calling it "Git only", its jj path honors it too; `--no-bookmark` is
//!   the hg-only one.
//! - Exits 1 on failure (a real patch-doesn't-apply case was observed live), leaving the
//!   workspace checked out at the resolved base with nothing applied - which is exactly the
//!   `Status::ApplyFailed` "leave it for inspection" contract the `Vcs` backends already have.
//!
//! **Requires `repository.callsign` in `.arcconfig`, not just `phabricator.uri`** - confirmed
//! live: `moz-phab patch` fails outright with "Failed to determine the Phabricator callsign for
//! this repository" without it, even though static analysis of `moz-phab`'s own source suggested
//! the callsign was only needed by `submit`. `checkout_spec` looks the callsign up itself
//! (`diffusion.repository.search`) and writes both fields to `.git/.arcconfig` - never the repo
//! root's own `.arcconfig`, which might be absent, tracked, or (as seen live in a real non-central
//! repo) present but missing the callsign. `.git/.arcconfig` is checked first and never touches
//! tracked working-tree content; every canonical repo here is colocated with a real `.git` by
//! construction (tool-managed clones always are; jj canonical repos always are too, by our own
//! design choice), so this path needs no per-VCS fallback.
//!
//! **Known limitation, not yet handled**: `moz-phab` defaults to the remote named `origin` and
//! warns ("Multiple remotes found. Defaulting to 'origin'.") if a repo has more than one. Every
//! tool-managed clone only ever has one remote, so this never bites the common path - but a
//! discovered workdir checkout with multiple/nonstandard remotes (common for Mozilla developers,
//! e.g. a `central`/`try` naming scheme instead of `origin`) may need `git.remote` set in their
//! own `~/.moz-phab-config`, which this tool doesn't configure on their behalf.
//!
//! Whether `moz-phab` itself is installed and runnable is never checked by this module - only
//! `checkout_spec`'s `ExternalCommand` actually shells out to it, and testing this module
//! shouldn't require `moz-phab` to be on `PATH`.
//!
//! `fetch_status`: `differential.revision.search {constraints:{ids:[...]}}`. `status.value` of
//! `published` (landed) or `abandoned` is `Lifecycle::Resolved`; a revision id not found in the
//! response at all is also treated as `Resolved`, so a review that's vanished (e.g. lost access)
//! doesn't linger forever.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::MozPhabConfig;
use crate::source::diffstat::{FileChange, format_diffstat};
use crate::source::identity::IdentityCache;
use crate::source::{
    Checkout, Lifecycle, Queue, RateLimited, RepoRef, Review, ReviewKey, ReviewKind, ReviewSource,
};

/// This source's hardcoded id-namespace prefix - see [`crate::state::ReviewKey`].
pub const NAME: &str = "phab";

/// How long after a 429 every `call` fails fast without touching the network. Long enough to
/// cover the rest of any sync; short enough that a long-running `rq show` recovers on its own.
const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(5 * 60);

pub struct MozPhabSource {
    cfg: MozPhabConfig,
    client: reqwest::Client,
    token: Option<String>,
    /// When the last 429 arrived; within `RATE_LIMIT_COOLDOWN` of it every `call` fails fast with
    /// `RateLimited` instead of hitting the network again.
    rate_limited_at: Mutex<Option<Instant>>,
    /// Diffstats keyed by diff PHID - see `diff_stats_for`. `None` disables caching.
    diffstat_cache: Option<PathBuf>,
    identity: IdentityCache,
}

impl MozPhabSource {
    pub async fn new(
        cfg: MozPhabConfig,
        diffstat_cache: Option<PathBuf>,
        identity: IdentityCache,
    ) -> Result<Self> {
        let token = resolve_token(&cfg).await?;
        Ok(Self {
            cfg,
            client: reqwest::Client::new(),
            token,
            rate_limited_at: Mutex::new(None),
            diffstat_cache,
            identity,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(cfg: MozPhabConfig, token: Option<String>) -> Self {
        Self {
            cfg,
            client: reqwest::Client::new(),
            token,
            rate_limited_at: Mutex::new(None),
            diffstat_cache: None,
            identity: IdentityCache::default(),
        }
    }

    /// My PHID, plus the groups I review for when `include_groups` is set. Cached on disk (see
    /// `identity`), keyed by `include_groups` too since it changes the answer. Not held in memory:
    /// the TUI keeps its sources for the whole session, and rereading the cache is what lets its
    /// TTL pick up a newly joined group.
    async fn me(&self) -> Result<Me> {
        let key = format!("{}#groups={}", self.cfg.url, self.cfg.include_groups);
        self.identity
            .get_or_lookup(&key, self.token.as_deref(), self.lookup_me())
            .await
    }

    async fn lookup_me(&self) -> Result<Me> {
        let who: WhoAmI = self.call("user.whoami", json!({})).await?;
        let mut phids = vec![who.phid.clone()];
        let mut group_names: HashMap<String, String> = HashMap::new();
        if self.cfg.include_groups {
            let projects: Vec<ProjectItem> = self
                .search_all(
                    "project.search",
                    json!({"constraints": {"members": [who.phid]}}),
                )
                .await?;
            for p in projects {
                group_names.insert(p.phid.clone(), p.fields.name);
                phids.push(p.phid);
            }
        }
        Ok(Me {
            phid: who.phid,
            user_name: who.user_name,
            phids,
            group_names,
        })
    }

    fn rate_limited_error() -> anyhow::Error {
        RateLimited {
            name: NAME.to_string(),
        }
        .into()
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        if self
            .rate_limited_at
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < RATE_LIMIT_COOLDOWN)
        {
            return Err(Self::rate_limited_error());
        }
        let token = self
            .token
            .as_ref()
            .context("moz-phab source has no token")?;
        let mut form = flatten_params(&params);
        form.push(("api.token".to_string(), token.clone()));

        let url = format!("{}/api/{method}", self.cfg.url.trim_end_matches('/'));
        let resp = self
            .client
            .post(&url)
            .form(&form)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            *self.rate_limited_at.lock().unwrap() = Some(Instant::now());
            return Err(Self::rate_limited_error());
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("POST {url} failed: {status} {body}");
        }

        let raw: ConduitEnvelope = resp
            .json()
            .await
            .with_context(|| format!("parsing response from {url}"))?;
        if let Some(code) = raw.error_code {
            bail!(
                "{method} failed ({code}): {}",
                raw.error_info.unwrap_or_default()
            );
        }
        serde_json::from_value(raw.result)
            .with_context(|| format!("parsing `result` from {method}"))
    }

    /// Fetch every page of a `*.search` method, following `cursor.after`.
    async fn search_all<T: DeserializeOwned>(
        &self,
        method: &str,
        mut params: Value,
    ) -> Result<Vec<T>> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..10 {
            if let Some(a) = &after {
                params["after"] = json!(a);
            }
            let page: SearchResult<T> = self.call(method, params.clone()).await?;
            let done = page.cursor.after.is_none();
            out.extend(page.data);
            if done {
                break;
            }
            after = page.cursor.after;
        }
        Ok(out)
    }

    /// Each seed's stack, keyed by the seed's `revision_id`: its open ancestors bottom-first,
    /// ending with the seed itself. Stops each chain at (and excludes) its first closed
    /// ancestor, whose content is already part of the base. Used only for `version` tracking
    /// now; `moz-phab patch` does its own, more capable stack walk for the actual checkout.
    ///
    /// Every chain still in flight is walked together, one `edge.search` +
    /// `differential.revision.search` pair per round, rather than one pair per stack. A parent
    /// that is itself a seed, or was already fetched for another chain, isn't looked up again,
    /// so a stack whose revisions are all in the queue resolves in one round however deep it
    /// is. See the module docs for why this matters.
    async fn resolve_stacks<'a>(
        &self,
        seeds: impl IntoIterator<Item = &'a RevisionItem>,
    ) -> Result<HashMap<u64, Vec<StackMember>>> {
        // Every revision looked up so far: `None` for one that's closed, or that the search
        // didn't return.
        let mut member_of: HashMap<String, Option<StackMember>> = HashMap::new();
        // `None` for a revision with no parent.
        let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
        let mut chains: HashMap<u64, Vec<StackMember>> = HashMap::new();
        for seed in seeds {
            member_of.insert(seed.phid.clone(), open_member(seed));
            chains.insert(seed.id, vec![StackMember::from(seed)]);
        }
        let mut in_flight: Vec<u64> = chains.keys().copied().collect();

        // Each round follows at least one more ancestor outside the queue, so this caps how
        // deep a stack can go. Cycles are stopped by `extend_chain` instead.
        for _ in 0..50 {
            let tips: BTreeSet<String> = in_flight
                .iter()
                .map(|id| chains[id].last().unwrap().revision_phid.clone())
                .collect();

            let unsearched: BTreeSet<String> = tips
                .iter()
                .filter(|phid| !parent_of.contains_key(*phid))
                .cloned()
                .collect();
            if !unsearched.is_empty() {
                let edges: Vec<EdgeItem> = self
                    .search_all(
                        "edge.search",
                        json!({"sourcePHIDs": unsearched, "types": ["revision.parent"]}),
                    )
                    .await?;
                let mut found: HashMap<String, String> = HashMap::new();
                for edge in edges {
                    found
                        .entry(edge.source_phid)
                        .or_insert(edge.destination_phid);
                }
                for phid in unsearched {
                    let parent = found.remove(&phid);
                    parent_of.insert(phid, parent);
                }
            }

            let unfetched: BTreeSet<String> = tips
                .iter()
                .filter_map(|phid| parent_of[phid].clone())
                .filter(|parent| !member_of.contains_key(parent))
                .collect();
            if !unfetched.is_empty() {
                let parents: Vec<RevisionItem> = self
                    .search_all(
                        "differential.revision.search",
                        json!({"constraints": {"phids": unfetched}}),
                    )
                    .await?;
                for phid in &unfetched {
                    member_of.insert(phid.clone(), None);
                }
                for parent in parents {
                    if unfetched.contains(&parent.phid) {
                        member_of.insert(parent.phid.clone(), open_member(&parent));
                    }
                }
            }

            in_flight.retain(|id| {
                let chain = chains.get_mut(id).unwrap();
                extend_chain(chain, &parent_of, &member_of) == ChainEnd::NeedsLookup
            });
            if in_flight.is_empty() {
                break;
            }
        }

        for chain in chains.values_mut() {
            chain.reverse();
        }
        Ok(chains)
    }

    /// Diffstat for every candidate with an active diff, keyed by revision id - fetched as part
    /// of the same `fetch_queue()` call that builds the `Review`s themselves, not lazily by the
    /// TUI. Best-effort: any failure just means affected revision(s) get no diffstat, never a
    /// failed queue fetch - except `RateLimited`, which is propagated so the whole source stops
    /// for this run.
    ///
    /// A diff (unlike a revision) is immutable, so stats are cached by diff PHID in
    /// `diffstat_cache` and only diffs not seen on a previous sync are fetched. Without this,
    /// every sync made one `getrawdiff` call per revision in the queue, which is enough to trip
    /// Phabricator's rate limiting. The cache is pruned to the current candidates on each write.
    ///
    /// `differential.querydiffs` (the obvious-looking Conduit call for this - a diff's per-file
    /// `changes` with line counts) doesn't work against Mozilla's Phabricator: it's missing from
    /// `moz-phab`'s own `IDEMPOTENT_CONDUIT_METHODS` allowlist, and unlike every other method this
    /// module calls, `moz-phab`'s source never uses it - confirmed by reading `mozphab/conduit.py`
    /// rather than by hitting the API live, since this tool has no Phabricator credentials of its
    /// own to test against. What `moz-phab patch` uses instead to get diff content is
    /// `differential.getrawdiff {diffID}` (a single diff id, not batchable) - a raw unified diff
    /// text, the same format `Checkout::Patches`' `Patch::diff` already is elsewhere in this
    /// codebase - which `parse_unified_diff` below turns into the same per-file stats
    /// `querydiffs` would have. Every candidate's `diffPHID` is still resolved to a numeric diff
    /// id via one batched `differential.diff.search` call first (that part *is* confirmed real,
    /// via `mozphab/conduit.py`'s `get_diffs`); only the raw-diff fetch itself is one call per
    /// revision, run sequentially (mirrors `moz-phab patch`'s own per-diff `getrawdiff` calls,
    /// just without its `ThreadPoolExecutor` concurrency).
    async fn diff_stats_for<'a>(
        &self,
        revisions: impl IntoIterator<Item = &'a RevisionItem>,
    ) -> Result<HashMap<u64, String>> {
        let phid_to_rev: HashMap<String, u64> = revisions
            .into_iter()
            .filter_map(|r| r.fields.diff_phid.clone().map(|phid| (phid, r.id)))
            .collect();

        let mut cache = self
            .diffstat_cache
            .as_deref()
            .and_then(|path| load_diffstat_cache(path).ok())
            .unwrap_or_default();
        // Saved even on failure, so a rate limit midway doesn't throw away what was fetched.
        let result = self
            .fetch_missing_diff_stats(&phid_to_rev, &mut cache)
            .await;
        cache.retain(|phid, _| phid_to_rev.contains_key(phid));
        if let Some(path) = &self.diffstat_cache
            && let Err(e) = save_diffstat_cache(path, &cache)
        {
            tracing::warn!("saving diffstat cache: {e:#}");
        }
        if let Err(e) = result
            && RateLimited::is(&e)
        {
            return Err(e);
        }

        Ok(cache
            .into_iter()
            .map(|(phid, stat)| (phid_to_rev[&phid], stat))
            .collect())
    }

    /// Add diffstats, keyed by diff PHID, to `cache` for every diff in `phid_to_rev` not already
    /// in it.
    async fn fetch_missing_diff_stats(
        &self,
        phid_to_rev: &HashMap<String, u64>,
        cache: &mut HashMap<String, String>,
    ) -> Result<()> {
        // Sorted for a deterministic request body, same as `author_phids`/`repo_phids` above.
        let phids: Vec<String> = phid_to_rev
            .keys()
            .filter(|phid| !cache.contains_key(*phid))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if phids.is_empty() {
            return Ok(());
        }
        let diffs: Vec<DiffItem> = self
            .search_all(
                "differential.diff.search",
                json!({"constraints": {"phids": phids}}),
            )
            .await?;
        for diff in diffs {
            if !phid_to_rev.contains_key(&diff.phid) {
                continue;
            }
            let raw = match self
                .call::<String>("differential.getrawdiff", json!({"diffID": diff.id}))
                .await
            {
                Ok(raw) => raw,
                Err(e) if RateLimited::is(&e) => return Err(e),
                // One revision's diff failing to fetch shouldn't cost the others.
                Err(_) => continue,
            };
            cache.insert(diff.phid, format_diffstat(&parse_unified_diff(&raw)));
        }
        Ok(())
    }

    #[cfg(test)]
    async fn resolve_stack(&self, revision_id: u64) -> Result<Vec<StackMember>> {
        let start: Vec<RevisionItem> = self
            .search_all(
                "differential.revision.search",
                json!({"constraints": {"ids": [revision_id]}}),
            )
            .await?;
        let start = start
            .into_iter()
            .next()
            .with_context(|| format!("revision D{revision_id} not found"))?;
        let mut chains = self.resolve_stacks([&start]).await?;
        Ok(chains.remove(&revision_id).unwrap_or_default())
    }

    /// Resolve author PHIDs to usernames for display (`rq show`/`rq path` show `moz-phab`-style
    /// usernames, not raw PHIDs). Falls back to the PHID itself for any that don't resolve,
    /// rather than failing the whole queue fetch over a display nicety.
    async fn resolve_usernames(&self, phids: &[String]) -> Result<HashMap<String, String>> {
        if phids.is_empty() {
            return Ok(HashMap::new());
        }
        let users: Vec<UserItem> = self
            .search_all("user.search", json!({"constraints": {"phids": phids}}))
            .await?;
        Ok(users
            .into_iter()
            .map(|u| (u.phid, u.fields.username))
            .collect())
    }

    /// One batched `diffusion.repository.search {constraints:{phids:[...]}}` over every distinct
    /// repo among the given phids, keyed by repo phid in the result - mirrors `resolve_usernames`.
    async fn repo_refs_for(&self, repository_phids: &[String]) -> Result<HashMap<String, RepoRef>> {
        if repository_phids.is_empty() {
            return Ok(HashMap::new());
        }
        let repos: Vec<RepoItem> = self
            .search_all(
                "diffusion.repository.search",
                json!({"constraints": {"phids": repository_phids}, "attachments": {"uris": true}}),
            )
            .await?;
        let mut out = HashMap::new();
        for repo in repos {
            let urls: Vec<String> = repo
                .attachments
                .and_then(|a| a.uris)
                .map(|u| {
                    u.uris
                        .into_iter()
                        .map(|item| item.fields.uri.effective)
                        .collect()
                })
                .unwrap_or_default();
            let display_name = repo.fields.short_name.unwrap_or_else(|| repo.phid.clone());
            // A missing `vcs` is treated as git, matching what rq assumed before reading it.
            let unsupported = match repo.fields.vcs.as_deref() {
                None | Some("git") => None,
                Some(vcs) => Some(format!(
                    "Phabricator repo `{display_name}` is a {} repository; rq only supports git",
                    match vcs {
                        "hg" => "Mercurial",
                        "svn" => "Subversion",
                        other => other,
                    }
                )),
            };
            // An unsupported repo is never cloned, so it needs no URIs - and failing here
            // would fail the whole queue fetch over one review.
            if urls.is_empty() && unsupported.is_none() {
                bail!("repository {} has no URIs", repo.phid);
            }
            out.insert(
                repo.phid,
                RepoRef {
                    urls,
                    display_name,
                    unsupported,
                },
            );
        }
        Ok(out)
    }

    /// Look up the revision's repo and write `.git/.arcconfig` in the canonical repo so
    /// `moz-phab` can find the right Phabricator instance/repo. See the module docs for why this
    /// is required (a live-verified correction to what `moz-phab`'s own source suggested) and why
    /// `.git/.arcconfig` specifically (checked first, never touches tracked content).
    async fn ensure_arcconfig(&self, canonical_repo: &Path, revision_id: u64) -> Result<()> {
        let revisions: Vec<RevisionItem> = self
            .search_all(
                "differential.revision.search",
                json!({"constraints": {"ids": [revision_id]}}),
            )
            .await?;
        let rev = revisions
            .into_iter()
            .next()
            .with_context(|| format!("revision D{revision_id} not found"))?;
        let repository_phid = rev
            .fields
            .repository_phid
            .with_context(|| format!("D{revision_id} has no repository attached"))?;

        let repos: Vec<RepoItem> = self
            .search_all(
                "diffusion.repository.search",
                json!({"constraints": {"phids": [repository_phid]}}),
            )
            .await?;
        let repo = repos
            .into_iter()
            .next()
            .with_context(|| format!("repository {repository_phid} not found"))?;
        let callsign = repo
            .fields
            .callsign
            .with_context(|| format!("repository {repository_phid} has no Phabricator callsign; moz-phab can't patch into it"))?;

        let git_dir = canonical_repo.join(".git");
        if !git_dir.is_dir() {
            bail!(
                "expected a colocated `.git` at {} for moz-phab to use",
                canonical_repo.display()
            );
        }
        let arcconfig_path = git_dir.join(".arcconfig");
        let contents = serde_json::to_string_pretty(
            &json!({"phabricator.uri": self.cfg.url, "repository.callsign": callsign}),
        )?;
        std::fs::write(&arcconfig_path, contents)
            .with_context(|| format!("writing {}", arcconfig_path.display()))?;
        Ok(())
    }
}

#[async_trait]
impl ReviewSource for MozPhabSource {
    fn name(&self) -> &str {
        NAME
    }

    async fn fetch_queue(&self) -> Result<Queue> {
        let Me {
            phid: my_phid,
            user_name,
            phids: mine_phids,
            group_names,
        } = &self.me().await?;

        let revisions: Vec<RevisionItem> = self
            .search_all(
                "differential.revision.search",
                json!({"queryKey": "active", "attachments": {"reviewers": true}}),
            )
            .await?;

        let author_phids: Vec<String> = revisions
            .iter()
            .map(|r| r.fields.author_phid.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let usernames = self.resolve_usernames(&author_phids).await?;

        // Filter down to actionable revisions before doing any per-revision Conduit lookups, then
        // batch those lookups (repos, stacks) across all of them at once - see the module docs.
        let mut candidates = Vec::new();
        for rev in revisions {
            let Some(kind) = bucket_revision(my_phid, mine_phids, group_names, &rev) else {
                continue;
            };
            let Some(repository_phid) = rev.fields.repository_phid.clone() else {
                continue; // no repo attached; nothing for us to check out
            };
            candidates.push((rev, kind, repository_phid));
        }

        let repo_phids: Vec<String> = candidates
            .iter()
            .map(|(_, _, phid)| phid.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let repos = self.repo_refs_for(&repo_phids).await?;

        let mut stacks = self
            .resolve_stacks(candidates.iter().map(|(rev, _, _)| rev))
            .await?;
        let diff_stats = self
            .diff_stats_for(candidates.iter().map(|(rev, _, _)| rev))
            .await?;

        let mut reviews = Vec::new();
        for (rev, kind, repository_phid) in &candidates {
            let repo = repos
                .get(repository_phid)
                .cloned()
                .with_context(|| format!("repository {repository_phid} not found"))?;
            let stack = stacks.remove(&rev.id).unwrap_or_default();
            // `stack` is bottom-first and ends with the revision itself.
            let ancestors: Vec<ReviewKey> = stack
                .iter()
                .filter(|m| m.revision_id != rev.id)
                .map(|m| ReviewKey::new(NAME, format!("D{}", m.revision_id)))
                .collect();
            let version = stack
                .iter()
                .map(|m| m.date_modified.to_string())
                .collect::<Vec<_>>()
                .join(",");

            reviews.push(Review {
                key: ReviewKey::new(NAME, format!("D{}", rev.id)),
                title: rev.fields.title.clone(),
                author: usernames
                    .get(&rev.fields.author_phid)
                    .cloned()
                    .unwrap_or_else(|| rev.fields.author_phid.clone()),
                url: format!("{}/D{}", self.cfg.url.trim_end_matches('/'), rev.id),
                repo,
                version,
                kind: kind.clone(),
                reviewer: Some(user_name.clone()).filter(|u| !u.is_empty()),
                diff_stat: diff_stats.get(&rev.id).cloned(),
                description: rev.fields.summary.clone(),
                modified: rev
                    .fields
                    .date_modified
                    .and_then(|t| chrono::DateTime::from_timestamp(t, 0)),
                ancestors,
            });
        }
        Ok(Queue {
            reviews,
            ..Default::default()
        })
    }

    async fn checkout_spec(&self, review: &Review, canonical_repo: &Path) -> Result<Checkout> {
        let revision_id = parse_id(&review.key.id)?;
        self.ensure_arcconfig(canonical_repo, revision_id).await?;

        let mut env = Vec::new();
        if let Some(token) = &self.token {
            env.push(("MOZPHAB_PHABRICATOR_API_TOKEN".to_string(), token.clone()));
        }
        Ok(Checkout::ExternalCommand {
            program: "moz-phab".to_string(),
            args: vec![
                "patch".to_string(),
                format!("D{revision_id}"),
                "--apply-to".to_string(),
                "base".to_string(),
                "--yes".to_string(),
                "--no-branch".to_string(),
            ],
            env,
        })
    }

    fn is_commit_for(&self, review: &ReviewKey, message: &str) -> bool {
        commit_message_is_for(message, &review.id)
    }

    async fn fetch_status(
        &self,
        ids: &[String],
    ) -> Result<Vec<(String, std::result::Result<Lifecycle, String>)>> {
        let numeric_ids: Vec<u64> = ids.iter().map(|s| parse_id(s)).collect::<Result<_>>()?;
        let revisions: Vec<RevisionItem> = self
            .search_all(
                "differential.revision.search",
                json!({"constraints": {"ids": numeric_ids}}),
            )
            .await?;
        let by_id: HashMap<u64, RevisionItem> = revisions.into_iter().map(|r| (r.id, r)).collect();

        let mut out = Vec::with_capacity(ids.len());
        for id_str in ids {
            let id = parse_id(id_str)?;
            let lifecycle = match by_id.get(&id) {
                Some(r) if is_closed(&r.fields.status.value) => Lifecycle::Resolved,
                Some(_) => Lifecycle::Open,
                // Vanished entirely (e.g. lost access) - don't track it forever.
                None => Lifecycle::Resolved,
            };
            out.push((id_str.clone(), Ok(lifecycle)));
        }
        Ok(out)
    }

    /// The same `bucket_revision` test `fetch_queue` applies, against just `ids`. A revision
    /// that's vanished, closed or no longer actionable for me is no longer requested.
    async fn fetch_requested(&self, ids: &[String]) -> Result<Vec<(String, bool)>> {
        let numeric_ids: Vec<u64> = ids.iter().map(|s| parse_id(s)).collect::<Result<_>>()?;
        let me = self.me().await?;
        let revisions: Vec<RevisionItem> = self
            .search_all(
                "differential.revision.search",
                json!({"constraints": {"ids": numeric_ids}, "attachments": {"reviewers": true}}),
            )
            .await?;
        let by_id: HashMap<u64, RevisionItem> = revisions.into_iter().map(|r| (r.id, r)).collect();
        ids.iter()
            .map(|id_str| {
                let requested = by_id.get(&parse_id(id_str)?).is_some_and(|rev| {
                    bucket_revision(&me.phid, &me.phids, &me.group_names, rev).is_some()
                });
                Ok((id_str.clone(), requested))
            })
            .collect()
    }
}

/// Who "me" is when deciding whether a revision is waiting on me - see `bucket_revision`.
#[derive(Serialize, Deserialize)]
struct Me {
    phid: String,
    /// Required (no `serde(default)`) so identities cached before it existed are looked up again.
    user_name: String,
    /// `[phid, ...my group phids]`.
    phids: Vec<String>,
    group_names: HashMap<String, String>,
}

fn load_diffstat_cache(path: &Path) -> Result<HashMap<String, String>> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Atomic write: temp file in the same directory, then rename over the target.
fn save_diffstat_cache(path: &Path, cache: &HashMap<String, String>) -> Result<()> {
    let dir = path
        .parent()
        .context("diffstat cache path has no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().unwrap().to_string_lossy()
    ));
    // BTreeMap for a stable on-disk order.
    let sorted: std::collections::BTreeMap<_, _> = cache.iter().collect();
    std::fs::write(&tmp, serde_json::to_string_pretty(&sorted)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

/// `moz-phab patch` leaves a `Differential Revision: https://.../D123` trailer in each commit
/// message it creates; `id` is `D123`.
fn commit_message_is_for(message: &str, id: &str) -> bool {
    message.lines().any(|line| {
        line.trim()
            .strip_prefix("Differential Revision:")
            .and_then(|url| url.trim().rsplit('/').next())
            == Some(id)
    })
}

fn is_closed(status: &str) -> bool {
    matches!(status, "published" | "abandoned")
}

fn is_actionable(status: &str) -> bool {
    matches!(
        status,
        "blocking" | "rejected" | "rejected-older" | "added" | "commented"
    )
}

/// The bucketing decision itself, pulled out of `fetch_queue` so it's directly unit-testable
/// without any network mocking - this is the part transcribed from myqonly's own
/// `_bucketRevisions`, and the highest-risk logic in this source (get it wrong and reviews
/// either go missing or show up when there's nothing to do).
///
/// `mine_phids` is `[my_phid, ...my group phids]`; `group_names` maps a group phid to its
/// display name, used only when the actionable match came from a group rather than me directly.
fn bucket_revision(
    my_phid: &str,
    mine_phids: &[String],
    group_names: &HashMap<String, String>,
    rev: &RevisionItem,
) -> Option<ReviewKind> {
    if rev.fields.author_phid == my_phid {
        return None;
    }
    let reviewers = rev
        .attachments
        .as_ref()
        .and_then(|a| a.reviewers.as_ref())?;
    let mine: Vec<&ReviewerEntry> = reviewers
        .reviewers
        .iter()
        .filter(|r| mine_phids.contains(&r.reviewer_phid))
        .collect();
    if mine.is_empty() || mine.iter().any(|r| r.status == "resigned") {
        return None;
    }
    if rev.fields.status.value != "needs-review" {
        return None;
    }
    // A direct request wins over a group one: it's the more specific reason you're reviewing.
    let actionable = || mine.iter().filter(|r| is_actionable(&r.status));
    let matched = actionable()
        .find(|r| r.reviewer_phid == my_phid)
        .or_else(|| actionable().next())?;
    Some(if matched.reviewer_phid == my_phid {
        ReviewKind::Direct
    } else {
        ReviewKind::Group(
            group_names
                .get(&matched.reviewer_phid)
                .cloned()
                .unwrap_or_else(|| matched.reviewer_phid.clone()),
        )
    })
}

/// `token`, then `token_cmd`, then `~/.arcrc` (`hosts["{url}/api/"].token`).
async fn resolve_token(cfg: &MozPhabConfig) -> Result<Option<String>> {
    if let Some(t) = &cfg.token {
        return Ok(Some(t.clone()));
    }
    if let Some(cmd) = &cfg.token_cmd {
        let out = tokio::process::Command::from(crate::command::command_line(cmd))
            .output()
            .await
            .with_context(|| format!("running token_cmd `{cmd}`"))?;
        if !out.status.success() {
            bail!(
                "token_cmd `{cmd}` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !token.is_empty() {
            return Ok(Some(token));
        }
    }
    if let Some(base_dirs) = directories::BaseDirs::new() {
        // moz-phab keeps it in %APPDATA% on Windows.
        #[cfg(windows)]
        let arcrc_path = base_dirs.config_dir().join(".arcrc");
        #[cfg(not(windows))]
        let arcrc_path = base_dirs.home_dir().join(".arcrc");
        if let Ok(text) = std::fs::read_to_string(&arcrc_path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
        {
            let key = format!("{}/api/", cfg.url.trim_end_matches('/'));
            if let Some(token) = value
                .get("hosts")
                .and_then(|h| h.get(&key))
                .and_then(|h| h.get("token"))
                .and_then(|t| t.as_str())
            {
                return Ok(Some(token.to_string()));
            }
        }
    }
    Ok(None)
}

/// `"D12345"` -> `12345`.
fn parse_id(id: &str) -> Result<u64> {
    id.strip_prefix('D')
        .with_context(|| format!("bad moz-phab review id `{id}`"))?
        .parse()
        .with_context(|| format!("bad moz-phab review id `{id}`"))
}

/// Flatten a JSON object into Conduit's bracket-notation form fields, e.g.
/// `{"constraints": {"members": ["X"]}}` -> `[("constraints[members][0]", "X")]`.
fn flatten_params(value: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Value::Object(map) = value {
        for (k, v) in map {
            flatten_into(k, v, &mut out);
        }
    }
    out
}

fn flatten_into(prefix: &str, value: &Value, out: &mut Vec<(String, String)>) {
    match value {
        Value::Null => {}
        Value::Bool(b) => out.push((prefix.to_string(), b.to_string())),
        Value::Number(n) => out.push((prefix.to_string(), n.to_string())),
        Value::String(s) => out.push((prefix.to_string(), s.clone())),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                flatten_into(&format!("{prefix}[{i}]"), item, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                flatten_into(&format!("{prefix}[{k}]"), v, out);
            }
        }
    }
}

#[derive(Clone)]
struct StackMember {
    revision_id: u64,
    revision_phid: String,
    date_modified: i64,
}

impl From<&RevisionItem> for StackMember {
    fn from(rev: &RevisionItem) -> Self {
        StackMember {
            revision_id: rev.id,
            revision_phid: rev.phid.clone(),
            date_modified: rev.fields.date_modified.unwrap_or(0),
        }
    }
}

/// `rev` as a stack member, or `None` if it's closed and so already part of the base.
fn open_member(rev: &RevisionItem) -> Option<StackMember> {
    (!is_closed(&rev.fields.status.value)).then(|| StackMember::from(rev))
}

#[derive(Debug, PartialEq)]
enum ChainEnd {
    /// At the root, or at a missing, closed or repeated parent.
    Complete,
    /// At a parent edge or revision that hasn't been looked up yet.
    NeedsLookup,
}

/// Walk `chain` up through the parents looked up so far, as far as they go.
fn extend_chain(
    chain: &mut Vec<StackMember>,
    parent_of: &HashMap<String, Option<String>>,
    member_of: &HashMap<String, Option<StackMember>>,
) -> ChainEnd {
    loop {
        let tip = &chain.last().unwrap().revision_phid;
        let parent = match parent_of.get(tip) {
            None => return ChainEnd::NeedsLookup,
            Some(None) => return ChainEnd::Complete,
            Some(Some(parent)) => parent,
        };
        let member = match member_of.get(parent) {
            None => return ChainEnd::NeedsLookup,
            Some(None) => return ChainEnd::Complete,
            Some(Some(member)) => member,
        };
        if chain
            .iter()
            .any(|m| m.revision_phid == member.revision_phid)
        {
            return ChainEnd::Complete;
        }
        chain.push(member.clone());
    }
}

#[derive(Deserialize)]
struct ConduitEnvelope {
    result: Value,
    error_code: Option<String>,
    error_info: Option<String>,
}

#[derive(Deserialize)]
struct SearchResult<T> {
    data: Vec<T>,
    cursor: SearchCursor,
}

#[derive(Deserialize)]
struct SearchCursor {
    after: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WhoAmI {
    phid: String,
    #[serde(rename = "userName", default)]
    user_name: String,
}

#[derive(Deserialize)]
struct ProjectItem {
    phid: String,
    fields: ProjectFields,
}

#[derive(Deserialize)]
struct ProjectFields {
    name: String,
}

#[derive(Deserialize)]
struct UserItem {
    phid: String,
    fields: UserFields,
}

#[derive(Deserialize)]
struct UserFields {
    username: String,
}

#[derive(Deserialize)]
struct RevisionItem {
    id: u64,
    phid: String,
    fields: RevisionFields,
    attachments: Option<RevisionAttachments>,
}

#[derive(Deserialize)]
struct RevisionFields {
    title: String,
    #[serde(rename = "authorPHID")]
    author_phid: String,
    status: StatusField,
    #[serde(rename = "repositoryPHID")]
    repository_phid: Option<String>,
    #[serde(rename = "dateModified")]
    date_modified: Option<i64>,
    #[serde(rename = "diffPHID")]
    diff_phid: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Deserialize)]
struct StatusField {
    value: String,
}

#[derive(Deserialize)]
struct RevisionAttachments {
    reviewers: Option<ReviewersAttachment>,
}

#[derive(Deserialize)]
struct ReviewersAttachment {
    reviewers: Vec<ReviewerEntry>,
}

#[derive(Deserialize)]
struct ReviewerEntry {
    #[serde(rename = "reviewerPHID")]
    reviewer_phid: String,
    status: String,
}

#[derive(Deserialize)]
struct EdgeItem {
    #[serde(rename = "sourcePHID")]
    source_phid: String,
    #[serde(rename = "destinationPHID")]
    destination_phid: String,
}

/// A `differential.diff.search` result - `id` is what `differential.getrawdiff` (which takes a
/// diff id, not a PHID) needs; `phid` maps a result back to the revision that requested it, since
/// `diff_stats_for` batches this search across every candidate's `diffPHID` at once.
#[derive(Deserialize)]
struct DiffItem {
    id: u64,
    phid: String,
}

/// Per-file `+`/`-` counts from a unified diff's raw text - the same format `Checkout::Patches`'
/// `Patch::diff` field already is elsewhere in this codebase (applied via `git apply`/`patch
/// -p1`), so this is a safe assumption for whatever `differential.getrawdiff` hands back. Only
/// lines within a hunk that start with `+`/`-` count, not the `+++`/`---` file headers. A rename
/// with no content change still gets a zero-count entry (from `diff --git` starting a new
/// section) so it's at least listed.
fn parse_unified_diff(diff: &str) -> Vec<FileChange> {
    let mut changes = Vec::new();
    let mut current: Option<FileChange> = None;

    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            if let Some(c) = current.take() {
                changes.push(c);
            }
            let path = rest
                .rsplit_once(" b/")
                .map_or(rest, |(_, new_path)| new_path)
                .to_string();
            current = Some(FileChange {
                path,
                additions: 0,
                deletions: 0,
            });
        } else if line.starts_with("+++") || line.starts_with("---") {
            continue; // file headers, not hunk content
        } else if let Some(c) = current.as_mut() {
            if line.starts_with('+') {
                c.additions += 1;
            } else if line.starts_with('-') {
                c.deletions += 1;
            }
        }
    }
    if let Some(c) = current.take() {
        changes.push(c);
    }
    changes
}

#[derive(Deserialize)]
struct RepoItem {
    phid: String,
    fields: RepoFields,
    attachments: Option<RepoAttachments>,
}

#[derive(Deserialize)]
struct RepoFields {
    #[serde(rename = "shortName")]
    short_name: Option<String>,
    callsign: Option<String>,
    /// `git`, `hg` or `svn`.
    vcs: Option<String>,
}

#[derive(Deserialize)]
struct RepoAttachments {
    uris: Option<UrisAttachment>,
}

#[derive(Deserialize)]
struct UrisAttachment {
    uris: Vec<UriItem>,
}

#[derive(Deserialize)]
struct UriItem {
    fields: UriItemFields,
}

#[derive(Deserialize)]
struct UriItemFields {
    uri: UriValue,
}

#[derive(Deserialize)]
struct UriValue {
    effective: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ME: &str = "PHID-USER-me";
    const GROUP: &str = "PHID-PROJ-reviewers";

    fn cfg(url: &str) -> MozPhabConfig {
        MozPhabConfig {
            url: url.into(),
            token: Some("t".into()),
            token_cmd: None,
            include_groups: true,
        }
    }

    fn revision(author: &str, status: &str, reviewers: Vec<(&str, &str)>) -> RevisionItem {
        RevisionItem {
            id: 1,
            phid: "PHID-DREV-1".into(),
            fields: RevisionFields {
                title: "Fix the thing".into(),
                author_phid: author.into(),
                status: StatusField {
                    value: status.into(),
                },
                repository_phid: Some("PHID-REPO-1".into()),
                date_modified: Some(1700000000),
                diff_phid: None,
                summary: None,
            },
            attachments: Some(RevisionAttachments {
                reviewers: Some(ReviewersAttachment {
                    reviewers: reviewers
                        .into_iter()
                        .map(|(phid, status)| ReviewerEntry {
                            reviewer_phid: phid.into(),
                            status: status.into(),
                        })
                        .collect(),
                }),
            }),
        }
    }

    fn mine() -> Vec<String> {
        vec![ME.to_string(), GROUP.to_string()]
    }

    fn groups() -> HashMap<String, String> {
        HashMap::from([(GROUP.to_string(), "reviewers".to_string())])
    }

    #[test]
    fn flatten_params_produces_bracket_notation() {
        let params = json!({
            "queryKey": "active",
            "constraints": {"members": ["PHID-1"], "ids": [1, 2]},
            "attachments": {"reviewers": true},
        });
        let pairs = flatten_params(&params);
        assert!(pairs.contains(&("queryKey".to_string(), "active".to_string())));
        assert!(pairs.contains(&("constraints[members][0]".to_string(), "PHID-1".to_string())));
        assert!(pairs.contains(&("constraints[ids][0]".to_string(), "1".to_string())));
        assert!(pairs.contains(&("constraints[ids][1]".to_string(), "2".to_string())));
        assert!(pairs.contains(&("attachments[reviewers]".to_string(), "true".to_string())));
    }

    #[test]
    fn parse_id_round_trip() {
        assert_eq!(parse_id("D12345").unwrap(), 12345);
        assert!(parse_id("12345").is_err());
        assert!(parse_id("Dabc").is_err());
    }

    #[test]
    fn bucket_skips_own_revision() {
        let rev = revision(ME, "needs-review", vec![("PHID-USER-other", "added")]);
        assert_eq!(bucket_revision(ME, &mine(), &groups(), &rev), None);
    }

    #[test]
    fn bucket_skips_when_resigned() {
        let rev = revision("PHID-USER-author", "needs-review", vec![(ME, "resigned")]);
        assert_eq!(bucket_revision(ME, &mine(), &groups(), &rev), None);
    }

    #[test]
    fn bucket_skips_non_needs_review_status() {
        let rev = revision("PHID-USER-author", "changes-planned", vec![(ME, "added")]);
        assert_eq!(bucket_revision(ME, &mine(), &groups(), &rev), None);
    }

    #[test]
    fn bucket_excludes_accepted() {
        let rev = revision("PHID-USER-author", "needs-review", vec![(ME, "accepted")]);
        assert_eq!(
            bucket_revision(ME, &mine(), &groups(), &rev),
            None,
            "accepted has nothing left to do"
        );
    }

    #[test]
    fn bucket_skips_when_no_reviewer_entry_of_mine() {
        let rev = revision(
            "PHID-USER-author",
            "needs-review",
            vec![("PHID-USER-other", "added")],
        );
        assert_eq!(bucket_revision(ME, &mine(), &groups(), &rev), None);
    }

    #[test]
    fn bucket_includes_all_actionable_statuses_direct() {
        for status in [
            "blocking",
            "rejected",
            "rejected-older",
            "added",
            "commented",
        ] {
            let rev = revision("PHID-USER-author", "needs-review", vec![(ME, status)]);
            assert_eq!(
                bucket_revision(ME, &mine(), &groups(), &rev),
                Some(ReviewKind::Direct),
                "status `{status}` should be actionable"
            );
        }
    }

    #[test]
    fn bucket_includes_group_match_with_group_name() {
        let rev = revision("PHID-USER-author", "needs-review", vec![(GROUP, "added")]);
        assert_eq!(
            bucket_revision(ME, &mine(), &groups(), &rev),
            Some(ReviewKind::Group("reviewers".to_string()))
        );
    }

    #[test]
    fn bucket_prefers_direct_over_group_match() {
        let rev = revision(
            "PHID-USER-author",
            "needs-review",
            vec![(GROUP, "added"), (ME, "added")],
        );
        assert_eq!(
            bucket_revision(ME, &mine(), &groups(), &rev),
            Some(ReviewKind::Direct)
        );
    }

    #[test]
    fn bucket_ignores_group_match_when_groups_not_passed() {
        // Simulates `include_groups = false`: caller only passes `[my_phid]` as `mine_phids`.
        let rev = revision("PHID-USER-author", "needs-review", vec![(GROUP, "added")]);
        assert_eq!(
            bucket_revision(ME, &[ME.to_string()], &groups(), &rev),
            None
        );
    }

    #[test]
    fn bucket_skips_when_no_reviewers_attachment() {
        let mut rev = revision("PHID-USER-author", "needs-review", vec![(ME, "added")]);
        rev.attachments = None;
        assert_eq!(bucket_revision(ME, &mine(), &groups(), &rev), None);
    }

    fn search_response(items: &[Value]) -> Value {
        json!({"result": {"data": items, "cursor": {"after": null}}, "error_code": null, "error_info": null})
    }

    fn call_response(result: Value) -> Value {
        json!({"result": result, "error_code": null, "error_info": null})
    }

    #[tokio::test]
    async fn fetch_requested_applies_the_queue_bucketing_to_the_given_ids() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/user.whoami"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(call_response(json!({"phid": ME, "userName": "ahal"}))),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/project.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
            .mount(&server)
            .await;
        let rev = |id: u64, status: &str, mine: &str| {
            json!({
                "id": id, "phid": format!("PHID-DREV-{id}"),
                "fields": {"title": "x", "authorPHID": "PHID-USER-other", "status": {"value": status}, "repositoryPHID": "PHID-REPO-1", "dateModified": 1},
                "attachments": {"reviewers": {"reviewers": [{"reviewerPHID": ME, "status": mine}]}},
            })
        };
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("constraints%5Bids%5D"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                rev(1, "needs-review", "added"),
                rev(2, "needs-review", "accepted"),
                rev(3, "published", "added"),
            ])))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let ids: Vec<String> = ["D1", "D2", "D3", "D4"].map(String::from).into();
        let requested = src.fetch_requested(&ids).await.unwrap();

        assert_eq!(
            requested,
            [
                ("D1".to_string(), true),
                ("D2".to_string(), false),
                ("D3".to_string(), false),
                ("D4".to_string(), false),
            ]
        );
    }

    #[tokio::test]
    async fn fetch_status_maps_statuses_and_missing_ids() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"id": 1, "phid": "PHID-DREV-1", "fields": {"title": "x", "authorPHID": "a", "status": {"value": "published"}, "repositoryPHID": null, "dateModified": 1}}),
                json!({"id": 2, "phid": "PHID-DREV-2", "fields": {"title": "x", "authorPHID": "a", "status": {"value": "needs-review"}, "repositoryPHID": null, "dateModified": 1}}),
                json!({"id": 3, "phid": "PHID-DREV-3", "fields": {"title": "x", "authorPHID": "a", "status": {"value": "abandoned"}, "repositoryPHID": null, "dateModified": 1}}),
            ])))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let ids = vec![
            "D1".to_string(),
            "D2".to_string(),
            "D3".to_string(),
            "D4".to_string(),
        ];
        let statuses = src.fetch_status(&ids).await.unwrap();

        assert_eq!(statuses[0], ("D1".to_string(), Ok(Lifecycle::Resolved)));
        assert_eq!(statuses[1], ("D2".to_string(), Ok(Lifecycle::Open)));
        assert_eq!(statuses[2], ("D3".to_string(), Ok(Lifecycle::Resolved)));
        assert_eq!(
            statuses[3],
            ("D4".to_string(), Ok(Lifecycle::Resolved)),
            "an id missing from the response should count as resolved"
        );
    }

    #[tokio::test]
    async fn call_fails_fast_after_a_rate_limit() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/user.whoami"))
            .respond_with(ResponseTemplate::new(429))
            .expect(1)
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        for _ in 0..2 {
            let err = src
                .call::<WhoAmI>("user.whoami", json!({}))
                .await
                .unwrap_err();
            assert!(RateLimited::is(&err), "{err:#}");
        }
    }

    #[tokio::test]
    async fn call_surfaces_conduit_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/user.whoami"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": null, "error_code": "ERR-INVALID-AUTH", "error_info": "Bad token",
            })))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let err = src
            .call::<WhoAmI>("user.whoami", json!({}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("ERR-INVALID-AUTH"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn resolve_stack_stops_at_a_closed_ancestor() {
        let server = MockServer::start().await;
        // D2 (the review we're checking out) depends on D1, which has already landed.
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("constraints%5Bids%5D%5B0%5D=2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "id": 2, "phid": "PHID-DREV-2", "fields": {"title": "child", "authorPHID": "a", "status": {"value": "needs-review"}, "repositoryPHID": null, "dateModified": 200},
            })])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"sourcePHID": "PHID-DREV-2", "destinationPHID": "PHID-DREV-1"}),
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("constraints%5Bphids%5D%5B0%5D=PHID-DREV-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "id": 1, "phid": "PHID-DREV-1", "fields": {"title": "parent", "authorPHID": "a", "status": {"value": "published"}, "repositoryPHID": null, "dateModified": 100},
            })])))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let stack = src.resolve_stack(2).await.unwrap();

        assert_eq!(
            stack.len(),
            1,
            "the landed parent must not be included in the stack"
        );
        assert_eq!(stack[0].revision_id, 2);
        assert_eq!(stack[0].date_modified, 200);
    }

    fn revision_json(id: u64, status: &str) -> Value {
        json!({
            "id": id, "phid": format!("PHID-DREV-{id}"),
            "fields": {"title": format!("D{id}"), "authorPHID": "a", "status": {"value": status}, "repositoryPHID": null, "dateModified": id},
        })
    }

    fn revision_item(id: u64, status: &str) -> RevisionItem {
        serde_json::from_value(revision_json(id, status)).unwrap()
    }

    /// A stack whose revisions are all being resolved must take one `edge.search`, however deep
    /// it is, plus one `differential.revision.search` for the parent below it. Nothing returns
    /// D1-D3 from a search, so a walk that looks them up again ends their stacks early.
    #[tokio::test]
    async fn resolve_stacks_follows_parents_among_the_seeds_without_more_lookups() {
        let server = MockServer::start().await;
        // D4 -> D3 -> D2 -> D1 -> D0, where D0 has landed.
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(
                &(1..=4)
                    .map(|id| {
                        json!({"sourcePHID": format!("PHID-DREV-{id}"), "destinationPHID": format!("PHID-DREV-{}", id - 1)})
                    })
                    .collect::<Vec<_>>(),
            )))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("constraints%5Bphids%5D%5B0%5D=PHID-DREV-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "id": 0, "phid": "PHID-DREV-0", "fields": {"title": "D0", "authorPHID": "a", "status": {"value": "published"}, "repositoryPHID": null, "dateModified": 0},
            })])))
            .expect(1)
            .mount(&server)
            .await;

        let seeds: Vec<RevisionItem> = (1..=4)
            .map(|id| revision_item(id, "needs-review"))
            .collect();
        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let stacks = src.resolve_stacks(&seeds).await.unwrap();

        for id in 1..=4 {
            let ids: Vec<u64> = stacks[&id].iter().map(|m| m.revision_id).collect();
            assert_eq!(ids, (1..=id).collect::<Vec<_>>(), "stack of D{id}");
        }
    }

    /// A stack that leaves the queue and comes back into it: the parents found while walking up
    /// from D5 are already known from D3's and D1's own walks, so only the revisions outside the
    /// queue are looked up.
    #[tokio::test]
    async fn resolve_stacks_follows_parents_outside_the_queue_back_into_it() {
        let server = MockServer::start().await;
        let edge = |source: u64, destination: u64| json!({"sourcePHID": format!("PHID-DREV-{source}"), "destinationPHID": format!("PHID-DREV-{destination}")});
        // D5 -> D4 -> D3 -> D2 -> D1 -> D0, where D5, D3 and D1 are in the queue, and D0 has
        // landed.
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .and(body_string_contains("sourcePHIDs%5B0%5D=PHID-DREV-1"))
            .and(body_string_contains("sourcePHIDs%5B1%5D=PHID-DREV-3"))
            .and(body_string_contains("sourcePHIDs%5B2%5D=PHID-DREV-5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                edge(1, 0),
                edge(3, 2),
                edge(5, 4),
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains(
                "constraints%5Bphids%5D%5B0%5D=PHID-DREV-0",
            ))
            .and(body_string_contains(
                "constraints%5Bphids%5D%5B1%5D=PHID-DREV-2",
            ))
            .and(body_string_contains(
                "constraints%5Bphids%5D%5B2%5D=PHID-DREV-4",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                revision_json(0, "published"),
                revision_json(2, "needs-review"),
                revision_json(4, "needs-review"),
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .and(body_string_contains("sourcePHIDs%5B0%5D=PHID-DREV-2"))
            .and(body_string_contains("sourcePHIDs%5B1%5D=PHID-DREV-4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(search_response(&[edge(2, 1), edge(4, 3)])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let seeds: Vec<RevisionItem> = [1, 3, 5]
            .into_iter()
            .map(|id| revision_item(id, "needs-review"))
            .collect();
        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let stacks = src.resolve_stacks(&seeds).await.unwrap();

        for id in [1, 3, 5] {
            let ids: Vec<u64> = stacks[&id].iter().map(|m| m.revision_id).collect();
            assert_eq!(ids, (1..=id).collect::<Vec<_>>(), "stack of D{id}");
        }
    }

    /// Run `fetch_queue` against a mock queue holding one revision, D1, in the repo `repo` (a
    /// `diffusion.repository.search` item for `PHID-REPO-1`), and return its single review.
    async fn fetch_single_review(repo: Value) -> Review {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/user.whoami"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(call_response(json!({"phid": ME, "userName": "ahal"}))),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/project.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("queryKey=active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "id": 1, "phid": "PHID-DREV-1",
                "fields": {"title": "Fix the thing", "authorPHID": "PHID-USER-other", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 1700000000},
                "attachments": {"reviewers": {"reviewers": [{"reviewerPHID": ME, "status": "added"}]}},
            })])))
            .mount(&server)
            .await;
        // resolve_stacks: no parent edge for D1's stack.
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/diffusion.repository.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[repo])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/user.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"phid": "PHID-USER-other", "fields": {"username": "alice"}}),
            ])))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let mut reviews = src.fetch_queue().await.unwrap().reviews;
        assert_eq!(reviews.len(), 1);
        reviews.remove(0)
    }

    #[tokio::test]
    async fn fetch_queue_end_to_end() {
        let r = &fetch_single_review(json!({
            "phid": "PHID-REPO-1", "fields": {"shortName": "proj", "callsign": "PROJ", "vcs": "git"},
            "attachments": {"uris": {"uris": [{"fields": {"uri": {"effective": "https://phab.example.com/source/proj.git"}}}]}},
        }))
        .await;

        assert_eq!(r.key, ReviewKey::new("phab", "D1"));
        assert_eq!(r.title, "Fix the thing");
        assert_eq!(
            r.author, "alice",
            "author PHID should resolve to a username"
        );
        assert_eq!(r.version, "1700000000");
        assert_eq!(r.kind, ReviewKind::Direct);
        assert_eq!(r.reviewer.as_deref(), Some("ahal"));
        assert_eq!(
            r.repo.urls,
            vec!["https://phab.example.com/source/proj.git".to_string()]
        );
        assert_eq!(r.repo.unsupported, None);
    }

    /// A revision in a Mercurial repo (e.g. the legacy hg `mozilla-central`) stays in the queue
    /// but is marked unsupported, since `git clone`-ing its hg URLs can never succeed.
    #[tokio::test]
    async fn fetch_queue_marks_hg_repos_unsupported() {
        let r = fetch_single_review(json!({
            "phid": "PHID-REPO-1", "fields": {"shortName": "mozilla-central", "callsign": "MOZILLACENTRAL", "vcs": "hg"},
            "attachments": {"uris": {"uris": [{"fields": {"uri": {"effective": "https://hg.mozilla.org/mozilla-central"}}}]}},
        }))
        .await;

        assert_eq!(r.key, ReviewKey::new("phab", "D1"));
        let reason = r.repo.unsupported.expect("hg repo should be unsupported");
        assert!(reason.contains("mozilla-central"), "{reason}");
        assert!(reason.contains("Mercurial"), "{reason}");
    }

    /// An unsupported repo with no URIs must not fail the whole queue fetch.
    #[tokio::test]
    async fn fetch_queue_tolerates_unsupported_repo_without_uris() {
        let r = fetch_single_review(json!({
            "phid": "PHID-REPO-1", "fields": {"shortName": "legacy", "vcs": "svn"},
        }))
        .await;

        assert!(r.repo.urls.is_empty());
        assert!(r.repo.unsupported.is_some());
    }

    /// Regression guard for the N+1 pattern that used to trip Phabricator's rate limit: two
    /// actionable revisions sharing a repo and each with a one-level-deep stack must resolve with
    /// exactly one `diffusion.repository.search` and one `edge.search` call between them, not one
    /// each. `.expect(1)` fails the test (on `MockServer` teardown) if either is called twice.
    #[tokio::test]
    async fn fetch_queue_batches_repo_and_stack_lookups_across_revisions() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/user.whoami"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(call_response(json!({"phid": ME, "userName": "ahal"}))),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/project.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("queryKey=active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({
                    "id": 1, "phid": "PHID-DREV-1",
                    "fields": {"title": "D1", "authorPHID": "PHID-USER-other", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 1},
                    "attachments": {"reviewers": {"reviewers": [{"reviewerPHID": ME, "status": "added"}]}},
                }),
                json!({
                    "id": 2, "phid": "PHID-DREV-2",
                    "fields": {"title": "D2", "authorPHID": "PHID-USER-other", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 2},
                    "attachments": {"reviewers": {"reviewers": [{"reviewerPHID": ME, "status": "added"}]}},
                }),
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/diffusion.repository.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "phid": "PHID-REPO-1", "fields": {"shortName": "proj", "callsign": "PROJ"},
                "attachments": {"uris": {"uris": [{"fields": {"uri": {"effective": "https://phab.example.com/source/proj.git"}}}]}},
            })])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/user.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"phid": "PHID-USER-other", "fields": {"username": "alice"}}),
            ])))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let mut reviews = src.fetch_queue().await.unwrap().reviews;
        reviews.sort_by(|a, b| a.key.id.cmp(&b.key.id));

        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0].key, ReviewKey::new("phab", "D1"));
        assert_eq!(reviews[1].key, ReviewKey::new("phab", "D2"));
        for r in &reviews {
            assert_eq!(
                r.repo.urls,
                vec!["https://phab.example.com/source/proj.git".to_string()]
            );
        }
    }

    #[tokio::test]
    async fn fetch_queue_reports_each_reviews_ancestors_bottom_first() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/user.whoami"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(call_response(json!({"phid": ME, "userName": "ahal"}))),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/project.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
            .mount(&server)
            .await;
        let d1 = json!({
            "id": 1, "phid": "PHID-DREV-1",
            "fields": {"title": "D1", "authorPHID": "PHID-USER-other", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 1},
            "attachments": {"reviewers": {"reviewers": [{"reviewerPHID": ME, "status": "added"}]}},
        });
        let d2 = json!({
            "id": 2, "phid": "PHID-DREV-2",
            "fields": {"title": "D2", "authorPHID": "PHID-USER-other", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 2},
            "attachments": {"reviewers": {"reviewers": [{"reviewerPHID": ME, "status": "added"}]}},
        });
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains("queryKey=active"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(search_response(&[d1.clone(), d2])),
            )
            .mount(&server)
            .await;
        // Parent lookup for D2's stack.
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .and(body_string_contains(
                "constraints%5Bphids%5D%5B0%5D=PHID-DREV-1",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[d1])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/edge.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"sourcePHID": "PHID-DREV-2", "destinationPHID": "PHID-DREV-1"}),
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/diffusion.repository.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "phid": "PHID-REPO-1", "fields": {"shortName": "proj", "callsign": "PROJ"},
                "attachments": {"uris": {"uris": [{"fields": {"uri": {"effective": "https://phab.example.com/source/proj.git"}}}]}},
            })])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/user.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"phid": "PHID-USER-other", "fields": {"username": "alice"}}),
            ])))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let mut reviews = src.fetch_queue().await.unwrap().reviews;
        reviews.sort_by(|a, b| a.key.id.cmp(&b.key.id));

        assert!(reviews[0].ancestors.is_empty());
        assert_eq!(reviews[1].ancestors, vec![ReviewKey::new("phab", "D1")]);
    }

    #[test]
    fn commit_message_is_matched_by_its_differential_revision_trailer() {
        let msg = "Bug 1 - Fix it r=me\n\nDifferential Revision: https://phabricator.services.mozilla.com/D123\n";
        assert!(commit_message_is_for(msg, "D123"));
        assert!(!commit_message_is_for(msg, "D12"));
        assert!(!commit_message_is_for(msg, "D1234"));
        assert!(!commit_message_is_for("Bug 1 - no trailer", "D123"));
    }

    #[tokio::test]
    async fn checkout_spec_writes_arcconfig_and_builds_moz_phab_command() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "id": 1, "phid": "PHID-DREV-1",
                "fields": {"title": "x", "authorPHID": "a", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 1},
            })])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/diffusion.repository.search"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                    "phid": "PHID-REPO-1", "fields": {"shortName": "proj", "callsign": "PROJ"},
                })])),
            )
            .mount(&server)
            .await;

        let canon = TempDir::new().unwrap();
        std::fs::create_dir(canon.path().join(".git")).unwrap();

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("secret-token".into()));
        let review = Review {
            key: ReviewKey::new("phab", "D1"),
            title: "x".into(),
            author: "a".into(),
            url: "https://phab.example.com/D1".into(),
            repo: RepoRef {
                urls: vec![],
                display_name: "repo".into(),
                unsupported: None,
            },
            version: "1".into(),
            kind: ReviewKind::Direct,
            reviewer: None,
            diff_stat: None,
            description: None,
            modified: None,
            ancestors: Vec::new(),
        };
        let checkout = src.checkout_spec(&review, canon.path()).await.unwrap();

        let arcconfig: Value = serde_json::from_str(
            &std::fs::read_to_string(canon.path().join(".git/.arcconfig")).unwrap(),
        )
        .unwrap();
        assert_eq!(arcconfig["phabricator.uri"], server.uri());
        assert_eq!(arcconfig["repository.callsign"], "PROJ");

        match checkout {
            Checkout::ExternalCommand { program, args, env } => {
                assert_eq!(program, "moz-phab");
                assert_eq!(
                    args,
                    vec!["patch", "D1", "--apply-to", "base", "--yes", "--no-branch"]
                );
                assert!(env.contains(&(
                    "MOZPHAB_PHABRICATOR_API_TOKEN".to_string(),
                    "secret-token".to_string()
                )));
            }
            _ => panic!("expected ExternalCommand"),
        }
    }

    #[tokio::test]
    async fn checkout_spec_errors_without_a_callsign() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.revision.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                "id": 1, "phid": "PHID-DREV-1",
                "fields": {"title": "x", "authorPHID": "a", "status": {"value": "needs-review"}, "repositoryPHID": "PHID-REPO-1", "dateModified": 1},
            })])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/diffusion.repository.search"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(search_response(&[json!({
                    "phid": "PHID-REPO-1", "fields": {"shortName": "proj", "callsign": null},
                })])),
            )
            .mount(&server)
            .await;

        let canon = TempDir::new().unwrap();
        std::fs::create_dir(canon.path().join(".git")).unwrap();

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let review = Review {
            key: ReviewKey::new("phab", "D1"),
            title: "x".into(),
            author: "a".into(),
            url: "https://phab.example.com/D1".into(),
            repo: RepoRef {
                urls: vec![],
                display_name: "repo".into(),
                unsupported: None,
            },
            version: "1".into(),
            kind: ReviewKind::Direct,
            reviewer: None,
            diff_stat: None,
            description: None,
            modified: None,
            ancestors: Vec::new(),
        };
        let err = src.checkout_spec(&review, canon.path()).await.unwrap_err();
        assert!(
            err.to_string().contains("callsign"),
            "unexpected error: {err}"
        );
    }

    fn revision_with_diff(id: u64, diff_phid: Option<&str>) -> RevisionItem {
        RevisionItem {
            id,
            phid: format!("PHID-DREV-{id}"),
            fields: RevisionFields {
                title: "x".into(),
                author_phid: "a".into(),
                status: StatusField {
                    value: "needs-review".into(),
                },
                repository_phid: None,
                date_modified: Some(1),
                diff_phid: diff_phid.map(String::from),
                summary: None,
            },
            attachments: None,
        }
    }

    #[tokio::test]
    async fn diff_stats_for_batches_diff_search_then_fetches_each_raw_diff() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.diff.search"))
            .and(body_string_contains(
                "constraints%5Bphids%5D%5B0%5D=PHID-DIFF-1",
            ))
            .and(body_string_contains(
                "constraints%5Bphids%5D%5B1%5D=PHID-DIFF-2",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"id": 42, "phid": "PHID-DIFF-1"}),
                json!({"id": 43, "phid": "PHID-DIFF-2"}),
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .and(body_string_contains("diffID=42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(call_response(json!(
                "diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,1 +1,3 @@\n+one\n+two\n-old\n"
            ))))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .and(body_string_contains("diffID=43"))
            .respond_with(ResponseTemplate::new(200).set_body_json(call_response(json!(
                "diff --git a/old.rs b/old.rs\n--- a/old.rs\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-gone\n"
            ))))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let revisions = [
            revision_with_diff(1, Some("PHID-DIFF-1")),
            revision_with_diff(2, Some("PHID-DIFF-2")),
        ];
        let stats = src.diff_stats_for(revisions.iter()).await.unwrap();

        assert!(stats[&1].contains("src/main.rs"));
        assert!(stats[&1].ends_with("1 file changed, 2 insertions(+), 1 deletion(-)"));
        assert!(stats[&2].contains("old.rs"));
        assert!(stats[&2].ends_with("1 file changed, 1 deletion(-)"));
    }

    #[tokio::test]
    async fn diff_stats_for_skips_revisions_with_no_active_diff() {
        let server = MockServer::start().await;
        // No mocks registered for diff.search/getrawdiff - a revision with no `diffPHID` must
        // never trigger either call.
        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let revisions = [revision_with_diff(1, None)];

        let stats = src.diff_stats_for(revisions.iter()).await.unwrap();

        assert!(stats.is_empty());
    }

    #[tokio::test]
    async fn diff_stats_for_skips_just_the_revision_whose_raw_diff_fetch_fails() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.diff.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"id": 42, "phid": "PHID-DIFF-1"}),
                json!({"id": 43, "phid": "PHID-DIFF-2"}),
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .and(body_string_contains("diffID=42"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .and(body_string_contains("diffID=43"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(call_response(json!(
                    "diff --git a/ok.rs b/ok.rs\n--- a/ok.rs\n+++ b/ok.rs\n@@ -0,0 +1,1 @@\n+ok\n"
                ))),
            )
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let revisions = [
            revision_with_diff(1, Some("PHID-DIFF-1")),
            revision_with_diff(2, Some("PHID-DIFF-2")),
        ];
        let stats = src.diff_stats_for(revisions.iter()).await.unwrap();

        assert!(
            !stats.contains_key(&1),
            "the failing revision should just be skipped"
        );
        assert!(stats[&2].contains("ok.rs"));
    }

    #[tokio::test]
    async fn diff_stats_for_only_fetches_diffs_missing_from_the_cache() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.diff.search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(search_response(&[json!({"id": 42, "phid": "PHID-DIFF-1"})])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(call_response(json!(
                    "diff --git a/ok.rs b/ok.rs\n--- a/ok.rs\n+++ b/ok.rs\n@@ -0,0 +1,1 @@\n+ok\n"
                ))),
            )
            .expect(1)
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        let cache_path = tmp.path().join("phab-diffstats.json");
        let mut src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        src.diffstat_cache = Some(cache_path.clone());
        let revisions = [revision_with_diff(1, Some("PHID-DIFF-1"))];

        let first = src.diff_stats_for(revisions.iter()).await.unwrap();
        let second = src.diff_stats_for(revisions.iter()).await.unwrap();
        assert!(first[&1].contains("ok.rs"));
        assert_eq!(first, second, "second call served from the cache");

        // A revision that's left the queue (or got a new diff) is pruned from the cache.
        let revisions = [revision_with_diff(1, None)];
        assert!(
            src.diff_stats_for(revisions.iter())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(load_diffstat_cache(&cache_path).unwrap().is_empty());
    }

    #[tokio::test]
    async fn diff_stats_for_propagates_a_rate_limit_but_caches_what_it_got() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.diff.search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
                json!({"id": 42, "phid": "PHID-DIFF-1"}),
                json!({"id": 43, "phid": "PHID-DIFF-2"}),
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .and(body_string_contains("diffID=42"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(call_response(json!(
                    "diff --git a/ok.rs b/ok.rs\n--- a/ok.rs\n+++ b/ok.rs\n@@ -0,0 +1,1 @@\n+ok\n"
                ))),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/differential.getrawdiff"))
            .and(body_string_contains("diffID=43"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        let cache_path = tmp.path().join("phab-diffstats.json");
        let mut src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        src.diffstat_cache = Some(cache_path.clone());
        let revisions = [
            revision_with_diff(1, Some("PHID-DIFF-1")),
            revision_with_diff(2, Some("PHID-DIFF-2")),
        ];

        let err = src.diff_stats_for(revisions.iter()).await.unwrap_err();
        assert!(RateLimited::is(&err), "{err:#}");
        let cache = load_diffstat_cache(&cache_path).unwrap();
        assert!(cache["PHID-DIFF-1"].contains("ok.rs"));
        assert!(!cache.contains_key("PHID-DIFF-2"));
    }

    #[tokio::test]
    async fn diff_stats_for_is_best_effort_on_conduit_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/differential.diff.search"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let src = MozPhabSource::for_test(cfg(&server.uri()), Some("t".into()));
        let revisions = [revision_with_diff(1, Some("PHID-DIFF-1"))];

        let stats = src.diff_stats_for(revisions.iter()).await.unwrap();

        assert!(
            stats.is_empty(),
            "a Conduit failure should not panic or propagate"
        );
    }

    #[test]
    fn parse_unified_diff_counts_added_and_removed_lines_per_file() {
        let diff = "diff --git a/a.rs b/a.rs\n\
             --- a/a.rs\n\
             +++ b/a.rs\n\
             @@ -1,2 +1,3 @@\n\
             +one\n\
             +two\n\
             -old\n\
             diff --git a/b.rs b/b.rs\n\
             --- a/b.rs\n\
             +++ b/b.rs\n\
             @@ -1,1 +1,1 @@\n\
             -bye\n";

        let changes = parse_unified_diff(diff);

        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].path, "a.rs");
        assert_eq!(changes[0].additions, 2);
        assert_eq!(changes[0].deletions, 1);
        assert_eq!(changes[1].path, "b.rs");
        assert_eq!(changes[1].additions, 0);
        assert_eq!(changes[1].deletions, 1);
    }

    #[test]
    fn parse_unified_diff_uses_the_new_path_from_the_diff_git_header() {
        let diff = "diff --git a/old-name.rs b/new-name.rs\n\
             --- a/old-name.rs\n\
             +++ b/new-name.rs\n\
             @@ -1,1 +1,1 @@\n\
             +x\n";

        let changes = parse_unified_diff(diff);

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "new-name.rs");
    }

    #[test]
    fn parse_unified_diff_on_empty_text_finds_no_files() {
        assert!(parse_unified_diff("").is_empty());
    }
}
