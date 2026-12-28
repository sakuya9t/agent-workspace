use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::workspace;

/// Largest file we'll read into memory to serve as an inline preview. A blob
/// above this is refused rather than buffered, so a single click on a giant
/// tracked file can't balloon daemon memory.
pub const MAX_PREVIEW_BYTES: u64 = 10 * 1024 * 1024;

/// A changed file in the working tree.
#[derive(Debug, Clone, Serialize)]
pub struct ChangedFile {
    pub path: String,
    /// Single-letter change kind: A, M, D, R, C, U, or `?` (untracked).
    pub status: String,
    pub staged: bool,
    pub untracked: bool,
    /// For renames, the previous path.
    pub orig_path: Option<String>,
}

/// One remote's tip for the current branch, read from the remote-tracking ref —
/// i.e. as of the last fetch, never the network. A remote that doesn't have the
/// branch produces no entry at all: it has no commit to report.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteBranch {
    /// Remote name (`origin`, `upstream`, …) — the tag the panel shows.
    pub remote: String,
    /// The branch's name *on that remote*. Usually the local name, but an
    /// upstream may be configured to a differently-named branch.
    pub branch: String,
    pub head: String,
    /// Commits the local branch has that this remote doesn't, and vice versa.
    pub ahead: u32,
    pub behind: u32,
    /// Whether this remote holds the branch's configured upstream.
    pub upstream: bool,
}

/// How a branch came to sit where it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BaseKind {
    /// The branch was created at this commit.
    Spawned,
    /// The branch was most recently rebased onto this commit.
    Rebased,
}

/// The commit the current branch is built on top of: where it was spawned, or —
/// once it has been rebased — where it was replayed onto.
#[derive(Debug, Clone, Serialize)]
pub struct BaseCommit {
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub kind: BaseKind,
    /// Refs that still point at the base, e.g. `master`, `origin/master`. Empty
    /// once they have moved on, which is itself the signal that the branch is
    /// built on a stale base.
    pub refs: Vec<String>,
    /// Commits the branch has added on top of the base.
    pub ahead: u32,
}

/// Provider-neutral repository status for the right-side panel.
#[derive(Debug, Clone, Serialize)]
pub struct ScmStatus {
    pub is_repo: bool,
    pub provider: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub changed_files: Vec<ChangedFile>,
    /// Every configured remote that has this branch, newest known tip each.
    pub remotes: Vec<RemoteBranch>,
    /// Where this branch is based, when git recorded it.
    pub base: Option<BaseCommit>,
}

/// A commit in the history graph (simplified single-lane model for MVP).
#[derive(Debug, Clone, Serialize)]
pub struct Commit {
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    pub timestamp: i64,
    pub parents: Vec<String>,
}

/// Per-file line churn for one commit (the `git show --numstat` view).
#[derive(Debug, Clone, Serialize)]
pub struct CommitFileStat {
    pub path: String,
    /// For renames, the previous path; else `None`.
    pub orig_path: Option<String>,
    /// Added/removed line counts; `None` for binary files (`-` in numstat).
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}

/// Full detail for a single commit: metadata, body, and per-file churn.
/// This is what the history panel shows when a commit is clicked.
#[derive(Debug, Clone, Serialize)]
pub struct CommitDetail {
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub body: String,
    pub author: String,
    pub email: String,
    pub timestamp: i64,
    pub parents: Vec<String>,
    pub files: Vec<CommitFileStat>,
    /// Totals across all non-binary files.
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, thiserror::Error)]
#[error("merge from `{source_branch}` into `{target}` had conflicts and was aborted: {output}")]
pub struct MergeConflict {
    pub source_branch: String,
    pub target: String,
    pub output: String,
}

#[derive(Debug, thiserror::Error)]
#[error("rebase of `{source_branch}` onto `{target}` had conflicts and was aborted: {output}")]
pub struct RebaseConflict {
    pub source_branch: String,
    pub target: String,
    pub output: String,
}

/// What a session rebase or merge did with the worktree's uncommitted changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UncommittedChanges {
    /// Set aside for the operation and re-applied cleanly afterwards.
    Restored,
    /// Never touched, because the operation ran in another worktree (a merge
    /// happens in the target's). They stayed where they were and are not part
    /// of the operation.
    LeftInPlace,
    /// Set aside, but re-applying them conflicted with the operation's result.
    /// Git's conflict markers are on disk in `files`. The original changes stay
    /// reachable at `stash` (`git stash show -p <stash>`) through `stash_ref`,
    /// which is never removed automatically.
    Conflicted {
        files: Vec<String>,
        stash: String,
        stash_ref: String,
    },
}

/// The result of a session rebase or merge: git's output, plus what happened to
/// the worktree's uncommitted changes. `uncommitted` is `None` when there were
/// none that mattered.
#[derive(Debug, Clone, Serialize)]
pub struct ScmOpReport {
    pub output: String,
    pub uncommitted: Option<UncommittedChanges>,
}

/// Which git operation left the conflicts a [`ConflictResolver`] is asked to fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictOp {
    Rebase,
    Merge,
}

impl ConflictOp {
    pub(crate) fn noun(self) -> &'static str {
        match self {
            ConflictOp::Rebase => "rebase",
            ConflictOp::Merge => "merge",
        }
    }
}

/// What a [`ConflictResolver`] is told about the paused operation it must fix.
#[derive(Debug, Clone)]
pub struct ConflictContext {
    pub operation: ConflictOp,
    /// Paths git left unmerged — the files with conflict markers on disk,
    /// relative to the worktree.
    pub conflicted_paths: Vec<String>,
}

/// Resolves an in-progress merge/rebase conflict *in place*, inside `worktree`.
///
/// The git layer calls this instead of aborting on conflict: the implementation
/// (an agent-driven resolver, [`crate::conflict_resolve`]) edits the conflicted
/// files, and the git layer then re-checks the tree — staging exactly the listed
/// paths, rejecting any leftover conflict markers, and only then continuing the
/// operation. An `Err` (no capable agent, or the agent could not start) makes the
/// git layer abort and fail, exactly as an unresolved conflict does today.
pub trait ConflictResolver: Send + Sync {
    fn resolve(&self, worktree: &Path, ctx: &ConflictContext) -> Result<()>;
}

/// The most conflicted commits we'll drive a resolver through in one rebase
/// before giving up — a runaway guard, not a limit any real rebase should reach.
const MAX_REBASE_STEPS: usize = 50;

/// Paths git left unmerged (conflict markers on disk), relative to `cwd`.
fn unmerged_paths(cwd: &Path) -> Vec<String> {
    // `-z` keeps names verbatim: git otherwise quotes one with a non-ASCII
    // character, and `git add` of the quoted spelling matches nothing.
    git(cwd, &["diff", "--name-only", "-z", "--diff-filter=U"])
        .map(|out| {
            out.split('\0')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the staged content still carries conflict markers. Uses git's own
/// detector (`diff --check`), filtered to its "conflict marker" finding so a
/// stray whitespace warning doesn't read as an unresolved conflict.
fn staged_has_conflict_markers(cwd: &Path) -> bool {
    git_output(cwd, &["diff", "--cached", "--check"])
        .map(|out| combined_output(&out).contains("conflict marker"))
        .unwrap_or(false)
}

/// Whether a rebase is paused mid-flight in this worktree (its state dir exists).
fn rebase_in_progress(cwd: &Path) -> bool {
    ["rebase-merge", "rebase-apply"].iter().any(|dir| {
        git(cwd, &["rev-parse", "--git-path", dir])
            .map(|p| cwd.join(p.trim()).exists())
            .unwrap_or(false)
    })
}

/// Stage exactly the files the resolver was asked to fix — never `git add -A`, so
/// anything an agent might leave in the worktree is not swept into the commit —
/// then verify nothing is still unmerged and no conflict markers survived.
fn stage_and_verify(cwd: &Path, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = vec!["add", "--"];
    args.extend(paths.iter().map(String::as_str));
    git(cwd, &args)?;
    if !unmerged_paths(cwd).is_empty() {
        bail!("conflicts remain unresolved after the agent ran");
    }
    if staged_has_conflict_markers(cwd) {
        bail!("the agent left conflict markers in the resolved files");
    }
    Ok(())
}

/// Drive `resolver` through a conflicted merge in `merge_dir`, then finalize the
/// merge commit. `Ok` means a clean resolution is committed; `Err` (leaving the
/// caller to abort) means the resolver couldn't finish or left conflicts behind.
fn resolve_merge(merge_dir: &Path, resolver: &dyn ConflictResolver) -> Result<()> {
    let paths = unmerged_paths(merge_dir);
    let ctx = ConflictContext {
        operation: ConflictOp::Merge,
        conflicted_paths: paths.clone(),
    };
    resolver
        .resolve(merge_dir, &ctx)
        .context("agent could not resolve the merge conflicts")?;
    stage_and_verify(merge_dir, &paths)?;
    // Finalize the merge unless the agent already committed it itself.
    if git_ok(merge_dir, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]) {
        git(merge_dir, &["commit", "--no-edit"]).context("committing the auto-resolved merge")?;
    }
    Ok(())
}

/// Drive `resolver` through a conflicted rebase in `dir`, replaying commit by
/// commit until the rebase finishes. `Ok` means the rebase completed; `Err`
/// (leaving the caller to abort) means a step couldn't be resolved or `git rebase
/// --continue` failed for a reason other than the next commit conflicting.
fn resolve_rebase(dir: &Path, resolver: &dyn ConflictResolver) -> Result<()> {
    for _ in 0..MAX_REBASE_STEPS {
        if !rebase_in_progress(dir) {
            return Ok(());
        }
        let paths = unmerged_paths(dir);
        if !paths.is_empty() {
            let ctx = ConflictContext {
                operation: ConflictOp::Rebase,
                conflicted_paths: paths.clone(),
            };
            resolver
                .resolve(dir, &ctx)
                .context("agent could not resolve the rebase conflicts")?;
            stage_and_verify(dir, &paths)?;
        }
        // A resolution that came out identical to the base leaves nothing staged;
        // skip that commit rather than fail `--continue` with "nothing to commit".
        let nothing_staged = git_ok(dir, &["diff", "--cached", "--quiet"]);
        let step: &[&str] = if nothing_staged && paths.is_empty() {
            bail!("rebase paused with no conflicts to resolve; leaving it to git");
        } else if nothing_staged {
            &["rebase", "--skip"]
        } else {
            // `core.editor=true` keeps `--continue` from opening an editor for a
            // reworded commit message and hanging the daemon.
            &["-c", "core.editor=true", "rebase", "--continue"]
        };
        let out = git_output(dir, step)?;
        if !out.status.success() && unmerged_paths(dir).is_empty() && rebase_in_progress(dir) {
            bail!(
                "git {} failed: {}",
                step.join(" "),
                combined_output(&out).trim()
            );
        }
        // Otherwise the loop re-checks: either the rebase finished, or the next
        // commit conflicted and gets its own resolution pass.
    }
    bail!("rebase still had conflicts after {MAX_REBASE_STEPS} resolution steps");
}

/// `git rebase <onto>` in a worktree with no uncommitted tracked changes,
/// driving `resolver` through any conflicts. Any failure aborts the rebase, so
/// the worktree ends up back on the commit it started from. `source` only
/// labels a [`RebaseConflict`].
fn rebase_clean_tree(
    cwd: &Path,
    onto: &str,
    source: &str,
    resolver: Option<&dyn ConflictResolver>,
) -> Result<String> {
    let out = git_output(cwd, &["rebase", onto])?;
    if out.status.success() {
        return Ok(combined_output(&out));
    }
    let had_conflicts = has_unmerged_paths(cwd);
    // Conflicts leave a rebase in progress. Given a resolver, drive it to a
    // finish; a refusal to start (no rebase in progress) skips straight to the
    // abort below.
    if let (Some(resolver), true) = (resolver, rebase_in_progress(cwd)) {
        match resolve_rebase(cwd, resolver) {
            Ok(()) => return Ok(format!("Rebased onto {onto} (conflicts auto-resolved).")),
            Err(e) => {
                let _ = git_output(cwd, &["rebase", "--abort"]);
                if had_conflicts {
                    return Err(RebaseConflict {
                        source_branch: source.to_string(),
                        target: onto.to_string(),
                        output: format!("could not auto-resolve: {e:#}"),
                    }
                    .into());
                }
                bail!("git rebase onto {onto} failed; could not auto-resolve (rebase aborted): {e:#}");
            }
        }
    }
    // No resolver, or nothing to resolve: abort so the worktree returns to where
    // it started instead of a confusing half-rebased state.
    let _ = git_output(cwd, &["rebase", "--abort"]);
    if had_conflicts {
        return Err(RebaseConflict {
            source_branch: source.to_string(),
            target: onto.to_string(),
            output: combined_output(&out),
        }
        .into());
    }
    bail!(
        "git rebase onto {onto} failed (rebase aborted): {}",
        combined_output(&out).trim()
    );
}

/// The git operation paused mid-flight in this worktree, if any.
fn operation_in_progress(cwd: &Path) -> Option<&'static str> {
    if rebase_in_progress(cwd) {
        return Some("rebase");
    }
    [
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
    ]
    .into_iter()
    .find(|(head, _)| git_ok(cwd, &["rev-parse", "--verify", "--quiet", head]))
    .map(|(_, op)| op)
}

/// Whether the worktree has any uncommitted change, untracked files included.
fn worktree_has_changes(cwd: &Path) -> Result<bool> {
    Ok(!git(cwd, &["status", "--porcelain"])?.trim().is_empty())
}

/// Whether neither the index nor the tracked files differ from `HEAD`.
fn tracked_tree_is_clean(cwd: &Path) -> bool {
    git_ok(cwd, &["diff", "--quiet"]) && git_ok(cwd, &["diff", "--cached", "--quiet"])
}

/// Tracked changes taken out of a worktree by [`set_aside_changes`].
struct SetAside {
    /// The stash-like commit holding them (`git stash create`'s output).
    stash: String,
    /// The private ref keeping `stash` reachable.
    stash_ref: String,
}

/// A fresh private ref for one set-aside. Unique per call, and named after the
/// branch so `git for-each-ref refs/asm/autostash` says where each one came from.
fn autostash_ref(branch: &str) -> String {
    let safe: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("refs/asm/autostash/{safe}-{now}")
}

/// Take the worktree's uncommitted tracked changes (staged and unstaged) out of
/// the way, so an operation that needs a clean tree can run. This is what
/// `git rebase --autostash` does, with one difference that matters here.
///
/// When re-applying conflicts, `--autostash` parks the changes in the stash
/// list. That list is shared by every worktree of the repo, so another
/// session's `git stash pop` could take them. Instead, the commit that
/// `git stash create` builds (without touching the list) is kept reachable by a
/// private ref, written *before* the tree is reset. That way the changes are
/// never only in the worktree being wiped.
///
/// Untracked files are left alone. Git refuses an operation only if it would
/// overwrite one, and otherwise they come through untouched.
///
/// `Ok(None)` means there was nothing tracked to set aside.
fn set_aside_changes(cwd: &Path, branch: &str, op: &str) -> Result<Option<SetAside>> {
    if has_unmerged_paths(cwd) {
        bail!("this worktree has unresolved conflicts; resolve them before you {op}");
    }
    let message = format!("asm: uncommitted changes set aside for {op}");
    let stash = git(cwd, &["stash", "create", &message])
        .context("could not set aside uncommitted changes")?
        .trim()
        .to_string();
    if stash.is_empty() {
        return Ok(None);
    }
    let stash_ref = autostash_ref(branch);
    git(cwd, &["update-ref", &stash_ref, &stash])
        .context("could not save uncommitted changes before setting them aside")?;
    if let Err(e) = git(cwd, &["reset", "--hard", "--quiet"]) {
        // The tree may be partly reset, but the ref already holds everything.
        bail!(
            "could not set aside uncommitted changes ({e:#}); they are saved at {stash} \
             (`git stash apply {stash}`)"
        );
    }
    Ok(Some(SetAside { stash, stash_ref }))
}

/// Put back what [`set_aside_changes`] took, keeping staged changes staged where
/// that still applies. A clean re-apply drops the private ref. A conflicted one
/// leaves git's markers on disk and keeps the ref, so whoever resolves the
/// conflict can still see the originals.
fn restore_changes(cwd: &Path, saved: SetAside) -> Result<UncommittedChanges> {
    let SetAside { stash, stash_ref } = saved;
    let saved_at = || format!("your uncommitted changes are saved at {stash}");
    let mut out = git_output(cwd, &["stash", "apply", "--index", &stash])
        .with_context(saved_at)?;
    // `--index` gives up before touching anything when the staged half no longer
    // applies on its own. Then restore everything unstaged, as `--autostash` does.
    if !out.status.success() && !has_unmerged_paths(cwd) && tracked_tree_is_clean(cwd) {
        out = git_output(cwd, &["stash", "apply", &stash]).with_context(saved_at)?;
    }
    if out.status.success() {
        // Best effort: a leftover ref costs nothing, a lost stash would.
        let _ = git(cwd, &["update-ref", "-d", &stash_ref]);
        return Ok(UncommittedChanges::Restored);
    }
    let files = unmerged_paths(cwd);
    if !files.is_empty() {
        return Ok(UncommittedChanges::Conflicted {
            files,
            stash,
            stash_ref,
        });
    }
    bail!(
        "could not re-apply your uncommitted changes: {}. They are saved at {stash} \
         (`git stash apply {stash}`)",
        combined_output(&out).trim()
    );
}

/// Source-control plugin boundary. The Git provider is the MVP built-in;
/// other VCS providers implement the same trait behind the same panel.
pub trait SourceControl: Send + Sync {
    fn detect(&self, cwd: &Path) -> bool;
    fn status(&self, cwd: &Path) -> Result<ScmStatus>;
    /// Discard every staged and unstaged change for one path. Tracked content
    /// is restored from HEAD; a path that did not exist at HEAD is removed.
    /// Implementations must reject paths outside the current change set.
    fn discard(&self, cwd: &Path, path: &str) -> Result<()>;
    /// Unified diff for one path. When `commit` is set, show that path's diff
    /// as introduced by the commit; otherwise diff the working tree (with
    /// `untracked` files diffed against /dev/null).
    fn diff(&self, cwd: &Path, path: &str, untracked: bool, commit: Option<&str>)
        -> Result<String>;
    /// Raw bytes of one file for inline preview (images in the diff panel).
    /// The working-tree version when `commit` is `None`; the version at that
    /// commit otherwise. `Ok(None)` means the file has no content at that
    /// version (added later, or deleted) — the caller shows the other side.
    /// A file of more than `max` bytes is an error, and isn't read.
    fn file_bytes(
        &self,
        cwd: &Path,
        path: &str,
        commit: Option<&str>,
        max: u64,
    ) -> Result<Option<Vec<u8>>>;
    /// Resolve a controlled revision expression (`HEAD`, `<hash>^`) to a bare
    /// commit hash, or `None` when it does not resolve (a root commit's parent,
    /// or `HEAD` in an empty repo). Never called with raw client input.
    fn resolve_commit(&self, cwd: &Path, rev: &str) -> Result<Option<String>>;
    fn log(&self, cwd: &Path, limit: usize) -> Result<Vec<Commit>>;
    /// Full detail (metadata + per-file churn) for a single commit.
    fn show(&self, cwd: &Path, hash: &str) -> Result<CommitDetail>;
    /// Local branch names and the current branch (`None` when detached).
    fn branches(&self, cwd: &Path) -> Result<(Vec<String>, Option<String>)>;
    /// Refresh every remote's tracking refs — the ones `status` reports, which
    /// are otherwise only as fresh as the last fetch. Touches no branch and no
    /// working tree: this only updates what we know the remotes hold.
    fn fetch(&self, cwd: &Path) -> Result<String>;
    /// Fast-forward-only pull of the current branch from its upstream. Never
    /// creates a merge commit or leaves the worktree in a conflicted state; if
    /// the branch has diverged it fails cleanly (the user can rebase instead).
    /// Returns git's combined stdout+stderr for display.
    fn pull(&self, cwd: &Path) -> Result<String>;
    /// Rebase the current branch onto `onto` (a local branch). Uncommitted
    /// tracked changes are set aside first and re-applied afterwards (untracked
    /// files just stay put). When a `resolver` is given and the rebase hits
    /// conflicts, it is driven to resolve them in place and the rebase continues.
    /// Only if resolution can't finish (or no resolver is given) is the rebase
    /// aborted, so the worktree goes back to where it started rather than being
    /// left half-rebased, uncommitted changes included. If re-applying the
    /// changes conflicts after a successful rebase, the markers are left on disk
    /// and reported as [`UncommittedChanges::Conflicted`].
    fn rebase(&self, cwd: &Path, onto: &str, resolver: Option<&dyn ConflictResolver>)
        -> Result<ScmOpReport>;
    /// Merge the current branch into `target` (a local branch). The merge runs in
    /// the target's worktree and reads only committed history. Uncommitted
    /// changes here are therefore neither included nor touched, and are reported
    /// as [`UncommittedChanges::LeftInPlace`]. When a `resolver` is given and the
    /// merge conflicts, it is driven to resolve them and the merge is committed.
    /// Otherwise (or if resolution can't finish) the merge is aborted so conflict
    /// files are not left in either worktree.
    fn merge_to_branch(
        &self,
        cwd: &Path,
        target: &str,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<ScmOpReport>;
    /// Push the current branch to `origin`, creating the remote branch and
    /// recording it as the upstream when it doesn't exist yet. Never forces:
    /// a diverged remote is rejected (non-fast-forward) and that error is
    /// surfaced. Returns git's combined stdout+stderr for display; auth and
    /// configuration failures come straight from git.
    fn push(&self, cwd: &Path) -> Result<String>;
}

pub struct GitSourceControl;

impl SourceControl for GitSourceControl {
    fn detect(&self, cwd: &Path) -> bool {
        matches!(
            git(cwd, &["rev-parse", "--is-inside-work-tree"]),
            Ok(out) if out.trim() == "true"
        )
    }

    fn status(&self, cwd: &Path) -> Result<ScmStatus> {
        if !self.detect(cwd) {
            return Ok(ScmStatus {
                is_repo: false,
                provider: "git".into(),
                branch: None,
                head: None,
                detached: false,
                changed_files: vec![],
                remotes: vec![],
                base: None,
            });
        }

        let branch = current_branch(cwd);
        let detached = branch.is_none();
        let head = git(cwd, &["rev-parse", "--short", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let porcelain = git(cwd, &["status", "--porcelain", "-z", "--untracked-files=all"])?;
        let changed_files = parse_porcelain(&porcelain);

        // Both only mean something relative to a branch: a detached HEAD tracks
        // no remote and has no reflog of its own to have recorded a base.
        let (remotes, base) = match branch.as_deref() {
            Some(b) => (remote_branches(cwd, b), base_commit(cwd, b)),
            None => (vec![], None),
        };

        Ok(ScmStatus {
            is_repo: true,
            provider: "git".into(),
            branch,
            head,
            detached,
            changed_files,
            remotes,
            base,
        })
    }

    fn discard(&self, cwd: &Path, path: &str) -> Result<()> {
        guard_path(path)?;
        if !self.detect(cwd) {
            bail!("not a git repository");
        }

        // Resolve the entry again at mutation time rather than trusting the
        // client to say whether it is tracked, untracked, or renamed. Besides
        // keeping those choices server-owned, exact membership makes this
        // endpoint incapable of deleting an arbitrary valid-looking path.
        let changed = self
            .status(cwd)?
            .changed_files
            .into_iter()
            .find(|file| file.path == path)
            .ok_or_else(|| anyhow!("path is not in the current change set: {path}"))?;

        if changed.untracked {
            remove_untracked_file(cwd, &changed.path)?;
            return Ok(());
        }

        let head = self.resolve_commit(cwd, "HEAD")?;
        let mut paths = vec![changed.path];
        if let Some(orig_path) = changed.orig_path {
            guard_path(&orig_path)?;
            paths.push(orig_path);
        }

        for changed_path in paths {
            let existed_at_head = head.as_deref().is_some_and(|hash| {
                git_ok(
                    cwd,
                    &["cat-file", "-e", &format!("{hash}:./{changed_path}")],
                )
            });
            if existed_at_head {
                // Restore both index and working tree so a staged change is
                // discarded just as completely as an unstaged one.
                git(
                    cwd,
                    &[
                        "restore",
                        "--source",
                        head.as_deref().expect("checked above"),
                        "--staged",
                        "--worktree",
                        "--",
                        &changed_path,
                    ],
                )?;
            } else {
                // A staged addition (including one in an unborn repository)
                // has no HEAD version to restore. Remove it from the index and
                // disk, matching the semantics used for an untracked file.
                git(
                    cwd,
                    &["rm", "-f", "--ignore-unmatch", "--", &changed_path],
                )?;
                remove_untracked_file(cwd, &changed_path)?;
            }
        }
        Ok(())
    }

    fn diff(
        &self,
        cwd: &Path,
        path: &str,
        untracked: bool,
        commit: Option<&str>,
    ) -> Result<String> {
        guard_path(path)?;
        if let Some(hash) = commit {
            // One file's change as introduced by a specific commit. `--format=`
            // drops the commit message so only the diff body is returned.
            guard_ref(hash)?;
            return git_allow_diff(cwd, &["show", "--no-color", "--format=", hash, "--", path]);
        }
        if untracked {
            // /dev/null diff shows the whole file as added; git exits 1 here.
            let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
            git_allow_diff(cwd, &["diff", "--no-index", "--", null, path])
        } else {
            // Everything changed vs HEAD (staged + unstaged).
            git_allow_diff(cwd, &["diff", "HEAD", "--", path])
        }
    }

    fn file_bytes(
        &self,
        cwd: &Path,
        path: &str,
        commit: Option<&str>,
        max: u64,
    ) -> Result<Option<Vec<u8>>> {
        guard_path(path)?;
        if let Some(hash) = commit {
            // The blob as it existed at that commit. The `./` prefix keeps the
            // path resolved relative to `cwd`, matching the working-tree branch
            // below rather than defaulting to the repo root.
            guard_ref(hash)?;
            let blob = format!("{hash}:./{path}");
            let read = |args: &[&str]| {
                git_command(cwd, args)
                    .output()
                    .map_err(|e| anyhow!("failed to run git: {e}"))
            };
            // The size first: `git show` would hand over a blob of any size.
            let size = read(&["cat-file", "-s", &blob])?;
            // git ran but the path isn't present at that commit (added later, or
            // this is the parent side of an addition): an absent version, not an
            // error — the caller renders only the other side of the diff.
            if !size.status.success() {
                return Ok(None);
            }
            let size: u64 = String::from_utf8_lossy(&size.stdout).trim().parse()?;
            if size > max {
                bail!("file too large to preview");
            }
            let output = read(&["show", &blob])?;
            return Ok(output.status.success().then_some(output.stdout));
        }
        // Working-tree version, straight from disk. `guard_path` already blocked
        // `..` and absolute paths; canonicalizing the result and confining it to
        // `cwd` additionally stops a symlink committed in the repo from serving a
        // file outside the session's working directory.
        let abs = cwd.join(path);
        let real = match crate::util::canonicalize(&abs) {
            Ok(p) => p,
            // A deleted file has no working-tree version — absent, not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow!("resolve {path}: {e}")),
        };
        let root = crate::util::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        if !real.starts_with(&root) {
            bail!("path escapes the working directory");
        }
        let meta = std::fs::metadata(&real).map_err(|e| anyhow!("stat {path}: {e}"))?;
        if meta.len() > max {
            bail!("file too large to preview");
        }
        Ok(Some(
            std::fs::read(&real).map_err(|e| anyhow!("read {path}: {e}"))?,
        ))
    }

    fn resolve_commit(&self, cwd: &Path, rev: &str) -> Result<Option<String>> {
        // `--verify --quiet` exits non-zero with empty output when the rev does
        // not resolve. Peeling with `^{commit}` guarantees a commit hash out.
        let output = git_command(
            cwd,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{rev}^{{commit}}"),
            ],
        )
        .output()
        .map_err(|e| anyhow!("failed to run git: {e}"))?;
        if !output.status.success() {
            return Ok(None);
        }
        let hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(if hash.is_empty() { None } else { Some(hash) })
    }

    fn log(&self, cwd: &Path, limit: usize) -> Result<Vec<Commit>> {
        if !self.detect(cwd) {
            return Ok(vec![]);
        }
        // Unit-separator-delimited fields, one commit per line.
        let fmt = "%H%x1f%h%x1f%s%x1f%an%x1f%ct%x1f%P";
        let out = git(
            cwd,
            &[
                "log",
                &format!("--pretty=format:{fmt}"),
                "-n",
                &limit.to_string(),
            ],
        )?;
        let mut commits = Vec::new();
        for line in out.lines() {
            let f: Vec<&str> = line.split('\u{1f}').collect();
            if f.len() < 6 {
                continue;
            }
            commits.push(Commit {
                hash: f[0].to_string(),
                short: f[1].to_string(),
                subject: f[2].to_string(),
                author: f[3].to_string(),
                timestamp: f[4].parse().unwrap_or(0),
                parents: f[5].split_whitespace().map(|s| s.to_string()).collect(),
            });
        }
        Ok(commits)
    }

    fn show(&self, cwd: &Path, hash: &str) -> Result<CommitDetail> {
        guard_ref(hash)?;
        // Metadata fields are unit-separated and terminated by a record
        // separator (\x1e); the `--numstat` block follows on the next lines.
        // `%b` (body) may contain newlines, so the \x1e is what marks its end.
        let fmt = "%H%x1f%h%x1f%s%x1f%an%x1f%ae%x1f%ct%x1f%P%x1f%b%x1e";
        let out = git(
            cwd,
            &[
                "show",
                "--no-color",
                "--numstat",
                "-z",
                &format!("--format=format:{fmt}"),
                hash,
            ],
        )?;
        parse_show(&out).ok_or_else(|| anyhow!("could not parse commit {hash}"))
    }

    fn branches(&self, cwd: &Path) -> Result<(Vec<String>, Option<String>)> {
        if !self.detect(cwd) {
            return Ok((vec![], None));
        }
        let out = git(cwd, &["branch", "--format=%(refname:short)"])?;
        let branches: Vec<String> = out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        Ok((branches, current_branch(cwd)))
    }

    fn fetch(&self, cwd: &Path) -> Result<String> {
        if !self.detect(cwd) {
            bail!("not a git repository");
        }
        // Pre-empt a silently successful no-op: `git fetch` with no remotes
        // exits zero having done nothing, which would report as a fetch that
        // worked when there was never anywhere to fetch from.
        if git(cwd, &["remote"])?.trim().is_empty() {
            bail!(
                "no remotes are configured, so there is nothing to fetch. \
                 Add one with `git remote add origin <url>` first."
            );
        }
        // `--prune` drops tracking refs whose branch is gone upstream, so a
        // branch deleted on the remote stops being reported as living there.
        // Only refs under refs/remotes/ are touched — no local branch, and no
        // working tree. Credential prompts are disarmed by `git_command`.
        let out = git_output(cwd, &["fetch", "--all", "--prune"])?;
        if out.status.success() {
            Ok(combined_output(&out))
        } else {
            bail!("git fetch failed: {}", combined_output(&out).trim());
        }
    }

    fn pull(&self, cwd: &Path) -> Result<String> {
        if !self.detect(cwd) {
            bail!("not a git repository");
        }
        // Only a branch with somewhere to pull *from* can be pulled. Prefer the
        // configured upstream; if none is set (common for local-only session
        // branches) fall back to origin/<same-name> when it has been fetched
        // before. Otherwise there is genuinely nothing to pull, so say so
        // plainly instead of surfacing git's multi-line tracking-info error.
        let has_upstream = git(
            cwd,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        )
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

        let out = if has_upstream {
            git_output(cwd, &["pull", "--ff-only"])?
        } else {
            let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?
                .trim()
                .to_string();
            if branch.is_empty() || branch == "HEAD" {
                bail!("cannot pull: HEAD is detached");
            }
            if remote_tracking_exists(cwd, "origin", &branch) {
                git_output(cwd, &["pull", "--ff-only", "origin", &branch])?
            } else {
                bail!(
                    "current branch '{branch}' is not tracking a remote branch, so there is \
                     nothing to pull. Push it first (git push -u), or use Rebase to bring in \
                     another branch's commits."
                );
            }
        };

        if out.status.success() {
            Ok(combined_output(&out))
        } else {
            bail!("git pull failed: {}", combined_output(&out).trim());
        }
    }

    fn rebase(
        &self,
        cwd: &Path,
        onto: &str,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<ScmOpReport> {
        if !self.detect(cwd) {
            bail!("not a git repository");
        }
        guard_branch(onto)?;
        // Only rebase onto a branch that actually exists here. Beyond catching
        // typos, the exact-match membership check makes argument/option
        // injection impossible even though `onto` reaches git positionally.
        let (branches, head) = self.branches(cwd)?;
        if !branches.iter().any(|b| b == onto) {
            bail!("unknown branch: {onto}");
        }
        if head.as_deref() == Some(onto) {
            bail!("cannot rebase a branch onto itself");
        }
        // Checked before anything moves. A rebase that fails on an existing one
        // falls through to `rebase --abort`, which would throw away the user's
        // own paused rebase, and setting changes aside would reset a paused merge.
        if let Some(op) = operation_in_progress(cwd) {
            bail!("a {op} is already in progress in this worktree; finish or abort it first");
        }
        let source = head.unwrap_or_else(|| "HEAD".to_string());

        let saved = set_aside_changes(cwd, &source, "rebase")?;
        let result = rebase_clean_tree(cwd, onto, &source, resolver);
        let Some(saved) = saved else {
            return result.map(|output| ScmOpReport {
                output,
                uncommitted: None,
            });
        };
        // Re-apply on every path. A failed rebase has been aborted back to the
        // commit the changes were made on, so they go back exactly as they were.
        let restored = restore_changes(cwd, saved);
        match (result, restored) {
            (Ok(output), Ok(uncommitted)) => Ok(ScmOpReport {
                output,
                uncommitted: Some(uncommitted),
            }),
            (Ok(_), Err(e)) => Err(e.context(format!("rebased onto {onto}"))),
            // Restored or not, the rebase's own failure is the error, and it keeps
            // its type: a `RebaseConflict` still reaches the client as a 409.
            (Err(e), Ok(UncommittedChanges::Conflicted { files, stash, .. })) => Err(e.context(
                format!(
                    "the rebase was aborted, but re-applying your uncommitted changes conflicted in \
                     {}; the originals are saved at {stash}",
                    files.join(", ")
                ),
            )),
            (Err(e), Ok(_)) => Err(e),
            (Err(e), Err(restore)) => Err(e.context(format!("{restore:#}"))),
        }
    }

    fn merge_to_branch(
        &self,
        cwd: &Path,
        target: &str,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<ScmOpReport> {
        if !self.detect(cwd) {
            bail!("not a git repository");
        }
        guard_branch(target)?;
        let (branches, head) = self.branches(cwd)?;
        if !branches.iter().any(|b| b == target) {
            bail!("unknown branch: {target}");
        }
        let source = head.ok_or_else(|| anyhow!("cannot merge to branch: HEAD is detached"))?;
        if source == target {
            bail!("cannot merge a branch into itself");
        }
        // The merge reads `source` as a committed ref and runs in the target's
        // worktree, so uncommitted changes here are not part of it. There is
        // nothing to set aside: they stay exactly where they are.
        let uncommitted = worktree_has_changes(cwd)?.then_some(UncommittedChanges::LeftInPlace);
        let report = |output: String| ScmOpReport {
            output,
            uncommitted: uncommitted.clone(),
        };

        let mut temp_path = None;
        let merge_dir = match workspace::worktree_for_branch(cwd, target)? {
            Some((path, _)) => PathBuf::from(path),
            None => {
                let path = temp_op_worktree_path("merge", target);
                let path_str = path_arg(&path)?;
                git(cwd, &["worktree", "add", path_str, target]).map_err(|e| {
                    anyhow!("could not create temporary worktree for `{target}`: {e}")
                })?;
                temp_path = Some(path.clone());
                path
            }
        };

        if let Err(e) = ensure_clean_worktree(&merge_dir, &format!("target branch `{target}`")) {
            cleanup_temp_worktree(cwd, temp_path.as_deref());
            return Err(e);
        }

        let out = match git_output(&merge_dir, &["merge", "--no-edit", &source]) {
            Ok(out) => out,
            Err(e) => {
                cleanup_temp_worktree(cwd, temp_path.as_deref());
                return Err(e);
            }
        };
        let output = combined_output(&out);
        if out.status.success() {
            let message = if output.trim().is_empty() {
                format!("Merged {source} into {target}.")
            } else {
                format!("Merged {source} into {target}.\n{output}")
            };
            if let Err(e) = remove_temp_worktree(cwd, temp_path.as_deref()) {
                return Ok(report(format!(
                    "{message}\n\nWarning: could not remove temporary worktree: {e:#}"
                )));
            }
            return Ok(report(message));
        }

        let had_conflicts = has_unmerged_paths(&merge_dir) || output.contains("CONFLICT");
        if had_conflicts {
            // Given a resolver, try to auto-resolve and commit before giving up.
            if let Some(resolver) = resolver {
                match resolve_merge(&merge_dir, resolver) {
                    Ok(()) => {
                        let message =
                            format!("Merged {source} into {target} (conflicts auto-resolved).");
                        if let Err(e) = remove_temp_worktree(cwd, temp_path.as_deref()) {
                            return Ok(report(format!(
                                "{message}\n\nWarning: could not remove temporary worktree: {e:#}"
                            )));
                        }
                        return Ok(report(message));
                    }
                    Err(e) => {
                        let _ = git_output(&merge_dir, &["merge", "--abort"]);
                        cleanup_temp_worktree(cwd, temp_path.as_deref());
                        return Err(MergeConflict {
                            source_branch: source,
                            target: target.to_string(),
                            output: format!("{output}\ncould not auto-resolve: {e:#}"),
                        }
                        .into());
                    }
                }
            }
            let _ = git_output(&merge_dir, &["merge", "--abort"]);
            cleanup_temp_worktree(cwd, temp_path.as_deref());
            return Err(MergeConflict {
                source_branch: source,
                target: target.to_string(),
                output,
            }
            .into());
        }
        let _ = git_output(&merge_dir, &["merge", "--abort"]);
        cleanup_temp_worktree(cwd, temp_path.as_deref());
        bail!(
            "git merge {source} into {target} failed (merge aborted): {}",
            output.trim()
        );
    }

    fn push(&self, cwd: &Path) -> Result<String> {
        if !self.detect(cwd) {
            bail!("not a git repository");
        }
        let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?
            .trim()
            .to_string();
        if branch.is_empty() || branch == "HEAD" {
            bail!("cannot push: HEAD is detached");
        }
        // The branch name comes from git itself, but it reaches `git push`
        // positionally after `origin`; guarding is cheap defence in depth.
        guard_branch(&branch)?;

        // Pre-empt git's cryptic "'origin' does not appear to be a git
        // repository" with a message that says what to do about it.
        if !remote_exists(cwd, "origin") {
            bail!(
                "no 'origin' remote is configured, so there is nowhere to push. \
                 Add one with `git remote add origin <url>` first."
            );
        }

        // `--set-upstream` creates the remote branch when it doesn't exist yet
        // and records origin/<branch> as the upstream, so a later Pull has
        // somewhere to pull from. An existing remote branch is fast-forwarded;
        // a diverged one is rejected (non-fast-forward) and surfaced rather
        // than forced. Credential prompts are disarmed by `git_command`.
        let out = git_output(cwd, &["push", "--set-upstream", "origin", &branch])?;
        if out.status.success() {
            Ok(combined_output(&out))
        } else {
            bail!("git push failed: {}", combined_output(&out).trim());
        }
    }
}

/// Parse the `git show --numstat --format=…\x1e` output into a `CommitDetail`.
fn parse_show(out: &str) -> Option<CommitDetail> {
    let (header, rest) = out.split_once('\u{1e}')?;
    let f: Vec<&str> = header.split('\u{1f}').collect();
    if f.len() < 8 {
        return None;
    }

    let mut files = Vec::new();
    let (mut additions, mut deletions) = (0u64, 0u64);
    // The `-z` numstat block, after the newline git puts before it: each entry
    // is `<add>\t<del>\t<path>\0`, or for a rename `<add>\t<del>\t\0<old>\0<new>\0`.
    // Names come verbatim. Without `-z` git quotes a name holding a non-ASCII
    // character and writes a rename as `dir/{old => new}`, which a name with
    // ` => ` or braces in it can't be told apart from.
    let mut fields = rest.trim_start_matches('\n').split('\0');
    while let Some(entry) = fields.next() {
        let mut cols = entry.splitn(3, '\t');
        let (Some(a), Some(d), Some(p)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let (path, orig_path) = if p.is_empty() {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                break;
            };
            (new.to_string(), Some(old.to_string()))
        } else {
            (p.to_string(), None)
        };
        let add = a.parse::<u64>().ok();
        let del = d.parse::<u64>().ok();
        additions += add.unwrap_or(0);
        deletions += del.unwrap_or(0);
        files.push(CommitFileStat {
            path,
            orig_path,
            additions: add,
            deletions: del,
        });
    }

    Some(CommitDetail {
        hash: f[0].to_string(),
        short: f[1].to_string(),
        subject: f[2].to_string(),
        author: f[3].to_string(),
        email: f[4].to_string(),
        timestamp: f[5].parse().unwrap_or(0),
        parents: f[6].split_whitespace().map(|s| s.to_string()).collect(),
        body: f[7].trim_end().to_string(),
        files,
        additions,
        deletions,
    })
}

/// Parse `git status --porcelain -z` (v1) into changed-file entries.
///
/// `-z` because without it git quotes any name holding a space or a non-ASCII
/// character (`?? "reports/TTS landscape.md"`), and the quoted spelling names
/// no file: the preview, the diff and discard all failed on it. With `-z` each
/// entry is `XY <path>\0`, the name verbatim, and a rename or copy is
/// `XY <new>\0<old>\0`.
fn parse_porcelain(text: &str) -> Vec<ChangedFile> {
    let mut out = Vec::new();
    let mut fields = text.split('\0');
    while let Some(entry) = fields.next() {
        let b = entry.as_bytes();
        if b.len() < 4 || !b[0].is_ascii() || !b[1].is_ascii() || b[2] != b' ' {
            continue;
        }
        let (x, y) = (b[0] as char, b[1] as char);
        let path = entry[3..].to_string();
        let untracked = x == '?' && y == '?';
        let staged = !untracked && x != ' ' && x != '?';

        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            fields.next().filter(|p| !p.is_empty()).map(str::to_string)
        } else {
            None
        };

        // Prefer the worktree status letter, then the index status letter.
        let status = if untracked {
            "?".to_string()
        } else if y != ' ' {
            y.to_ascii_uppercase().to_string()
        } else {
            x.to_ascii_uppercase().to_string()
        };

        out.push(ChangedFile {
            path,
            status,
            staged,
            untracked,
            orig_path,
        });
    }
    out
}

/// The checked-out branch name, or `None` when detached (or unreadable —
/// `git` failing degrades to the detached presentation, not an error).
pub(crate) fn current_branch(cwd: &Path) -> Option<String> {
    let raw = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_default()
        .trim()
        .to_string();
    if raw == "HEAD" || raw.is_empty() {
        None
    } else {
        Some(raw)
    }
}

/// Each configured remote's tip for `branch`. Read from the remote-tracking
/// refs, so this is the remote as of the last fetch and costs no network — the
/// panel polls this every couple of seconds and must stay cheap. A remote that
/// doesn't have the branch is skipped rather than listed as empty: there is no
/// commit of its to show.
fn remote_branches(cwd: &Path, branch: &str) -> Vec<RemoteBranch> {
    if guard_branch(branch).is_err() {
        return vec![];
    }
    let Ok(configured) = git(cwd, &["remote"]) else {
        return vec![];
    };
    let remotes: Vec<&str> = configured
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();

    // The upstream decides which ref we report for *its* remote, because it may
    // name a different branch there (a local `fix` tracking `origin/main`). The
    // other remotes have nothing configured, so the same-named branch is the
    // only sensible counterpart to look for.
    let upstream = upstream_branch(cwd, &remotes);

    let mut out = Vec::new();
    for remote in remotes {
        let remote_branch = match &upstream {
            Some((r, b)) if r == remote => b.clone(),
            _ => branch.to_string(),
        };
        let refname = format!("refs/remotes/{remote}/{remote_branch}");
        let Some(head) = short_hash(cwd, &refname) else {
            continue;
        };
        let (behind, ahead) = ahead_behind(cwd, &refname).unwrap_or((0, 0));
        out.push(RemoteBranch {
            remote: remote.to_string(),
            branch: remote_branch,
            head,
            ahead,
            behind,
            upstream: matches!(&upstream, Some((r, _)) if r == remote),
        });
    }
    out
}

/// The current branch's upstream split into (remote, branch): `origin/main` →
/// `("origin", "main")`. Split against the configured remote names rather than
/// on the first `/`, since a branch name may itself contain slashes.
fn upstream_branch(cwd: &Path, remotes: &[&str]) -> Option<(String, String)> {
    let full = git(
        cwd,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .ok()?;
    let full = full.trim();
    remotes.iter().find_map(|remote| {
        full.strip_prefix(&format!("{remote}/"))
            .map(|branch| (remote.to_string(), branch.to_string()))
    })
}

/// Short hash of a ref, or `None` when it doesn't exist locally.
fn short_hash(cwd: &Path, refname: &str) -> Option<String> {
    git(cwd, &["rev-parse", "--short", "--verify", "--quiet", refname])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// How far HEAD sits from `refname`: `(behind, ahead)` — commits the ref has
/// that HEAD doesn't, then commits HEAD has that it doesn't.
fn ahead_behind(cwd: &Path, refname: &str) -> Option<(u32, u32)> {
    let out = git(
        cwd,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{refname}...HEAD"),
        ],
    )
    .ok()?;
    let mut counts = out.split_whitespace();
    let behind = counts.next()?.parse().ok()?;
    let ahead = counts.next()?.parse().ok()?;
    Some((behind, ahead))
}

/// Where `branch` is based — the commit it was created at, or the one it was
/// most recently rebased onto.
///
/// The branch's reflog is the only place git records either event, so that is
/// what we read. Entries come newest-first and the first match wins, which is
/// exactly why a rebase supersedes the spawn point: the branch is no longer
/// based where it started.
///
/// Everything is computed relative to `branch` itself (never HEAD), so this is
/// correct for any local branch from any worktree of the repo — the right-panel
/// status path calls it for the checked-out branch (where `branch == HEAD`), and
/// the workspace branch-overview calls it for every branch at once.
pub(crate) fn base_commit(cwd: &Path, branch: &str) -> Option<BaseCommit> {
    if guard_branch(branch).is_err() {
        return None;
    }
    // `%H` is the value the ref took *after* the entry — for a "Created from"
    // entry that is the commit the branch started at. A rebase names its new
    // base in the message instead, since `%H` there is the replayed tip.
    let reflog = git(
        cwd,
        &[
            "reflog",
            "show",
            "--format=%H%x1f%gs",
            &format!("refs/heads/{branch}"),
        ],
    )
    .ok()?;
    let (hash, kind) = reflog.lines().find_map(|line| {
        let (value, message) = line.split_once('\u{1f}')?;
        if let Some(onto) = rebase_onto(message) {
            Some((onto.to_string(), BaseKind::Rebased))
        } else if message.starts_with("branch: Created from") && is_commit_hash(value) {
            Some((value.to_string(), BaseKind::Spawned))
        } else {
            None
        }
    })?;

    // A `git reset` moves a branch without writing a base-establishing entry, so
    // the one we just found can describe history the branch no longer sits on.
    // Report a base only when the branch is genuinely built on top of it.
    if !git_ok(cwd, &["merge-base", "--is-ancestor", &hash, branch]) {
        return None;
    }

    let meta = git(cwd, &["show", "-s", "--format=%h%x1f%s", &hash]).ok()?;
    let (short, subject) = meta.trim_end().split_once('\u{1f}')?;
    let ahead = git(cwd, &["rev-list", "--count", &format!("{hash}..{branch}")])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    // What the base *is* today, when a ref still names it: "master" reads far
    // better than a bare hash. The branch itself is excluded — a session that
    // hasn't committed yet sits exactly on its base, and naming itself there
    // says nothing.
    let refs = git(
        cwd,
        &[
            "for-each-ref",
            "--points-at",
            &hash,
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .map(|out| {
        out.lines()
            .map(|l| l.trim().to_string())
            .filter(|r| !r.is_empty() && r != branch)
            .collect()
    })
    .unwrap_or_default();

    Some(BaseCommit {
        hash,
        short: short.to_string(),
        subject: subject.to_string(),
        kind,
        refs,
        ahead,
    })
}

/// Number of commits reachable from `branch` but from no *other* ref — the work
/// that would be lost if the branch were deleted, i.e. commits that have been
/// merged nowhere else. The branch's own same-named remote-tracking ref
/// (`origin/<branch>`) is treated as the same line of history (a backup, not a
/// merge elsewhere) and does not count. With no other refs at all, every commit
/// on the branch is unmerged.
pub(crate) fn unmerged_commit_count(cwd: &Path, branch: &str) -> u32 {
    if guard_branch(branch).is_err() {
        return 0;
    }
    let Ok(refs_out) = git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    ) else {
        return 0;
    };
    let own_head = format!("refs/heads/{branch}");
    let own_remote_suffix = format!("/{branch}");
    let others: Vec<String> = refs_out
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty() && *r != own_head)
        // Skip the branch's own remote-tracking ref (refs/remotes/<remote>/<branch>):
        // pushing is backup, not a merge into another line of work.
        .filter(|r| !(r.starts_with("refs/remotes/") && r.ends_with(&own_remote_suffix)))
        .map(String::from)
        .collect();

    // `git rev-list --count <branch> ^other1 ^other2 …`. All the `^refs` come
    // straight from git, and `branch` is guarded, so nothing here is injectable.
    let mut args: Vec<String> = vec!["rev-list".into(), "--count".into(), branch.to_string()];
    args.extend(others.iter().map(|r| format!("^{r}")));
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git(cwd, &arg_refs)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Merge `source` into `target` (both local branches) from the repo at `root` —
/// the workspace-level counterpart to [`GitSourceControl::merge_to_branch`], in
/// which neither branch need be the checked-out one. `source` is read as a
/// committed ref, so it needs no worktree; `target` is merged into inside its own
/// worktree (an existing one, else a temporary one removed afterwards). A
/// conflicting merge is aborted so no worktree is left dirty.
pub(crate) fn merge_branches(
    root: &Path,
    source: &str,
    target: &str,
    resolver: Option<&dyn ConflictResolver>,
) -> Result<String> {
    guard_branch(source)?;
    guard_branch(target)?;
    if source == target {
        bail!("cannot merge a branch into itself");
    }
    let (branches, _head) = GitSourceControl.branches(root)?;
    if !branches.iter().any(|b| b == source) {
        bail!("unknown branch: {source}");
    }
    if !branches.iter().any(|b| b == target) {
        bail!("unknown branch: {target}");
    }

    let mut temp_path = None;
    let merge_dir = match workspace::worktree_for_branch(root, target)? {
        Some((path, _)) => PathBuf::from(path),
        None => {
            let path = temp_op_worktree_path("merge", target);
            let path_str = path_arg(&path)?;
            git(root, &["worktree", "add", path_str, target]).map_err(|e| {
                anyhow!("could not create temporary worktree for `{target}`: {e}")
            })?;
            temp_path = Some(path.clone());
            path
        }
    };

    if let Err(e) = ensure_clean_worktree(&merge_dir, &format!("target branch `{target}`")) {
        cleanup_temp_worktree(root, temp_path.as_deref());
        return Err(e);
    }

    let out = match git_output(&merge_dir, &["merge", "--no-edit", source]) {
        Ok(out) => out,
        Err(e) => {
            cleanup_temp_worktree(root, temp_path.as_deref());
            return Err(e);
        }
    };
    let output = combined_output(&out);
    if out.status.success() {
        let message = if output.trim().is_empty() {
            format!("Merged {source} into {target}.")
        } else {
            format!("Merged {source} into {target}.\n{output}")
        };
        if let Err(e) = remove_temp_worktree(root, temp_path.as_deref()) {
            return Ok(format!(
                "{message}\n\nWarning: could not remove temporary worktree: {e:#}"
            ));
        }
        return Ok(message);
    }

    let had_conflicts = has_unmerged_paths(&merge_dir) || output.contains("CONFLICT");
    if had_conflicts {
        if let Some(resolver) = resolver {
            match resolve_merge(&merge_dir, resolver) {
                Ok(()) => {
                    let message =
                        format!("Merged {source} into {target} (conflicts auto-resolved).");
                    if let Err(e) = remove_temp_worktree(root, temp_path.as_deref()) {
                        return Ok(format!(
                            "{message}\n\nWarning: could not remove temporary worktree: {e:#}"
                        ));
                    }
                    return Ok(message);
                }
                Err(e) => {
                    let _ = git_output(&merge_dir, &["merge", "--abort"]);
                    cleanup_temp_worktree(root, temp_path.as_deref());
                    return Err(MergeConflict {
                        source_branch: source.to_string(),
                        target: target.to_string(),
                        output: format!("{output}\ncould not auto-resolve: {e:#}"),
                    }
                    .into());
                }
            }
        }
        let _ = git_output(&merge_dir, &["merge", "--abort"]);
        cleanup_temp_worktree(root, temp_path.as_deref());
        return Err(MergeConflict {
            source_branch: source.to_string(),
            target: target.to_string(),
            output,
        }
        .into());
    }
    let _ = git_output(&merge_dir, &["merge", "--abort"]);
    cleanup_temp_worktree(root, temp_path.as_deref());
    bail!(
        "git merge {source} into {target} failed (merge aborted): {}",
        output.trim()
    );
}

/// Rebase local branch `branch` onto `onto` in the repo at `root` — the
/// workspace-level counterpart to [`GitSourceControl::rebase`], in which the
/// branch need not be checked out. If it already has a worktree the rebase runs
/// there; otherwise a temporary worktree is created for it and removed afterwards.
/// Any failure aborts the rebase so no worktree is left mid-rebase.
pub(crate) fn rebase_branch(
    root: &Path,
    branch: &str,
    onto: &str,
    resolver: Option<&dyn ConflictResolver>,
) -> Result<String> {
    guard_branch(branch)?;
    guard_branch(onto)?;
    if branch == onto {
        bail!("cannot rebase a branch onto itself");
    }
    let (branches, _head) = GitSourceControl.branches(root)?;
    if !branches.iter().any(|b| b == branch) {
        bail!("unknown branch: {branch}");
    }
    if !branches.iter().any(|b| b == onto) {
        bail!("unknown branch: {onto}");
    }

    let mut temp_path = None;
    let dir = match workspace::worktree_for_branch(root, branch)? {
        Some((path, _)) => PathBuf::from(path),
        None => {
            let path = temp_op_worktree_path("rebase", branch);
            let path_str = path_arg(&path)?;
            git(root, &["worktree", "add", path_str, branch]).map_err(|e| {
                anyhow!("could not create temporary worktree for `{branch}`: {e}")
            })?;
            temp_path = Some(path.clone());
            path
        }
    };

    if let Err(e) = ensure_clean_worktree(&dir, &format!("branch `{branch}`")) {
        cleanup_temp_worktree(root, temp_path.as_deref());
        return Err(e);
    }

    match git_output(&dir, &["rebase", onto]) {
        Ok(out) if out.status.success() => {
            let output = combined_output(&out);
            let message = format!("Rebased {branch} onto {onto}.");
            if let Err(e) = remove_temp_worktree(root, temp_path.as_deref()) {
                return Ok(format!(
                    "{message}\n\nWarning: could not remove temporary worktree: {e:#}"
                ));
            }
            Ok(if output.trim().is_empty() {
                message
            } else {
                format!("{message}\n{output}")
            })
        }
        Ok(out) => {
            let output = combined_output(&out);
            if let (Some(resolver), true) = (resolver, rebase_in_progress(&dir)) {
                match resolve_rebase(&dir, resolver) {
                    Ok(()) => {
                        let message =
                            format!("Rebased {branch} onto {onto} (conflicts auto-resolved).");
                        if let Err(e) = remove_temp_worktree(root, temp_path.as_deref()) {
                            return Ok(format!(
                                "{message}\n\nWarning: could not remove temporary worktree: {e:#}"
                            ));
                        }
                        return Ok(message);
                    }
                    Err(e) => {
                        let _ = git_output(&dir, &["rebase", "--abort"]);
                        cleanup_temp_worktree(root, temp_path.as_deref());
                        bail!("git rebase {branch} onto {onto} failed; could not auto-resolve (rebase aborted): {e:#}");
                    }
                }
            }
            let _ = git_output(&dir, &["rebase", "--abort"]);
            cleanup_temp_worktree(root, temp_path.as_deref());
            bail!(
                "git rebase {branch} onto {onto} failed (rebase aborted): {}",
                output.trim()
            );
        }
        Err(e) => {
            let _ = git_output(&dir, &["rebase", "--abort"]);
            cleanup_temp_worktree(root, temp_path.as_deref());
            Err(e)
        }
    }
}

/// The commit a rebase reflog entry landed the branch on. Covers the plain,
/// interactive and `--onto` forms, which differ only in the message's prefix:
/// `rebase (finish): refs/heads/x onto <hash>`.
fn rebase_onto(message: &str) -> Option<&str> {
    if !message.starts_with("rebase") {
        return None;
    }
    let onto = message.rsplit_once(" onto ")?.1.trim();
    is_commit_hash(onto).then_some(onto)
}

/// Whether git exits zero — for the predicate subcommands (`--is-ancestor`),
/// where a non-zero exit is an answer rather than a failure.
fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    git_output(cwd, args)
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Every git invocation in this module, built in one place.
///
/// The env is the point. `GIT_TERMINAL_PROMPT=0` makes a missing or expired
/// credential fail fast with git's own message instead of blocking the child on
/// an interactive prompt that nothing in a daemon will ever answer — a hang that
/// wedges the `spawn_blocking` worker running it, not just the request. Setting
/// it per-call was the bug: `fetch` and `push` remembered, `pull` (which reaches
/// the network just as surely) did not. A helper nobody can forget is the fix.
///
/// It is set for local operations too. They never prompt, so it costs nothing
/// there, and the guarantee is worth more than the exception: any git call added
/// later inherits it, whether or not its author thought about credentials.
fn git_command(cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = git_command(cwd, args)
        .output()
        .map_err(|e| anyhow!("failed to run git: {e}"))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run git and return the raw `Output` (both streams, exit status) without
/// treating a non-zero exit as an error. Used by pull/rebase, which want git's
/// message on both success and failure and decide how to react themselves.
pub(crate) fn git_output(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    git_command(cwd, args)
        .output()
        .map_err(|e| anyhow!("failed to run git: {e}"))
}

/// Whether `refs/remotes/<remote>/<branch>` exists locally (i.e. the branch has
/// been fetched before). Checked without touching the network so pull can pick
/// a fallback source for a branch whose tracking config was never set.
fn remote_tracking_exists(cwd: &Path, remote: &str, branch: &str) -> bool {
    git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/remotes/{remote}/{branch}"),
        ],
    )
    .map(|s| !s.trim().is_empty())
    .unwrap_or(false)
}

/// Whether a remote by this name is configured. Checked so push can give a
/// friendly "no origin" message instead of git's raw "does not appear to be a
/// git repository" when the remote is missing.
fn remote_exists(cwd: &Path, remote: &str) -> bool {
    git(cwd, &["remote"])
        .map(|out| out.lines().any(|l| l.trim() == remote))
        .unwrap_or(false)
}

fn ensure_clean_worktree(cwd: &Path, label: &str) -> Result<()> {
    let out = git(cwd, &["status", "--porcelain", "--untracked-files=all"])?;
    if !out.trim().is_empty() {
        bail!("{label} has uncommitted changes; commit or stash them before merging");
    }
    Ok(())
}

fn has_unmerged_paths(cwd: &Path) -> bool {
    git(cwd, &["diff", "--name-only", "--diff-filter=U"])
        .map(|out| !out.trim().is_empty())
        .unwrap_or(false)
}

fn temp_op_worktree_path(op: &str, branch: &str) -> PathBuf {
    let safe_branch: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "asm-{op}-{safe_branch}-{}-{now}",
        std::process::id()
    ))
}

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow!("non-UTF8 worktree path"))
}

fn remove_temp_worktree(root: &Path, path: Option<&Path>) -> Result<()> {
    if let Some(path) = path {
        git(root, &["worktree", "remove", "--force", path_arg(path)?])?;
    }
    Ok(())
}

fn cleanup_temp_worktree(root: &Path, path: Option<&Path>) {
    let _ = remove_temp_worktree(root, path);
}

/// Merge git's stdout and stderr into one human-readable blob. Porcelain like
/// "Already up to date." lands on stdout; progress ("From …", conflict notes)
/// on stderr — the panel wants both.
fn combined_output(out: &std::process::Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.trim().is_empty() {
        if !s.is_empty() && !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str(&err);
    }
    s.trim_end().to_string()
}

/// Like `git`, but tolerates exit code 1 (used by diff, which returns 1 when
/// there are differences — notably `--no-index`).
fn git_allow_diff(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = git_command(cwd, args)
        .output()
        .map_err(|e| anyhow!("failed to run git: {e}"))?;
    match output.status.code() {
        Some(0) | Some(1) => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        _ => bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Reject path arguments that could escape the repository.
fn guard_path(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("empty path");
    }
    // Not just `is_absolute()`: on Windows `\etc\passwd` (rooted, no drive) and
    // `C:passwd` (a drive, no root) are both "relative", yet `cwd.join()` of
    // either lands outside `cwd`. Any root or prefix component escapes.
    if Path::new(path).is_absolute()
        || Path::new(path)
            .components()
            .any(|c| matches!(c, std::path::Component::RootDir | std::path::Component::Prefix(_)))
    {
        bail!("absolute paths are not allowed");
    }
    if path.split(['/', '\\']).any(|c| c == "..") {
        bail!("path traversal is not allowed");
    }
    Ok(())
}

/// Delete exactly one untracked/new file through Git's own path handling. With
/// no `-d`, clean is deliberately non-recursive: it removes a leaf file or
/// symlink but refuses untracked directories and nested repositories.
fn remove_untracked_file(cwd: &Path, path: &str) -> Result<()> {
    guard_path(path)?;
    git(cwd, &["clean", "-f", "--", path])?;
    if GitSourceControl
        .status(cwd)?
        .changed_files
        .iter()
        .any(|file| file.path == path)
    {
        bail!("Git refused to remove file: {path}");
    }
    Ok(())
}

/// Reject anything that isn't a bare commit hash. The value reaches git as a
/// positional argument, so restricting it to hex digits blocks both option
/// injection (a leading `-`) and revision expressions.
/// Whether a string is a bare commit hash (4–64 hex chars). Shared by the ref
/// guard and the preview endpoint, which validates a client-supplied commit
/// before building a `<hash>^` parent expression from it.
pub(crate) fn is_commit_hash(hash: &str) -> bool {
    (4..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn guard_ref(hash: &str) -> Result<()> {
    if !is_commit_hash(hash) {
        bail!("invalid commit hash");
    }
    Ok(())
}

/// Reject anything that could be mistaken for an option or shell/ref trickery
/// before a branch name reaches git positionally. The caller additionally
/// checks membership against the repo's real branch list, so this is defence
/// in depth rather than the sole guard.
fn guard_branch(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("empty branch name");
    }
    if name.starts_with('-') {
        bail!("invalid branch name");
    }
    if name
        .bytes()
        .any(|b| b == 0 || b == b'\n' || b == b'\r' || b == b' ')
    {
        bail!("invalid branch name");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_repo(name: &str) -> PathBuf {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "asm-source-control-{name}-{}-{now}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        git_test(&dir, &["init", "-q"]);
        git_test(&dir, &["config", "user.name", "ASM Test"]);
        git_test(&dir, &["config", "user.email", "asm-test@example.com"]);
        // Byte-exact checkouts whatever the host's git says (Git for Windows
        // installs with a system-wide `core.autocrlf=true`).
        git_test(&dir, &["config", "core.autocrlf", "false"]);
        git_test(&dir, &["checkout", "-b", "main"]);
        dir
    }

    fn git_test(cwd: &Path, args: &[&str]) -> String {
        let output = git_command(cwd, args)
            .output()
            .unwrap_or_else(|e| panic!("failed to run git {args:?}: {e}"));
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn write_file(cwd: &Path, path: &str, contents: &str) {
        fs::write(cwd.join(path), contents).unwrap();
    }

    fn commit_all(cwd: &Path, message: &str) {
        git_test(cwd, &["add", "."]);
        git_test(cwd, &["commit", "-q", "-m", message]);
    }

    #[test]
    fn git_commands_disable_credential_prompts() {
        let cmd = git_command(Path::new("/"), &["status"]);
        let prompt = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("GIT_TERMINAL_PROMPT"))
            .map(|(_, v)| v);
        assert_eq!(
            prompt,
            Some(Some(std::ffi::OsStr::new("0"))),
            "a git child that can prompt for credentials can hang a daemon worker"
        );
    }

    #[test]
    fn no_git_call_bypasses_the_shared_builder() {
        // The guarantee is only as good as its single entry point: a git child
        // spawned directly opts out of `GIT_TERMINAL_PROMPT=0` without saying
        // so, which is precisely how `pull` came to be able to hang on a
        // credential prompt while `fetch` and `push` next to it could not.
        let src = include_str!("source_control.rs");
        // Split so the needle doesn't match itself in this very file.
        let needle = concat!("Command::new(\"gi", "t\")");
        let hand_rolled = src.matches(needle).count();
        assert_eq!(
            hand_rolled, 1,
            "expected the only hand-rolled git Command to be the one inside \
             `git_command`; route new git calls through it"
        );
    }

    #[test]
    fn parses_all_change_kinds() {
        // `-z` output: NUL after every name, a rename as `XY <new>\0<old>\0`.
        let text = " M src/a.rs\0M  src/b.rs\0A  src/c.rs\0 D src/d.rs\0R  new.rs\0old.rs\0?? src/e.rs\0";
        let files = parse_porcelain(text);
        assert_eq!(files.len(), 6);

        // unstaged modification
        assert_eq!(files[0].path, "src/a.rs");
        assert_eq!(files[0].status, "M");
        assert!(!files[0].staged);
        assert!(!files[0].untracked);

        // staged modification
        assert_eq!(files[1].status, "M");
        assert!(files[1].staged);

        // staged add
        assert_eq!(files[2].status, "A");
        assert!(files[2].staged);

        // unstaged delete
        assert_eq!(files[3].status, "D");
        assert!(!files[3].staged);

        // rename keeps both paths
        assert_eq!(files[4].status, "R");
        assert_eq!(files[4].path, "new.rs");
        assert_eq!(files[4].orig_path.as_deref(), Some("old.rs"));
        assert!(files[4].staged);

        // untracked
        assert_eq!(files[5].status, "?");
        assert!(files[5].untracked);
        assert!(!files[5].staged);
    }

    #[test]
    fn guard_rejects_traversal_and_absolute() {
        assert!(guard_path("src/main.rs").is_ok());
        assert!(guard_path("").is_err());
        assert!(guard_path("../secret").is_err());
        assert!(guard_path("a/../../b").is_err());
        assert!(guard_path("/etc/passwd").is_err());
        assert!(guard_path("a\\..\\..\\b").is_err());
        // Windows spellings that are not `is_absolute()` but still escape a join.
        if cfg!(windows) {
            assert!(guard_path("\\Windows\\win.ini").is_err());
            assert!(guard_path("C:\\Windows\\win.ini").is_err());
            assert!(guard_path("C:win.ini").is_err());
            assert!(guard_path("\\\\server\\share\\x").is_err());
        }
    }

    #[test]
    fn discards_tracked_staged_new_untracked_deleted_and_renamed_files() {
        let repo = test_repo("discard");
        write_file(&repo, "tracked.txt", "original\n");
        write_file(&repo, "deleted.txt", "keep me\n");
        write_file(&repo, "old-name.txt", "renamed contents\n");
        commit_all(&repo, "base");

        // Both index and worktree differ from HEAD.
        write_file(&repo, "tracked.txt", "staged\n");
        git_test(&repo, &["add", "tracked.txt"]);
        write_file(&repo, "tracked.txt", "unstaged too\n");
        GitSourceControl.discard(&repo, "tracked.txt").unwrap();
        assert_eq!(fs::read_to_string(repo.join("tracked.txt")).unwrap(), "original\n");
        assert!(
            !GitSourceControl
                .status(&repo)
                .unwrap()
                .changed_files
                .iter()
                .any(|file| file.path == "tracked.txt")
        );

        write_file(&repo, "added.txt", "new\n");
        git_test(&repo, &["add", "added.txt"]);
        GitSourceControl.discard(&repo, "added.txt").unwrap();
        assert!(!repo.join("added.txt").exists());

        write_file(&repo, "untracked.txt", "new\n");
        GitSourceControl.discard(&repo, "untracked.txt").unwrap();
        assert!(!repo.join("untracked.txt").exists());

        fs::remove_file(repo.join("deleted.txt")).unwrap();
        GitSourceControl.discard(&repo, "deleted.txt").unwrap();
        assert_eq!(
            fs::read_to_string(repo.join("deleted.txt")).unwrap(),
            "keep me\n"
        );

        git_test(&repo, &["mv", "old-name.txt", "new-name.txt"]);
        GitSourceControl.discard(&repo, "new-name.txt").unwrap();
        assert_eq!(
            fs::read_to_string(repo.join("old-name.txt")).unwrap(),
            "renamed contents\n"
        );
        assert!(!repo.join("new-name.txt").exists());
        assert!(GitSourceControl.status(&repo).unwrap().changed_files.is_empty());
    }

    #[test]
    fn discard_rejects_paths_outside_the_current_change_set() {
        let repo = test_repo("discard-guard");
        write_file(&repo, "tracked.txt", "original\n");
        commit_all(&repo, "base");

        assert!(GitSourceControl.discard(&repo, "tracked.txt").is_err());
        assert!(GitSourceControl.discard(&repo, "../outside.txt").is_err());
        assert_eq!(fs::read_to_string(repo.join("tracked.txt")).unwrap(), "original\n");
    }

    #[test]
    fn guard_ref_only_accepts_hashes() {
        assert!(guard_ref("1176c78").is_ok());
        assert!(guard_ref("1176c7817edc4f99eea0d10da6200322b4acad66").is_ok());
        assert!(guard_ref("").is_err());
        assert!(guard_ref("abc").is_err()); // too short
        assert!(guard_ref("--format=%s").is_err());
        assert!(guard_ref("HEAD~1").is_err());
        assert!(guard_ref("main").is_err());
    }

    #[test]
    fn guard_branch_rejects_options_and_whitespace() {
        assert!(guard_branch("main").is_ok());
        assert!(guard_branch("release/next").is_ok());
        assert!(guard_branch("feature/foo-bar_1").is_ok());
        assert!(guard_branch("").is_err());
        assert!(guard_branch("--onto").is_err());
        assert!(guard_branch("-x").is_err());
        assert!(guard_branch("has space").is_err());
        assert!(guard_branch("has\nnewline").is_err());
    }

    #[test]
    fn parses_names_git_would_quote() {
        // Spaces, ` -> `, a quote and non-ASCII all arrive verbatim under `-z`.
        let text = "?? reports/TTS landscape.md\0 M na\u{ef}ve \"q\".md\0R  b -> c.md\0a b.md\0";
        let files = parse_porcelain(text);
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["reports/TTS landscape.md", "na\u{ef}ve \"q\".md", "b -> c.md"]);
        assert_eq!(files[2].orig_path.as_deref(), Some("a b.md"));
    }

    #[test]
    fn names_with_spaces_and_non_ascii_round_trip_through_status_and_show() {
        let repo = test_repo("spaced-names");
        fs::create_dir_all(repo.join("reports")).unwrap();
        write_file(&repo, "keep.txt", "base\n");
        write_file(&repo, "old name.md", "moved\n");
        commit_all(&repo, "base");

        let spaced = "reports/TTS landscape and Chinese dialects.md";
        let chinese = "方言 笔记.md";
        write_file(&repo, spaced, "# report\n");
        write_file(&repo, chinese, "粤语\n");
        git_test(&repo, &["mv", "old name.md", "new name.md"]);

        let status = GitSourceControl.status(&repo).unwrap();
        let path_of = |p: &str| status.changed_files.iter().find(|f| f.path == p);
        assert!(path_of(spaced).is_some_and(|f| f.untracked), "{:?}", status.changed_files);
        assert!(path_of(chinese).is_some_and(|f| f.untracked), "{:?}", status.changed_files);
        let renamed = path_of("new name.md").expect("rename listed under its new name");
        assert_eq!(renamed.orig_path.as_deref(), Some("old name.md"));

        // What the panel then asks for with that path: the preview and the diff.
        assert_eq!(
            GitSourceControl.file_bytes(&repo, spaced, None, MAX_PREVIEW_BYTES).unwrap().as_deref(),
            Some(&b"# report\n"[..])
        );
        let diff = GitSourceControl.diff(&repo, spaced, true, None).unwrap();
        assert!(diff.contains("+# report"), "{diff}");

        commit_all(&repo, "add reports");
        let head = GitSourceControl.resolve_commit(&repo, "HEAD").unwrap().unwrap();
        let detail = GitSourceControl.show(&repo, &head).unwrap();
        let mut paths: Vec<_> = detail
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.orig_path.as_deref()))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                ("new name.md", Some("old name.md")),
                (spaced, None),
                (chinese, None),
            ]
        );
        assert_eq!(detail.additions, 2);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn parse_show_reads_metadata_and_numstat() {
        // \x1f = unit sep, \x1e = record sep — the format `show` emits.
        // `-z` numstat: a NUL after each entry; a rename has an empty path
        // field followed by the old and new names.
        let out = "H1\u{1f}h1\u{1f}Subject line\u{1f}Ann\u{1f}ann@x.io\u{1f}1700000000\u{1f}P1 P2\u{1f}Body line one\nBody line two\u{1e}\n\
            10\t2\tsrc/a.rs\0\
            -\t-\tassets/logo.png\0\
            1\t1\t\0src/old.rs\0src/new.rs\0";
        let d = parse_show(out).expect("parses");
        assert_eq!(d.hash, "H1");
        assert_eq!(d.short, "h1");
        assert_eq!(d.subject, "Subject line");
        assert_eq!(d.email, "ann@x.io");
        assert_eq!(d.timestamp, 1_700_000_000);
        assert_eq!(d.parents, vec!["P1", "P2"]);
        assert_eq!(d.body, "Body line one\nBody line two");
        assert_eq!(d.files.len(), 3);
        assert_eq!(d.files[0].additions, Some(10));
        assert_eq!(d.files[1].additions, None); // binary
        assert_eq!(d.files[2].path, "src/new.rs");
        assert_eq!(d.files[2].orig_path.as_deref(), Some("src/old.rs"));
        // Totals ignore the binary file.
        assert_eq!(d.additions, 11);
        assert_eq!(d.deletions, 3);
    }

    #[test]
    fn file_bytes_reads_working_tree_and_committed_versions() {
        // Two distinct blobs standing in for an image's before/after content.
        // (`file_bytes` doesn't sniff — the header just mirrors a real PNG.)
        const V1: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 1, 1];
        const V2: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 2, 2, 2, 2];
        let repo = test_repo("file-bytes");

        fs::write(repo.join("img.png"), V1).unwrap();
        commit_all(&repo, "add image v1");
        let c1 = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        fs::write(repo.join("img.png"), V2).unwrap();
        commit_all(&repo, "image v2");
        let c2 = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        let read = |path: &str, commit: Option<&str>, max: u64| {
            GitSourceControl.file_bytes(&repo, path, commit, max)
        };
        let bytes = |commit: Option<&str>| read("img.png", commit, MAX_PREVIEW_BYTES);

        // Working-tree and HEAD both read v2; the parent commit reads v1 — the
        // "before" and "after" sides of the diff differ, as they must.
        assert_eq!(bytes(None).unwrap().as_deref(), Some(V2));
        assert_eq!(bytes(Some(&c2)).unwrap().as_deref(), Some(V2));
        assert_eq!(bytes(Some(&c1)).unwrap().as_deref(), Some(V1));

        // Parent resolution powers the "before" side of a commit diff.
        assert_eq!(GitSourceControl.resolve_commit(&repo, "HEAD").unwrap().as_ref(), Some(&c2));
        assert_eq!(GitSourceControl.resolve_commit(&repo, &format!("{c1}^")).unwrap(), None);

        // A path absent at a commit is `Ok(None)` (not an error) so the caller
        // can drop that side; traversal is still rejected outright.
        assert_eq!(read("nope.png", Some(&c1), MAX_PREVIEW_BYTES).unwrap(), None);
        assert!(read("../secret", None, MAX_PREVIEW_BYTES).is_err());

        // The limit holds for either kind of version; v2 is one byte over it.
        assert!(read("img.png", None, 11).is_err());
        assert!(read("img.png", Some(&c2), 11).is_err());
        assert_eq!(read("img.png", Some(&c1), 11).unwrap().as_deref(), Some(V1));
        let _ = fs::remove_dir_all(repo);
    }

    #[cfg(unix)]
    #[test]
    fn file_bytes_rejects_symlink_escaping_the_working_dir() {
        let repo = test_repo("file-bytes-symlink");
        // A file outside the repo that a repo symlink points at.
        let outside = std::env::temp_dir().join(format!("asm-outside-{}.png", std::process::id()));
        fs::write(&outside, [0x89, b'P', b'N', b'G', 1, 2, 3]).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("evil.png")).unwrap();

        // The symlink resolves outside `cwd`, so the read is refused even though
        // it names a real image — a repo can't exfiltrate host files this way.
        assert!(GitSourceControl.file_bytes(&repo, "evil.png", None, MAX_PREVIEW_BYTES).is_err());

        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_to_branch_merges_current_branch_into_target() {
        let repo = test_repo("merge-success");
        write_file(&repo, "base.txt", "base\n");
        commit_all(&repo, "initial");
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "feature.txt", "feature\n");
        commit_all(&repo, "feature work");

        let output = GitSourceControl.merge_to_branch(&repo, "main", None).unwrap().output;

        assert!(output.contains("Merged feature into main."));
        assert_eq!(git_test(&repo, &["show", "main:feature.txt"]), "feature\n");
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feature"
        );
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_to_branch_conflict_aborts_without_changing_target() {
        let repo = test_repo("merge-conflict");
        write_file(&repo, "file.txt", "base\n");
        commit_all(&repo, "initial");
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "file.txt", "feature\n");
        commit_all(&repo, "feature edit");
        git_test(&repo, &["checkout", "main"]);
        write_file(&repo, "file.txt", "main\n");
        commit_all(&repo, "main edit");
        git_test(&repo, &["checkout", "feature"]);

        let err = GitSourceControl.merge_to_branch(&repo, "main", None).unwrap_err();

        assert!(err.downcast_ref::<MergeConflict>().is_some());
        assert_eq!(git_test(&repo, &["show", "main:file.txt"]), "main\n");
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feature"
        );
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        let _ = fs::remove_dir_all(repo);
    }

    /// A stand-in for the agent resolver: writes fixed content to every
    /// conflicted path, so the git-side resolve loop can be tested without a CLI.
    struct FakeResolver {
        content: String,
    }
    impl ConflictResolver for FakeResolver {
        fn resolve(&self, worktree: &Path, ctx: &ConflictContext) -> Result<()> {
            for p in &ctx.conflicted_paths {
                fs::write(worktree.join(p), &self.content).unwrap();
            }
            Ok(())
        }
    }

    /// A resolver that "runs" but changes nothing, leaving the conflict markers in
    /// place — the daemon must catch that and abort rather than commit markers.
    struct NoopResolver;
    impl ConflictResolver for NoopResolver {
        fn resolve(&self, _worktree: &Path, _ctx: &ConflictContext) -> Result<()> {
            Ok(())
        }
    }

    fn setup_merge_conflict(name: &str) -> PathBuf {
        let repo = test_repo(name);
        write_file(&repo, "file.txt", "base\n");
        commit_all(&repo, "initial");
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "file.txt", "feature\n");
        commit_all(&repo, "feature edit");
        git_test(&repo, &["checkout", "main"]);
        write_file(&repo, "file.txt", "main\n");
        commit_all(&repo, "main edit");
        git_test(&repo, &["checkout", "feature"]);
        repo
    }

    #[test]
    fn rebase_conflict_is_typed_and_aborts_without_changing_branch() {
        let repo = setup_merge_conflict("rebase-conflict");
        let before = git_test(&repo, &["rev-parse", "HEAD"]);

        let err = GitSourceControl.rebase(&repo, "main", None).unwrap_err();

        let conflict = err
            .downcast_ref::<RebaseConflict>()
            .expect("a real rebase conflict must be distinguishable from other failures");
        assert_eq!(conflict.source_branch, "feature");
        assert_eq!(conflict.target, "main");
        assert!(!rebase_in_progress(&repo));
        assert_eq!(git_test(&repo, &["rev-parse", "HEAD"]), before);
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_to_branch_auto_resolves_and_commits() {
        let repo = setup_merge_conflict("merge-autoresolve");
        let resolver = FakeResolver {
            content: "resolved\n".into(),
        };

        let output = GitSourceControl
            .merge_to_branch(&repo, "main", Some(&resolver))
            .unwrap()
            .output;

        assert!(output.contains("auto-resolved"), "output was: {output}");
        // The merge landed on main with the resolver's content, no markers.
        assert_eq!(git_test(&repo, &["show", "main:file.txt"]), "resolved\n");
        // The source worktree is back on feature and clean.
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feature"
        );
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        // No temp worktree was left behind.
        assert_eq!(worktree_count(&repo), 1);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_to_branch_aborts_when_resolver_leaves_markers() {
        let repo = setup_merge_conflict("merge-badresolve");

        let err = GitSourceControl
            .merge_to_branch(&repo, "main", Some(&NoopResolver))
            .unwrap_err();

        // A resolver that leaves markers is a failed resolution: the merge aborts
        // and the target is untouched, exactly as an unresolvable conflict does.
        assert!(err.downcast_ref::<MergeConflict>().is_some());
        assert_eq!(git_test(&repo, &["show", "main:file.txt"]), "main\n");
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        assert_eq!(worktree_count(&repo), 1);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_auto_resolves_and_continues() {
        let repo = setup_merge_conflict("rebase-autoresolve");
        let resolver = FakeResolver {
            content: "resolved\n".into(),
        };

        // On feature, rebasing onto main replays feature's commit and conflicts.
        let output = GitSourceControl
            .rebase(&repo, "main", Some(&resolver))
            .unwrap()
            .output;

        assert!(output.contains("auto-resolved"), "output was: {output}");
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "resolved\n");
        assert!(!rebase_in_progress(&repo), "rebase should be finished");
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        // feature now sits on top of main's edit.
        assert!(git_ok(&repo, &["merge-base", "--is-ancestor", "main", "HEAD"]));
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_aborts_when_resolver_leaves_markers() {
        let repo = setup_merge_conflict("rebase-badresolve");
        let before = git_test(&repo, &["rev-parse", "HEAD"]);

        let err = GitSourceControl
            .rebase(&repo, "main", Some(&NoopResolver))
            .unwrap_err();

        assert!(err.to_string().contains("could not auto-resolve"));
        // Aborted cleanly: back where we started, no rebase in progress.
        assert!(!rebase_in_progress(&repo));
        assert_eq!(git_test(&repo, &["rev-parse", "HEAD"]), before);
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_to_branch_uses_targets_live_worktree() {
        // The ASM model checks each session's branch out in its own worktree,
        // so the target branch is frequently already live. That takes the
        // "merge in place" path instead of the temporary-worktree path.
        let repo = test_repo("merge-livewt");
        write_file(&repo, "base.txt", "base\n");
        commit_all(&repo, "initial");
        git_test(&repo, &["checkout", "-b", "feature"]);
        let main_wt = repo.with_extension("main-wt");
        git_test(
            &repo,
            &["worktree", "add", main_wt.to_str().unwrap(), "main"],
        );
        write_file(&repo, "feature.txt", "feature\n");
        commit_all(&repo, "feature work");

        let output = GitSourceControl.merge_to_branch(&repo, "main", None).unwrap().output;

        assert!(output.contains("Merged feature into main."));
        // The merge landed in main's live worktree, which stays checked out and
        // clean; nothing was removed since no temporary worktree was created.
        assert_eq!(
            fs::read_to_string(main_wt.join("feature.txt")).unwrap(),
            "feature\n"
        );
        assert_eq!(
            git_test(&main_wt, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "main"
        );
        assert_eq!(git_test(&main_wt, &["status", "--porcelain"]), "");
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feature"
        );
        let _ = fs::remove_dir_all(&main_wt);
        let _ = fs::remove_dir_all(repo);
    }

    /// `feature` and `main` both move on from a shared base without touching the
    /// same lines, so `feature` rebases onto `main` cleanly. `main` rewrote line 2
    /// of `file.txt`, so an uncommitted edit to line 2 conflicts with it once
    /// re-applied, and one to line 5 doesn't.
    fn setup_diverged(name: &str) -> PathBuf {
        let repo = test_repo(name);
        write_file(&repo, "file.txt", "one\ntwo\nthree\nfour\nfive\n");
        commit_all(&repo, "initial");
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "feature.txt", "feature\n");
        commit_all(&repo, "feature work");
        git_test(&repo, &["checkout", "main"]);
        write_file(&repo, "file.txt", "one\nTWO (main)\nthree\nfour\nfive\n");
        commit_all(&repo, "main edit");
        git_test(&repo, &["checkout", "feature"]);
        repo
    }

    fn porcelain(repo: &Path) -> String {
        git_test(repo, &["status", "--porcelain"])
    }

    fn autostash_refs(repo: &Path) -> String {
        git_test(repo, &["for-each-ref", "--format=%(refname)", "refs/asm/autostash"])
    }

    #[test]
    fn rebase_sets_aside_and_restores_uncommitted_changes() {
        let repo = setup_diverged("rebase-dirty-restore");
        // An unstaged edit main didn't touch, a staged new file, an untracked file.
        write_file(&repo, "file.txt", "one\ntwo\nthree\nfour\nFIVE (local)\n");
        write_file(&repo, "staged.txt", "staged\n");
        git_test(&repo, &["add", "staged.txt"]);
        write_file(&repo, "untracked.txt", "untracked\n");
        let before = porcelain(&repo);

        let report = GitSourceControl.rebase(&repo, "main", None).unwrap();

        assert_eq!(report.uncommitted, Some(UncommittedChanges::Restored));
        assert!(git_ok(&repo, &["merge-base", "--is-ancestor", "main", "HEAD"]));
        // The same changes, staged the same way, now on top of main's edit.
        assert_eq!(porcelain(&repo), before);
        assert_eq!(
            fs::read_to_string(repo.join("file.txt")).unwrap(),
            "one\nTWO (main)\nthree\nfour\nFIVE (local)\n"
        );
        assert_eq!(autostash_refs(&repo), "", "a clean re-apply drops its ref");
        assert_eq!(git_test(&repo, &["stash", "list"]), "");
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_restore_conflict_leaves_markers_and_keeps_the_originals() {
        let repo = setup_diverged("rebase-dirty-conflict");
        write_file(&repo, "file.txt", "one\nTWO (local)\nthree\nfour\nfive\n");

        let report = GitSourceControl.rebase(&repo, "main", None).unwrap();

        // The rebase itself went through; only re-applying the changes conflicted.
        assert!(git_ok(&repo, &["merge-base", "--is-ancestor", "main", "HEAD"]));
        assert!(!rebase_in_progress(&repo));
        let Some(UncommittedChanges::Conflicted {
            files,
            stash,
            stash_ref,
        }) = report.uncommitted
        else {
            panic!("expected a restore conflict, got {:?}", report.uncommitted);
        };
        assert_eq!(files, vec!["file.txt".to_string()]);
        let on_disk = fs::read_to_string(repo.join("file.txt")).unwrap();
        assert!(on_disk.contains("<<<<<<<"), "markers on disk: {on_disk}");
        assert!(on_disk.contains("TWO (local)") && on_disk.contains("TWO (main)"));
        // The originals stay reachable through the private ref, and the shared
        // stash list is never used.
        assert_eq!(autostash_refs(&repo).trim(), stash_ref);
        assert_eq!(git_test(&repo, &["rev-parse", &stash_ref]).trim(), stash);
        assert!(git_test(&repo, &["stash", "show", "-p", &stash]).contains("+TWO (local)"));
        assert_eq!(git_test(&repo, &["stash", "list"]), "");
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_conflict_puts_uncommitted_changes_back_exactly() {
        let repo = setup_merge_conflict("rebase-conflict-dirty");
        write_file(&repo, "file.txt", "feature\nlocal\n");
        write_file(&repo, "staged.txt", "staged\n");
        git_test(&repo, &["add", "staged.txt"]);
        let before = porcelain(&repo);
        let head = git_test(&repo, &["rev-parse", "HEAD"]);

        let err = GitSourceControl.rebase(&repo, "main", None).unwrap_err();

        // Still a typed conflict (→ 409 → agent handoff), aborted back to start,
        // and the uncommitted changes are exactly where they were.
        assert!(err.downcast_ref::<RebaseConflict>().is_some(), "error: {err:#}");
        assert!(!rebase_in_progress(&repo));
        assert_eq!(git_test(&repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(porcelain(&repo), before);
        assert_eq!(
            fs::read_to_string(repo.join("file.txt")).unwrap(),
            "feature\nlocal\n"
        );
        assert_eq!(autostash_refs(&repo), "");
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_refuses_a_worktree_with_a_paused_merge() {
        let repo = setup_merge_conflict("rebase-paused-merge");
        // A conflicted merge of main, paused in feature's worktree.
        let _ = git_output(&repo, &["merge", "main"]);
        assert!(has_unmerged_paths(&repo));

        let err = GitSourceControl.rebase(&repo, "main", None).unwrap_err();

        assert!(err.to_string().contains("merge is already in progress"), "{err:#}");
        // Nothing was reset: the paused merge is still there to finish.
        assert!(git_ok(&repo, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]));
        assert!(has_unmerged_paths(&repo));
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_to_branch_leaves_uncommitted_changes_in_place() {
        let repo = test_repo("merge-dirty-source");
        write_file(&repo, "base.txt", "base\n");
        commit_all(&repo, "initial");
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "feature.txt", "feature\n");
        commit_all(&repo, "feature work");
        write_file(&repo, "base.txt", "local edit\n");
        write_file(&repo, "untracked.txt", "untracked\n");
        let before = porcelain(&repo);

        let report = GitSourceControl.merge_to_branch(&repo, "main", None).unwrap();

        assert_eq!(report.uncommitted, Some(UncommittedChanges::LeftInPlace));
        // The committed work merged; the uncommitted edit did not travel with it.
        assert_eq!(git_test(&repo, &["show", "main:feature.txt"]), "feature\n");
        assert_eq!(git_test(&repo, &["show", "main:base.txt"]), "base\n");
        assert_eq!(porcelain(&repo), before);
        assert_eq!(worktree_count(&repo), 1);
        let _ = fs::remove_dir_all(repo);
    }

    fn worktree_count(repo: &Path) -> usize {
        git_test(repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count()
    }

    #[test]
    fn base_commit_is_branch_relative_not_head_relative() {
        let repo = test_repo("base-branch-rel");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "A");
        let a = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        // `feature` branches off A and adds two commits.
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "b.txt", "b\n");
        commit_all(&repo, "B");
        write_file(&repo, "c.txt", "c\n");
        commit_all(&repo, "C");
        // Move HEAD back to main: the base must be computed against `feature`, not
        // the checked-out HEAD, so it must still resolve to A with ahead=2.
        git_test(&repo, &["checkout", "main"]);

        let base = base_commit(&repo, "feature").expect("feature has a recorded base");
        assert_eq!(base.hash, a);
        assert_eq!(base.kind, BaseKind::Spawned);
        assert_eq!(base.ahead, 2);
        // `main` still names the base, so it hasn't moved on (not stale).
        assert!(base.refs.iter().any(|r| r == "main"));
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn unmerged_commit_count_flags_work_that_lives_nowhere_else() {
        let repo = test_repo("unmerged");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "A");
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "b.txt", "b\n");
        commit_all(&repo, "B");
        write_file(&repo, "c.txt", "c\n");
        commit_all(&repo, "C");
        git_test(&repo, &["checkout", "main"]);

        // B and C exist only on feature — two commits merged nowhere.
        assert_eq!(unmerged_commit_count(&repo, "feature"), 2);
        // main's only commit (A) is also on feature, so main has nothing unique.
        assert_eq!(unmerged_commit_count(&repo, "main"), 0);

        // Once feature is merged into main, its commits live there too.
        merge_branches(&repo, "feature", "main", None).unwrap();
        assert_eq!(unmerged_commit_count(&repo, "feature"), 0);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn unmerged_commit_count_counts_all_of_a_lone_branch() {
        // A branch that is the repo's only ref has all its work merged nowhere.
        let repo = test_repo("unmerged-lone");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "A");
        write_file(&repo, "b.txt", "b\n");
        commit_all(&repo, "B");
        assert_eq!(unmerged_commit_count(&repo, "main"), 2);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_branches_into_a_bare_target_uses_a_temp_worktree() {
        let repo = test_repo("merge-bare-target");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "A");
        // topic branches off main and is the checked-out branch; main is left with
        // no worktree, so merging into it must go through a temporary one.
        git_test(&repo, &["checkout", "-b", "topic"]);
        write_file(&repo, "t.txt", "t\n");
        commit_all(&repo, "topic work");

        let out = merge_branches(&repo, "topic", "main", None).unwrap();
        assert!(out.contains("Merged topic into main."));
        assert_eq!(git_test(&repo, &["show", "main:t.txt"]), "t\n");
        // The temporary worktree was cleaned up: only the main worktree remains.
        assert_eq!(worktree_count(&repo), 1);
        // The checked-out branch is untouched.
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "topic"
        );
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn merge_branches_conflict_aborts_and_cleans_up() {
        let repo = test_repo("merge-branches-conflict");
        write_file(&repo, "f.txt", "base\n");
        commit_all(&repo, "A");
        git_test(&repo, &["branch", "topic"]);
        write_file(&repo, "f.txt", "main\n");
        commit_all(&repo, "main edit");
        git_test(&repo, &["checkout", "topic"]);
        write_file(&repo, "f.txt", "topic\n");
        commit_all(&repo, "topic edit");

        // HEAD=topic, main has no worktree → temp worktree, conflicting merge.
        let err = merge_branches(&repo, "topic", "main", None).unwrap_err();
        assert!(err.downcast_ref::<MergeConflict>().is_some());
        // main is unchanged and no worktree was left behind.
        assert_eq!(git_test(&repo, &["show", "main:f.txt"]), "main\n");
        assert_eq!(worktree_count(&repo), 1);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_branch_replays_a_bare_branch_onto_advanced_base() {
        let repo = test_repo("rebase-bare");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "A");
        // feature branches off A with its own commit; main then advances.
        git_test(&repo, &["checkout", "-b", "feature"]);
        write_file(&repo, "f.txt", "f\n");
        commit_all(&repo, "feature work");
        git_test(&repo, &["checkout", "main"]);
        write_file(&repo, "m.txt", "m\n");
        commit_all(&repo, "main advance");

        // feature is not checked out (HEAD=main) → temp-worktree rebase.
        let out = rebase_branch(&repo, "feature", "main", None).unwrap();
        assert!(out.contains("Rebased feature onto main."));
        // feature now carries main's advance beneath its own work.
        assert_eq!(git_test(&repo, &["show", "feature:m.txt"]), "m\n");
        assert_eq!(git_test(&repo, &["show", "feature:f.txt"]), "f\n");
        assert_eq!(worktree_count(&repo), 1);
        // The checked-out branch is untouched.
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "main"
        );
        let _ = fs::remove_dir_all(repo);
    }

    /// A bare repo standing in for `origin`.
    fn bare_origin(name: &str) -> PathBuf {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "asm-origin-{name}-{}-{now}.git",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        git_test(&dir, &["init", "-q", "--bare"]);
        dir
    }

    #[test]
    fn push_creates_remote_branch_and_sets_upstream() {
        let repo = test_repo("push-create");
        let origin = bare_origin("push-create");
        git_test(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
        write_file(&repo, "a.txt", "hello\n");
        commit_all(&repo, "initial");

        // The remote has no `main` yet; push must create it and record tracking.
        let output = GitSourceControl.push(&repo).unwrap();
        assert!(!output.is_empty());

        // The branch now exists on origin at our HEAD, and @{u} resolves — so a
        // later Pull has an upstream to pull from.
        let local_head = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        let remote_head = git_test(&origin, &["rev-parse", "main"]).trim().to_string();
        assert_eq!(local_head, remote_head);
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "@{u}"]).trim(),
            "origin/main"
        );

        // A second push of new work fast-forwards the existing remote branch.
        write_file(&repo, "b.txt", "more\n");
        commit_all(&repo, "second");
        GitSourceControl.push(&repo).unwrap();
        assert_eq!(
            git_test(&repo, &["rev-parse", "HEAD"]).trim(),
            git_test(&origin, &["rev-parse", "main"]).trim()
        );

        let _ = fs::remove_dir_all(origin);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn rebase_onto_reads_the_new_base_from_the_reflog_message() {
        let h = "df4ef7cea9d40feb866a3f7b8fbe634af0b22cf2";
        // The plain, interactive and older spellings differ only in the prefix.
        assert_eq!(
            rebase_onto(&format!("rebase (finish): refs/heads/feature onto {h}")),
            Some(h)
        );
        assert_eq!(
            rebase_onto(&format!("rebase -i (finish): refs/heads/feature onto {h}")),
            Some(h)
        );
        assert_eq!(
            rebase_onto(&format!("rebase finished: refs/heads/feature onto {h}")),
            Some(h)
        );
        // Everything else in a branch reflog leaves the base where it was.
        assert_eq!(rebase_onto("commit: add a thing"), None);
        assert_eq!(rebase_onto("branch: Created from HEAD"), None);
        assert_eq!(rebase_onto("pull: Fast-forward"), None);
        // A message that names a ref rather than a hash isn't one we can resolve.
        assert_eq!(rebase_onto("rebase (finish): refs/heads/feature onto main"), None);
    }

    #[test]
    fn base_tracks_the_spawn_point_then_the_rebase_target() {
        let repo = test_repo("base-commit");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "c1");
        write_file(&repo, "b.txt", "b\n");
        commit_all(&repo, "c2 on main");
        let spawn = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        git_test(&repo, &["checkout", "-q", "-b", "feature"]);
        write_file(&repo, "f.txt", "f\n");
        commit_all(&repo, "feature work");

        // Spawned: the base is main's tip at the moment the branch was cut, and
        // main still names it, so the panel can say "main" instead of a hash.
        let base = GitSourceControl.status(&repo).unwrap().base.expect("spawn base");
        assert_eq!(base.hash, spawn);
        assert_eq!(base.kind, BaseKind::Spawned);
        assert_eq!(base.subject, "c2 on main");
        assert_eq!(base.ahead, 1);
        assert_eq!(base.refs, vec!["main".to_string()]);

        // main moves on and feature is replayed onto it: the base follows the
        // rebase rather than staying at the now-irrelevant spawn point.
        git_test(&repo, &["checkout", "-q", "main"]);
        write_file(&repo, "c.txt", "c\n");
        commit_all(&repo, "c3 on main");
        let onto = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        git_test(&repo, &["checkout", "-q", "feature"]);
        GitSourceControl.rebase(&repo, "main", None).unwrap();

        let base = GitSourceControl.status(&repo).unwrap().base.expect("rebase base");
        assert_eq!(base.hash, onto);
        assert_eq!(base.kind, BaseKind::Rebased);
        assert_eq!(base.subject, "c3 on main");
        assert_eq!(base.ahead, 1);
        assert_eq!(base.refs, vec!["main".to_string()]);

        // A detached HEAD is on no branch, so it has neither a base nor a remote.
        git_test(&repo, &["checkout", "-q", &onto]);
        let status = GitSourceControl.status(&repo).unwrap();
        assert!(status.detached);
        assert!(status.base.is_none());
        assert!(status.remotes.is_empty());

        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn base_is_dropped_when_the_branch_no_longer_sits_on_it() {
        // `git reset --hard` to an unrelated commit moves the branch without
        // writing a base-establishing reflog entry, so the newest one we find
        // still describes history the branch has left. Better to report nothing
        // than a base the branch isn't built on.
        let repo = test_repo("base-reset");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "c1");
        let root = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        write_file(&repo, "b.txt", "b\n");
        commit_all(&repo, "c2 on main");

        git_test(&repo, &["checkout", "-q", "-b", "feature"]);
        write_file(&repo, "f.txt", "f\n");
        commit_all(&repo, "feature work");
        assert!(GitSourceControl.status(&repo).unwrap().base.is_some());

        // Rewound behind its own spawn point: that commit is no longer an
        // ancestor, so it is no longer this branch's base.
        git_test(&repo, &["reset", "-q", "--hard", &root]);
        assert!(GitSourceControl.status(&repo).unwrap().base.is_none());

        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn remotes_report_every_remote_that_has_the_branch() {
        let repo = test_repo("remotes");
        let one = bare_origin("remotes-1");
        let two = bare_origin("remotes-2");
        git_test(&repo, &["remote", "add", "origin1", one.to_str().unwrap()]);
        git_test(&repo, &["remote", "add", "origin2", two.to_str().unwrap()]);
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "c1");

        // Only origin1 has `main`. origin2 is left out entirely — it has no
        // commit for this branch, so there is nothing to report it as being on.
        git_test(&repo, &["push", "-q", "-u", "origin1", "main"]);
        let remotes = GitSourceControl.status(&repo).unwrap().remotes;
        assert_eq!(remotes.len(), 1);
        assert_eq!(remotes[0].remote, "origin1");
        assert_eq!(remotes[0].branch, "main");
        assert!(remotes[0].upstream);
        assert_eq!((remotes[0].ahead, remotes[0].behind), (0, 0));

        // A local commit the remote hasn't seen: it stays on the pushed tip and
        // we are one ahead of it.
        let pushed = git_test(&repo, &["rev-parse", "--short", "HEAD"]).trim().to_string();
        write_file(&repo, "b.txt", "b\n");
        commit_all(&repo, "c2");
        let remotes = GitSourceControl.status(&repo).unwrap().remotes;
        assert_eq!(remotes[0].head, pushed);
        assert_eq!((remotes[0].ahead, remotes[0].behind), (1, 0));

        // Both remotes now carry the branch: two entries, and only the one the
        // branch actually tracks is tagged as the upstream.
        git_test(&repo, &["push", "-q", "origin1", "main"]);
        git_test(&repo, &["push", "-q", "origin2", "main"]);
        let remotes = GitSourceControl.status(&repo).unwrap().remotes;
        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].remote, "origin1");
        assert!(remotes[0].upstream);
        assert_eq!(remotes[1].remote, "origin2");
        assert!(!remotes[1].upstream);

        // Rewinding the local branch leaves both remotes ahead of it.
        git_test(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
        let remotes = GitSourceControl.status(&repo).unwrap().remotes;
        assert_eq!((remotes[0].ahead, remotes[0].behind), (0, 1));
        assert_eq!((remotes[1].ahead, remotes[1].behind), (0, 1));

        let _ = fs::remove_dir_all(one);
        let _ = fs::remove_dir_all(two);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn fetch_refreshes_a_stale_remote_row() {
        // The remote commits the panel shows come from the tracking refs, so they
        // are only ever as fresh as the last fetch. This is the button that makes
        // them current: a remote that has moved on behind our back must show up.
        let repo = test_repo("fetch-stale");
        let origin = bare_origin("fetch-stale");
        git_test(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "c1");
        git_test(&repo, &["push", "-q", "-u", "origin", "main"]);

        // Someone else pushes to the same remote. We haven't fetched, so our view
        // of it is stale: still their old tip, and we look perfectly in sync.
        let other = test_repo("fetch-stale-other");
        git_test(&other, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git_test(&other, &["fetch", "-q", "origin"]);
        git_test(&other, &["checkout", "-q", "-B", "main", "origin/main"]);
        write_file(&other, "b.txt", "b\n");
        commit_all(&other, "c2 from elsewhere");
        git_test(&other, &["push", "-q", "origin", "main"]);
        let moved_to = git_test(&other, &["rev-parse", "--short", "HEAD"]).trim().to_string();

        let stale = GitSourceControl.status(&repo).unwrap().remotes;
        assert_eq!(stale.len(), 1);
        assert_ne!(stale[0].head, moved_to);
        assert_eq!((stale[0].ahead, stale[0].behind), (0, 0));

        // After the fetch the row is current, and we can see we're a commit behind.
        GitSourceControl.fetch(&repo).unwrap();
        let fresh = GitSourceControl.status(&repo).unwrap().remotes;
        assert_eq!(fresh[0].head, moved_to);
        assert_eq!((fresh[0].ahead, fresh[0].behind), (0, 1));

        // Fetching touches remotes only: our branch and working tree are untouched.
        assert_eq!(
            git_test(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "main"
        );
        assert_eq!(git_test(&repo, &["status", "--porcelain"]), "");

        let _ = fs::remove_dir_all(other);
        let _ = fs::remove_dir_all(origin);
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn fetch_without_remotes_reports_it() {
        // `git fetch` with nothing configured exits zero having done nothing, which
        // would otherwise report as a fetch that worked.
        let repo = test_repo("fetch-no-remote");
        write_file(&repo, "a.txt", "a\n");
        commit_all(&repo, "c1");

        let err = GitSourceControl.fetch(&repo).unwrap_err().to_string();
        assert!(err.contains("nothing to fetch"), "unexpected message: {err}");

        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn push_without_origin_reports_it() {
        let repo = test_repo("push-no-origin");
        write_file(&repo, "a.txt", "hello\n");
        commit_all(&repo, "initial");

        let err = GitSourceControl.push(&repo).unwrap_err().to_string();
        assert!(err.contains("origin"), "unexpected message: {err}");

        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn push_rejects_detached_head() {
        let repo = test_repo("push-detached");
        write_file(&repo, "a.txt", "hello\n");
        commit_all(&repo, "initial");
        let head = git_test(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        git_test(&repo, &["checkout", "-q", &head]); // detach

        let err = GitSourceControl.push(&repo).unwrap_err().to_string();
        assert!(err.contains("detached"), "unexpected message: {err}");

        let _ = fs::remove_dir_all(repo);
    }
}
