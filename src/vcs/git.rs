//! Git backend.
//!
//! - `add_workspace`: `git worktree add --detach <ws> <base|commit>`, then for
//!   `Checkout::Patches`, apply each patch bottom-to-top with `git apply --index --3way` and
//!   commit it.
//! - `update_workspace`: `git checkout --force --detach` onto the new base and `git clean`,
//!   then re-apply patches.
//!   Every `add_workspace`/`update_workspace` call pins its resulting head under
//!   `refs/review-queue/<name>/<version>` (`git update-ref`, never overwritten), so a prior
//!   version stays reachable once a later call moves the workspace on.
//! - `position`: `git checkout --force --detach <commit>`, to sit on one patch of a stack.
//!   Untracked files are left alone; a no-op if HEAD is already there.
//! - `remove_workspace`: `git worktree remove --force`, plus every `refs/review-queue/<name>/*`
//!   ref.
//!
//! A failed patch application leaves the workspace in place (the caller should record
//! `Status::ApplyFailed`) rather than being silently cleaned up - unless earlier patches had
//! already been committed, in which case the failed one's leftovers are discarded and the
//! workspace is kept on the last good patch as a `PartialApply`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::source::{Checkout, Patch};
use crate::vcs::{PartialApply, Residue, Vcs, pin_name};

pub struct GitVcs;

/// Whether git is configured to create paths past Windows' usual limit, as seen from `dir`.
#[cfg(windows)]
pub(crate) fn long_paths_enabled(dir: &Path) -> bool {
    GitVcs
        .run(dir, &["config", "--type=bool", "--get", "core.longpaths"])
        .is_ok_and(|value| value == "true")
}

/// Without `core.longpaths`, fail before checking out `rev` into `ws` if any of its paths
/// would be longer than git can create there (259 characters for files, 247 for
/// directories), rather than part-way through with an error per file. `dir` is any checkout
/// of the repo, to run git in.
#[cfg(windows)]
pub(crate) fn ensure_paths_fit(dir: &Path, ws: &Path, rev: &str) -> Result<()> {
    const MAX_FILE: usize = 259;
    const MAX_DIR: usize = 247;
    if long_paths_enabled(dir) {
        return Ok(());
    }
    let ws = std::path::absolute(ws)?;
    let prefix = ws.to_string_lossy().encode_utf16().count() + 1;
    let output = Command::new("git")
        .current_dir(dir)
        .args(["ls-tree", "-r", "--name-only", "-z", rev])
        .output()
        .with_context(|| format!("listing the paths in {rev}"))?;
    if !output.status.success() {
        bail!(
            "`git ls-tree` of {rev} in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut count = 0;
    let mut longest = 0;
    for name in output.stdout.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let name = String::from_utf8_lossy(name);
        let file_len = prefix + name.encode_utf16().count();
        let dir_len = name
            .rfind('/')
            .map_or(0, |i| prefix + name[..i].encode_utf16().count());
        if file_len > MAX_FILE || dir_len > MAX_DIR {
            count += 1;
            longest = longest.max(file_len);
        }
    }
    if count > 0 {
        bail!(
            "{count} paths in {rev} are too long for Windows under {}; the longest needs \
             {longest} characters. {}",
            ws.display(),
            crate::vcs::LONG_PATH_ADVICE
        );
    }
    Ok(())
}

impl GitVcs {
    fn run(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            // Fetches run unattended; fail rather than block on a credential prompt.
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .with_context(|| format!("running `git {}` in {}", args.join(" "), dir.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            #[cfg(windows)]
            let stderr = crate::vcs::explain_long_paths(&stderr);
            bail!(
                "`git {}` in {} failed: {stderr}",
                args.join(" "),
                dir.display(),
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn commit_exists(&self, repo: &Path, rev: &str) -> bool {
        // Expected to fail (and print to stderr) whenever the commit isn't present yet, so
        // stdio is captured rather than inherited to avoid spamming callers with normal misses.
        Command::new("git")
            .current_dir(repo)
            .args(["cat-file", "-e", &format!("{rev}^{{commit}}")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Make sure `commit` is present in `repo`'s object database, fetching it from `refspec` if
    /// not. Tries fetching `commit` directly first (GitHub allows fetching arbitrary reachable
    /// SHAs), falling back to `refspec` - an advertised ref, which every server must allow -
    /// since not every git host permits the direct-by-SHA fetch.
    fn ensure_ref_commit(&self, repo: &Path, refspec: &str, commit: &str) -> Result<()> {
        if self.commit_exists(repo, commit) {
            return Ok(());
        }
        if self.run(repo, &["fetch", "origin", commit]).is_err() {
            self.run(repo, &["fetch", "origin", refspec])
                .with_context(|| format!("fetching `{refspec}` into {}", repo.display()))?;
        }
        if !self.commit_exists(repo, commit) {
            bail!(
                "commit `{commit}` not found in {} after fetching `{refspec}`",
                repo.display()
            );
        }
        Ok(())
    }

    /// The canonical repo's default branch tip, used as the base when `Checkout::Patches` omits
    /// one. Prefers the recorded remote HEAD symref; falls back to whatever the repo currently
    /// has checked out.
    pub(crate) fn default_branch_commit(&self, repo: &Path) -> Result<String> {
        if let Ok(sym) = self.run(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"]) {
            return self.run(repo, &["rev-parse", &sym]);
        }
        self.run(repo, &["rev-parse", "HEAD"])
    }

    /// Resolve a `Checkout::Patches` base to a commit id present locally, fetching it if a base
    /// was given but isn't present yet.
    fn resolve_base(&self, repo: &Path, base: &Option<String>) -> Result<String> {
        match base {
            Some(b) => {
                self.ensure_commit(repo, b)?;
                self.run(repo, &["rev-parse", b])
            }
            None => self.default_branch_commit(repo),
        }
    }

    fn apply_patch(&self, ws: &Path, patch: &Patch) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new().context("creating temp patch file")?;
        file.write_all(patch.diff.as_bytes())
            .context("writing temp patch file")?;
        let patch_path = file.path().to_string_lossy().to_string();

        self.run(ws, &["apply", "--index", "--3way", &patch_path])
            .with_context(|| format!("applying patch `{}`", patch.title))?;

        // -c sets the committer identity so a from-scratch checkout doesn't need global git
        // config; --author preserves the patch's real author.
        self.run(
            ws,
            &[
                "-c",
                "user.name=review-queue",
                "-c",
                "user.email=review-queue@localhost",
                "commit",
                "--author",
                &patch.author,
                "-m",
                &patch.message,
            ],
        )
        .with_context(|| format!("committing patch `{}`", patch.title))?;
        Ok(())
    }

    fn apply_checkout(&self, ws: &Path, checkout: &Checkout) -> Result<()> {
        match checkout {
            Checkout::Ref { .. } => {} // nothing to apply; already at `commit`
            Checkout::Patches { patches, .. } => {
                for patch in patches {
                    self.apply_patch(ws, patch)?;
                }
            }
            Checkout::ExternalCommand { program, args, env } => {
                self.run_external(ws, program, args, env)?
            }
        }
        Ok(())
    }

    fn run_external(
        &self,
        ws: &Path,
        program: &str,
        args: &[String],
        env: &[(String, String)],
    ) -> Result<()> {
        let output = Command::new(program)
            .args(args)
            .current_dir(ws)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .with_context(|| format!("running `{program}`"))?;
        if !output.status.success() {
            let stderr = crate::vcs::clean_output(&output.stderr);
            let stdout = crate::vcs::clean_output(&output.stdout);
            #[cfg(windows)]
            let (stderr, stdout) = (
                crate::vcs::explain_long_paths(&stderr),
                crate::vcs::explain_long_paths(&stdout),
            );
            bail!(
                "`{program} {}` in {} failed: {stderr}\n{stdout}",
                args.join(" "),
                ws.display(),
            );
        }
        Ok(())
    }

    /// The commit to start a worktree/checkout from, before `apply_checkout` runs.
    /// `ExternalCommand` gets the same "default branch tip" starting point as an unset
    /// `Patches` base - the command is expected to move the workspace wherever it actually
    /// needs to be itself.
    fn resolve_target(&self, repo: &Path, checkout: &Checkout) -> Result<String> {
        match checkout {
            Checkout::Ref {
                refspec, commit, ..
            } => {
                self.ensure_ref_commit(repo, refspec, commit)?;
                Ok(commit.clone())
            }
            Checkout::Patches { base, .. } => self.resolve_base(repo, base),
            Checkout::ExternalCommand { .. } => self.resolve_base(repo, &None),
        }
    }

    /// After `apply_checkout` failed in `ws` (built on `base`), keep whatever part of the stack
    /// did apply: discard the failed patch's leftovers, and if HEAD is a new commit (not `base`
    /// or one of its ancestors, where an external command may have moved to), pin it and
    /// report a `PartialApply`. Anything else hands back the original error.
    fn salvage(
        &self,
        repo: &Path,
        ws: &Path,
        base: &str,
        name: &str,
        version: &str,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if self.run(ws, &["reset", "-q", "--hard"]).is_err()
            || self.run(ws, &["clean", "-fdq"]).is_err()
        {
            return error;
        }
        let Ok(head) = self.run(ws, &["rev-parse", "HEAD"]) else {
            return error;
        };
        let behind_base = Command::new("git")
            .current_dir(ws)
            .args(["merge-base", "--is-ancestor", &head, base])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(true);
        if behind_base || self.pin_ref(repo, name, version, &head).is_err() {
            return error;
        }
        PartialApply {
            head,
            message: format!("{error:#}"),
        }
        .into()
    }

    /// Check out `rev` detached, throwing away any local changes and untracked files.
    fn force_checkout(&self, ws: &Path, rev: &str) -> Result<()> {
        self.run(ws, &["checkout", "-q", "--force", "--detach", rev])
            .with_context(|| format!("checking out {rev} in {}", ws.display()))?;
        self.run(ws, &["clean", "-fdq"])?;
        Ok(())
    }

    fn pin_ref(&self, repo: &Path, name: &str, version: &str, head: &str) -> Result<()> {
        self.run(
            repo,
            &[
                "update-ref",
                &format!("refs/review-queue/{name}/{version}"),
                head,
            ],
        )?;
        Ok(())
    }
}

impl Vcs for GitVcs {
    fn ensure_commit(&self, repo: &Path, refspec_or_sha: &str) -> Result<()> {
        if self.commit_exists(repo, refspec_or_sha) {
            return Ok(());
        }
        self.run(repo, &["fetch", "origin", refspec_or_sha])
            .with_context(|| format!("fetching `{refspec_or_sha}` into {}", repo.display()))?;
        Ok(())
    }

    fn add_workspace(
        &self,
        repo: &Path,
        ws: &Path,
        checkout: &Checkout,
        name: &str,
        version: &str,
    ) -> Result<String> {
        let ws_str = ws.to_string_lossy().to_string();
        // Refresh the default branch so `origin/HEAD` (the base for patch stacks) is current.
        self.run(repo, &["fetch", "origin"])
            .with_context(|| format!("fetching origin in {}", repo.display()))?;
        let base = self.resolve_target(repo, checkout)?;

        // A failed earlier attempt whose directory was since deleted leaves a registered-but-
        // missing worktree, which makes `worktree add` at the same path refuse forever.
        self.run(repo, &["worktree", "prune"])?;
        #[cfg(windows)]
        ensure_paths_fit(repo, ws, &base)?;
        self.run(repo, &["worktree", "add", "--detach", &ws_str, &base])
            .with_context(|| format!("creating worktree at {}", ws.display()))?;

        if let Err(e) = self.apply_checkout(ws, checkout) {
            return Err(self.salvage(repo, ws, &base, name, version, e));
        }

        let head = self.run(ws, &["rev-parse", "HEAD"])?;
        self.pin_ref(repo, name, version, &head)?;
        Ok(head)
    }

    fn update_workspace(
        &self,
        repo: &Path,
        ws: &Path,
        checkout: &Checkout,
        name: &str,
        version: &str,
    ) -> Result<String> {
        let base = self.resolve_target(repo, checkout)?;

        #[cfg(windows)]
        ensure_paths_fit(repo, ws, &base)?;
        self.force_checkout(ws, &base)?;

        if let Err(e) = self.apply_checkout(ws, checkout) {
            return Err(self.salvage(repo, ws, &base, name, version, e));
        }

        let head = self.run(ws, &["rev-parse", "HEAD"])?;
        self.pin_ref(repo, name, version, &head)?;
        Ok(head)
    }

    fn position(&self, ws: &Path, commit: &str) -> Result<()> {
        // Every open positions the workspace, and a forced checkout stats the whole tree (seconds
        // on a large repo) even when nothing moves. Staying put also keeps any edits.
        if self
            .run(ws, &["rev-parse", "HEAD"])
            .is_ok_and(|head| head == commit)
        {
            return Ok(());
        }
        // No `git clean`: it walks the whole tree too (another ~3s on mozilla-firefox), and
        // untracked files are the user's, not part of any patch. Rebuilds still clean.
        self.run(ws, &["checkout", "-q", "--force", "--detach", commit])
            .with_context(|| format!("moving to {commit} in {}", ws.display()))?;
        Ok(())
    }

    fn commits(&self, ws: &Path, tip: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let raw = self.run(
            ws,
            &[
                "log",
                "-n",
                &limit.to_string(),
                "--format=%H%x1f%B%x1e",
                tip,
            ],
        )?;
        Ok(super::parse_commit_records(&raw))
    }

    fn remove_workspace(&self, repo: &Path, ws: &Path, name: &str) -> Result<()> {
        if ws.exists() {
            let ws_str = ws.to_string_lossy().to_string();
            self.run(repo, &["worktree", "remove", "--force", &ws_str])
                .with_context(|| format!("removing worktree at {}", ws.display()))?;
        } else {
            // Already deleted from disk: drop the now-dangling worktree registration.
            self.run(repo, &["worktree", "prune"])
                .context("pruning stale worktrees")?;
        }

        let refs = self.run(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/review-queue/{name}/"),
            ],
        )?;
        for r in refs.lines().filter(|l| !l.is_empty()) {
            self.run(repo, &["update-ref", "-d", r])?;
        }
        Ok(())
    }

    fn residue(&self, repo: &Path) -> Result<Residue> {
        let listing = self.run(repo, &["worktree", "list", "--porcelain"])?;
        // The first entry is always the main worktree.
        let workspaces = listing
            .lines()
            .filter_map(|l| l.strip_prefix("worktree "))
            .skip(1)
            .map(PathBuf::from)
            .collect();
        let refs = self.run(
            repo,
            &["for-each-ref", "--format=%(refname)", "refs/review-queue/"],
        )?;
        let pins = refs
            .lines()
            .filter_map(|r| r.strip_prefix("refs/"))
            .filter_map(pin_name)
            .map(str::to_string)
            .collect();
        Ok(Residue { workspaces, pins })
    }

    fn canonical_repo(&self, ws: &Path) -> Result<PathBuf> {
        let common = self.run(
            ws,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Path::new(&common)
            .parent()
            .map(Path::to_path_buf)
            .with_context(|| format!("{common} isn't inside a repo"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "test"]);
        git(dir, &["config", "user.email", "test@example.com"]);
    }

    fn commit_file(dir: &Path, name: &str, contents: &str, message: &str) -> String {
        fs::write(dir.join(name), contents).unwrap();
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", message]);
        rev_parse(dir, "HEAD")
    }

    fn rev_parse(dir: &Path, rev: &str) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", rev])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Produce a unified diff for a single new file, applicable with `git apply` regardless of
    /// what's currently checked out (a real Phabricator raw diff looks like this).
    fn add_file_patch(title: &str, filename: &str, contents: &str) -> Patch {
        let diff = format!(
            "diff --git a/{filename} b/{filename}\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/{filename}\n@@ -0,0 +1,{n} @@\n{body}",
            n = contents.lines().count(),
            body = contents
                .lines()
                .map(|l| format!("+{l}\n"))
                .collect::<String>(),
        );
        Patch {
            title: title.into(),
            author: "Patch Author <patch@example.com>".into(),
            message: title.into(),
            diff,
        }
    }

    /// A canonical repo cloned from a fresh upstream with one commit, plus the upstream dir
    /// (kept around so tests can push more refs into it and re-fetch).
    struct Fixture {
        _tmp: TempDir,
        upstream: std::path::PathBuf,
        canon: std::path::PathBuf,
        base: String,
    }

    fn fixture() -> Fixture {
        let tmp = TempDir::new().unwrap();
        let upstream = tmp.path().join("upstream");
        fs::create_dir(&upstream).unwrap();
        init_repo(&upstream);
        let base = commit_file(&upstream, "README.md", "hello\n", "base");

        let canon = tmp.path().join("canon");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                canon.to_str().unwrap(),
            ],
        );
        git(&canon, &["config", "user.name", "test"]);
        git(&canon, &["config", "user.email", "test@example.com"]);

        Fixture {
            _tmp: tmp,
            upstream,
            canon,
            base,
        }
    }

    #[test]
    fn add_workspace_from_ref() {
        let f = fixture();
        // Simulate a GitHub PR ref: a branch in "upstream" exposed as refs/pull/1/head.
        let branch_head = commit_file(&f.upstream, "pr.txt", "pr change\n", "pr change");
        git(
            &f.upstream,
            &["update-ref", "refs/pull/1/head", &branch_head],
        );

        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::Ref {
            refspec: "refs/pull/1/head".into(),
            commit: branch_head.clone(),
            fork: None,
        };
        let head = vcs
            .add_workspace(&f.canon, &ws, &checkout, "github/123", "v1")
            .unwrap();

        assert_eq!(head, branch_head);
        assert_eq!(rev_parse(&ws, "HEAD"), branch_head);
        assert!(ws.join("pr.txt").exists());
        assert_eq!(
            rev_parse(&f.canon, "refs/review-queue/github/123/v1"),
            branch_head
        );
    }

    /// Commits a file whose path is too long to check out under the fixture's temp dir on
    /// Windows, returning its path and a checkout of that commit.
    #[cfg(windows)]
    fn commit_long_path(f: &Fixture) -> (String, Checkout) {
        let long = format!("{}/{}.txt", "d".repeat(100), "f".repeat(150));
        let blob = String::from_utf8(
            Command::new("git")
                .current_dir(&f.canon)
                .args(["hash-object", "-w", "--stdin"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let cacheinfo = format!("100644,{},{long}", blob.trim());
        git(
            &f.canon,
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
        );
        git(&f.canon, &["commit", "-q", "-m", "long"]);
        let checkout = Checkout::Patches {
            base: Some(rev_parse(&f.canon, "HEAD")),
            patches: vec![],
        };
        (long, checkout)
    }

    #[cfg(windows)]
    #[test]
    fn too_long_paths_fail_before_checking_anything_out() {
        let f = fixture();
        git(&f.canon, &["config", "core.longpaths", "false"]);
        let (long, checkout) = commit_long_path(&f);
        let ws = f._tmp.path().join("ws");

        let err = GitVcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D1", "1")
            .unwrap_err();

        let msg = format!("{err:#}");
        assert!(msg.contains("1 paths in "), "{msg}");
        assert!(msg.contains(" characters. Set `data_dir`"), "{msg}");
        assert!(!msg.contains(&long), "{msg}");
        assert!(!ws.exists());
    }

    #[cfg(windows)]
    #[test]
    fn core_longpaths_skips_the_path_length_check() {
        let f = fixture();
        git(&f.canon, &["config", "core.longpaths", "true"]);
        let (long, checkout) = commit_long_path(&f);
        let ws = f._tmp.path().join("ws");

        GitVcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D1", "1")
            .unwrap();

        assert!(ws.join(&long).is_file());
    }

    #[test]
    fn add_workspace_from_patch_stack() {
        let f = fixture();
        let patch1 = add_file_patch("add a", "a.txt", "aaa\n");
        let patch2 = add_file_patch("add b", "b.txt", "bbb\n");
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![patch1, patch2],
        };

        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let head = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D1", "1")
            .unwrap();

        assert_eq!(rev_parse(&ws, "HEAD"), head);
        assert!(ws.join("a.txt").exists());
        assert!(ws.join("b.txt").exists());
        // Two new commits over base.
        assert_eq!(rev_parse(&ws, "HEAD~2"), f.base);
        assert_eq!(rev_parse(&f.canon, "refs/review-queue/moz/D1/1"), head);
    }

    #[test]
    fn position_moves_within_a_stack() {
        let f = fixture();
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![
                add_file_patch("add a", "a.txt", "aaa\n"),
                add_file_patch("add b", "b.txt", "bbb\n"),
            ],
        };
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let tip = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D1", "1")
            .unwrap();

        let commits = vcs.commits(&ws, &tip, 10).unwrap();
        assert_eq!(commits[0].0, tip);
        assert_eq!(commits[0].1.trim(), "add b");
        assert_eq!(commits[1].1.trim(), "add a");

        vcs.position(&ws, &commits[1].0).unwrap();
        assert!(!ws.join("b.txt").exists());

        vcs.position(&ws, &tip).unwrap();
        assert!(ws.join("b.txt").exists());

        // Re-positioning where it already is leaves edits alone.
        std::fs::write(ws.join("b.txt"), "edited\n").unwrap();
        vcs.position(&ws, &tip).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("b.txt")).unwrap(),
            "edited\n"
        );
    }

    /// A patch that adds `partial.txt` but then fails on `README.md`, whose line it expects
    /// isn't there.
    fn failing_patch(title: &str) -> Patch {
        let mut patch = add_file_patch(title, "partial.txt", "x\n");
        patch.diff.push_str(
            "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-nope\n+changed\n",
        );
        patch
    }

    #[test]
    fn a_stack_failing_partway_keeps_the_patches_that_applied() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![
                add_file_patch("add a", "a.txt", "aaa\n"),
                failing_patch("bad"),
            ],
        };

        let err = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D1", "1")
            .unwrap_err();
        let partial = err
            .downcast_ref::<PartialApply>()
            .expect("expected a PartialApply");

        assert_eq!(partial.head, rev_parse(&ws, "HEAD"));
        assert_eq!(rev_parse(&ws, "HEAD~1"), f.base);
        assert!(ws.join("a.txt").exists());
        assert!(!ws.join("partial.txt").exists());
        assert!(vcs.run(&ws, &["status", "--porcelain"]).unwrap().is_empty());
        assert_eq!(
            rev_parse(&f.canon, "refs/review-queue/moz/D1/1"),
            partial.head
        );
    }

    #[test]
    fn a_stack_failing_on_its_first_patch_is_not_partial() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![failing_patch("bad")],
        };

        let err = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D1", "1")
            .unwrap_err();
        assert!(err.downcast_ref::<PartialApply>().is_none());
    }

    #[test]
    fn add_workspace_from_patch_stack_with_no_base_uses_default_branch() {
        let f = fixture();
        git(&f.upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&f.canon, &["fetch", "-q"]);
        git(
            &f.canon,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let checkout = Checkout::Patches {
            base: None,
            patches: vec![add_file_patch("add a", "a.txt", "aaa\n")],
        };
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let head = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D2", "1")
            .unwrap();

        assert_eq!(rev_parse(&ws, "HEAD~1"), f.base);
        assert_eq!(rev_parse(&f.canon, "refs/review-queue/moz/D2/1"), head);
    }

    #[test]
    fn apply_failure_leaves_workspace_for_inspection() {
        let f = fixture();
        let mut bad = add_file_patch("conflict", "README.md", "will not apply\n");
        // README.md already exists at base, so a "new file" patch for it must fail to apply.
        bad.diff = bad.diff.replace("new file mode 100644\n", "");

        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![bad],
        };
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let result = vcs.add_workspace(&f.canon, &ws, &checkout, "moz/D3", "1");

        assert!(result.is_err());
        assert!(
            ws.exists(),
            "workspace should be left in place for inspection, not cleaned up"
        );
    }

    #[test]
    fn update_workspace_keeps_old_head_reachable() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");

        let checkout_v1 = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![add_file_patch("add a", "a.txt", "aaa\n")],
        };
        let head_v1 = vcs
            .add_workspace(&f.canon, &ws, &checkout_v1, "moz/D4", "1")
            .unwrap();

        let checkout_v2 = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![
                add_file_patch("add a", "a.txt", "aaa\n"),
                add_file_patch("add b", "b.txt", "bbb\n"),
            ],
        };
        let head_v2 = vcs
            .update_workspace(&f.canon, &ws, &checkout_v2, "moz/D4", "2")
            .unwrap();

        assert_ne!(head_v1, head_v2);
        assert_eq!(rev_parse(&ws, "HEAD"), head_v2);
        assert!(ws.join("b.txt").exists());
        // The old head is still reachable via its pinned ref, even though the workspace moved on.
        assert_eq!(rev_parse(&f.canon, "refs/review-queue/moz/D4/1"), head_v1);
        assert_eq!(rev_parse(&f.canon, "refs/review-queue/moz/D4/2"), head_v2);
    }

    #[test]
    fn position_discards_tracked_changes_but_keeps_untracked_files() {
        let f = fixture();
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![
                add_file_patch("add a", "a.txt", "aaa\n"),
                add_file_patch("add b", "b.txt", "bbb\n"),
            ],
        };
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let tip = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D5", "1")
            .unwrap();
        let commits = vcs.commits(&ws, &tip, 10).unwrap();

        fs::write(ws.join("b.txt"), "edited\n").unwrap();
        fs::write(ws.join("untracked.txt"), "oops\n").unwrap();
        vcs.position(&ws, &commits[1].0).unwrap();

        assert!(!ws.join("b.txt").exists());
        assert_eq!(
            fs::read_to_string(ws.join("untracked.txt")).unwrap(),
            "oops\n"
        );
        assert_eq!(
            vcs.run(&ws, &["status", "--porcelain"]).unwrap(),
            "?? untracked.txt"
        );
    }

    #[test]
    fn residue_and_canonical_repo_find_a_worktree_and_its_pins() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![],
        };
        vcs.add_workspace(&f.canon, &ws, &checkout, "moz/D8", "1")
            .unwrap();

        let residue = vcs.residue(&f.canon).unwrap();
        let workspaces: Vec<_> = residue
            .workspaces
            .iter()
            .map(|p| p.canonicalize().unwrap())
            .collect();
        assert_eq!(workspaces, vec![ws.canonicalize().unwrap()]);
        assert_eq!(residue.pins.into_iter().collect::<Vec<_>>(), vec!["moz/D8"]);
        assert_eq!(
            vcs.canonical_repo(&ws).unwrap().canonicalize().unwrap(),
            f.canon.canonicalize().unwrap()
        );
    }

    #[test]
    fn remove_workspace_cleans_up_worktree_and_refs_without_touching_canon() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::Patches {
            base: Some(f.base.clone()),
            patches: vec![],
        };
        vcs.add_workspace(&f.canon, &ws, &checkout, "moz/D6", "1")
            .unwrap();

        let canon_head_before = rev_parse(&f.canon, "HEAD");
        fs::write(ws.join("scratch.txt"), "local\n").unwrap();

        vcs.remove_workspace(&f.canon, &ws, "moz/D6").unwrap();

        assert!(!ws.exists());
        let refs = vcs
            .run(&f.canon, &["for-each-ref", "refs/review-queue/moz/D6/"])
            .unwrap();
        assert!(
            refs.is_empty(),
            "expected all pinned refs to be deleted, found: {refs}"
        );
        assert_eq!(
            rev_parse(&f.canon, "HEAD"),
            canon_head_before,
            "canonical repo must be untouched"
        );
    }

    #[test]
    fn add_workspace_with_external_command_runs_it_with_env_and_captures_head() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::ExternalCommand {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "echo \"$RQ_TEST_VAR\" > ext.txt && git add ext.txt && git commit -q -m ext".into(),
            ],
            env: vec![("RQ_TEST_VAR".into(), "hello-from-env".into())],
        };

        let head = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D7", "1")
            .unwrap();

        assert_eq!(rev_parse(&ws, "HEAD"), head);
        assert_eq!(
            fs::read_to_string(ws.join("ext.txt")).unwrap().trim(),
            "hello-from-env"
        );
        assert_eq!(rev_parse(&f.canon, "refs/review-queue/moz/D7/1"), head);
    }

    #[test]
    fn external_command_failure_leaves_workspace_for_inspection() {
        let f = fixture();
        let vcs = GitVcs;
        let ws = f._tmp.path().join("ws");
        let checkout = Checkout::ExternalCommand {
            program: "sh".into(),
            args: vec!["-c".into(), "exit 7".into()],
            env: vec![],
        };

        let err = vcs
            .add_workspace(&f.canon, &ws, &checkout, "moz/D8", "1")
            .unwrap_err();

        assert!(
            ws.exists(),
            "workspace should be left in place for inspection, not cleaned up"
        );
        assert!(
            err.to_string().contains("failed"),
            "unexpected error: {err}"
        );
    }
}
