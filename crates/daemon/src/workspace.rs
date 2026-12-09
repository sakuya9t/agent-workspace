//! Git worktree helpers for per-session workspace isolation.
//!
//! Independent sessions on the same repository each get their own managed
//! worktree (separate working directory + index) on an app-managed branch, so
//! they never share one writable working tree.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Result};

use crate::source_control::{current_branch, git, git_output};

pub fn is_git_repo(root: &Path) -> bool {
    matches!(
        git(root, &["rev-parse", "--is-inside-work-tree"]),
        Ok(out) if out.trim() == "true"
    )
}

/// `git init` a plain folder so it gains full change tracking.
///
/// Also creates an empty initial commit: a freshly-init'd repo has an unborn
/// HEAD — the default branch does not exist yet and `git worktree add … HEAD`
/// fails with "invalid reference: HEAD", so no session could ever start in the
/// new workspace. The empty commit materializes the branch without touching
/// any files already in the folder (they stay untracked, for the user to
/// commit themselves).
pub fn init_repo(root: &Path) -> Result<()> {
    git(root, &["init"])?;
    if !head_exists(root) {
        bootstrap_initial_commit(root)?;
    }
    Ok(())
}

/// The folder name `git clone` would choose for `url`: its last path component
/// without a trailing `.git`. Covers URLs (`https://host/owner/repo.git`),
/// scp-like remotes (`git@host:owner/repo.git`) and local paths. `None` when
/// nothing usable is left, so the caller has to be given a name.
pub fn repo_dir_name(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches(['/', '\\']);
    let url = url.strip_suffix(".git").unwrap_or(url);
    let last = url
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()?;
    valid_folder_name(last).then(|| last.to_string())
}

/// A single path component that names a new folder: not empty, not `.`/`..`,
/// no separators.
fn valid_folder_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// Clone `url` into a new folder `name` inside `parent` and return its path.
///
/// The folder must not exist yet: `git clone` creates it, and removes it again
/// when the clone fails, so a failed clone leaves nothing behind. Credentials
/// come from what the host already has (an SSH key, a credential helper, or a
/// token in the URL); the shared git builder disables the terminal prompt, so a
/// remote that wants a password fails with git's message instead of hanging.
///
/// An empty remote clones to an unborn HEAD, on which no worktree can be made;
/// it gets the same empty initial commit as [`init_repo`], so sessions can
/// start in it.
pub fn clone_repo(parent: &Path, url: &str, name: &str) -> Result<PathBuf> {
    let url = url.trim();
    if url.is_empty() {
        bail!("repository URL is empty");
    }
    if !valid_folder_name(name) {
        bail!("invalid folder name: {name}");
    }
    if !parent.is_dir() {
        bail!("not a directory: {}", parent.display());
    }
    let dest = parent.join(name);
    if dest.exists() {
        bail!("already exists: {}", dest.display());
    }
    // `--` so a URL that starts with `-` can't be read as an option.
    let out = git_output(parent, &["clone", "--", url, name])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Drop git's progress chatter, keep what went wrong.
        let msg = stderr
            .lines()
            .filter(|l| !l.starts_with("Cloning into"))
            .collect::<Vec<_>>()
            .join("\n");
        let hint = if msg.contains("terminal prompts disabled") {
            " (the remote asked for a password, which the daemon can't type: \
             use a remote this host can already reach, e.g. over an SSH key or \
             a git credential helper)"
        } else {
            ""
        };
        bail!("git clone failed: {}{hint}", msg.trim());
    }
    if !head_exists(&dest) {
        if let Err(e) = bootstrap_initial_commit(&dest) {
            // Leave nothing half-made behind, so trying again is possible.
            let _ = std::fs::remove_dir_all(&dest);
            return Err(e);
        }
    }
    Ok(dest)
}

/// Whether HEAD resolves to a commit (false in a freshly-init'd repo whose
/// default branch is still unborn).
fn head_exists(root: &Path) -> bool {
    git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok()
}

/// Create the empty initial commit that turns an unborn HEAD into a real
/// branch. Uses the configured git identity when there is one and falls back
/// to a daemon identity otherwise — `git commit` refuses to guess on hosts
/// without a usable hostname-derived address.
fn bootstrap_initial_commit(root: &Path) -> Result<()> {
    let has_identity = matches!(
        git(root, &["config", "user.email"]),
        Ok(out) if !out.trim().is_empty()
    );
    let mut args: Vec<&str> = Vec::new();
    if !has_identity {
        args.extend(["-c", "user.name=ASM", "-c", "user.email=asm@localhost"]);
    }
    args.extend(["commit", "--allow-empty", "-m", "Initial commit"]);
    git(root, &args)
        .map_err(|e| anyhow!("could not create the repo's initial commit: {e}"))?;
    Ok(())
}

/// How a managed worktree's branch is chosen.
pub enum BranchSpec<'a> {
    /// Create a fresh app-managed branch starting at `base` (`"HEAD"` for an
    /// ordinary new session; a fork passes the origin's branch, so the fork
    /// starts from the work it is forking rather than from the repo's HEAD). On
    /// name collision, fall back to a detached worktree so session creation never
    /// blocks.
    Auto { name: &'a str, base: &'a str },
    /// Create a new branch `name` starting at `base` (a branch, tag, or commit).
    New { name: &'a str, base: &'a str },
    /// Check out an existing branch `name` in the new worktree.
    Existing { name: &'a str },
}

/// Create a managed worktree at `instance_path` following `spec`. Returns the
/// branch that ended up checked out, or `None` for a detached-HEAD worktree.
pub fn create_worktree(
    root: &Path,
    instance_path: &Path,
    spec: BranchSpec<'_>,
) -> Result<Option<String>> {
    if let Some(parent) = instance_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path_str = instance_path
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 worktree path"))?;

    // A repo with an unborn HEAD (init'd outside ASM, or by a daemon predating
    // the initial-commit bootstrap in `init_repo`) can host no worktree at all:
    // there is no commit for any base to resolve to. Repair it here so the
    // session starts instead of failing with "invalid reference: HEAD".
    if !head_exists(root) {
        bootstrap_initial_commit(root)?;
    }

    match spec {
        BranchSpec::Auto { name, base } => {
            if git(root, &["worktree", "add", "-b", name, path_str, base]).is_ok() {
                return Ok(Some(name.to_string()));
            }
            // Branch name may collide; fall back to a detached worktree.
            git(root, &["worktree", "add", "--detach", path_str, base])
                .map_err(|e| anyhow!("worktree add failed: {e}"))?;
            Ok(None)
        }
        BranchSpec::New { name, base } => {
            git(root, &["worktree", "add", "-b", name, path_str, base])
                .map_err(|e| anyhow!("could not create branch `{name}`: {e}"))?;
            Ok(Some(name.to_string()))
        }
        BranchSpec::Existing { name } => {
            // No -b: check out the existing branch. Git refuses if it is already
            // checked out in another worktree, which surfaces as a clear error.
            git(root, &["worktree", "add", path_str, name])
                .map_err(|e| anyhow!("could not check out branch `{name}`: {e}"))?;
            Ok(Some(name.to_string()))
        }
    }
}

/// List local branch names plus the current HEAD branch (`None` if detached).
pub fn list_branches(root: &Path) -> Result<(Vec<String>, Option<String>)> {
    if !is_git_repo(root) {
        return Ok((vec![], None));
    }
    let out = git(root, &["branch", "--format=%(refname:short)"])?;
    let branches: Vec<String> = out
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Ok((branches, current_branch(root)))
}

/// True if the worktree has uncommitted changes (tracked or untracked).
pub fn worktree_is_dirty(instance_path: &Path) -> bool {
    match git(instance_path, &["status", "--porcelain", "--untracked-files=all"]) {
        Ok(out) => !out.trim().is_empty(),
        // If we cannot tell, err on the side of "dirty" so cleanup is guarded.
        Err(_) => true,
    }
}

/// Remove a managed worktree. Refuses a dirty worktree unless `force`.
pub fn remove_worktree(root: &Path, instance_path: &Path, force: bool) -> Result<()> {
    if !force && worktree_is_dirty(instance_path) {
        bail!("worktree has uncommitted changes; pass force to remove it");
    }
    let path_str = instance_path
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 worktree path"))?;
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(path_str);
    git(root, &args).map_err(|e| anyhow!("worktree remove failed: {e}"))?;
    Ok(())
}

/// One entry from `git worktree list --porcelain`.
pub struct WorktreeEntry {
    pub path: String,
    /// The checked-out branch (short name), or `None` for a detached worktree.
    pub branch: Option<String>,
}

/// List all worktrees registered on `root`. The first entry is the main worktree.
pub fn list_worktrees(root: &Path) -> Result<Vec<WorktreeEntry>> {
    let out = git(root, &["worktree", "list", "--porcelain"])?;
    let mut entries = Vec::new();
    let mut path: Option<String> = None;
    let mut branch: Option<String> = None;
    for line in out.lines() {
        if line.trim().is_empty() {
            if let Some(p) = path.take() {
                entries.push(WorktreeEntry { path: p, branch: branch.take() });
            }
            continue;
        }
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(crate::util::native_separators(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        }
    }
    if let Some(p) = path.take() {
        entries.push(WorktreeEntry { path: p, branch: branch.take() });
    }
    Ok(entries)
}

/// Find where `branch` is currently checked out, if anywhere. Returns the
/// worktree path and whether it is the repository's main working tree (the
/// first entry from `git worktree list`). `None` means the branch exists only
/// as a ref with no live checkout, so a fresh worktree can be created for it.
pub fn worktree_for_branch(root: &Path, branch: &str) -> Result<Option<(String, bool)>> {
    let worktrees = list_worktrees(root)?;
    Ok(worktrees
        .iter()
        .enumerate()
        .find(|(_, wt)| wt.branch.as_deref() == Some(branch))
        .map(|(i, wt)| (wt.path.clone(), i == 0)))
}

/// Detach a managed worktree from its recorded branch without changing its
/// files. This releases Git's one-worktree-per-branch lock so another checkout
/// (for example, the source checkout used for production verification) can
/// temporarily switch to the branch.
pub fn detach_branch(instance_path: &Path, branch: &str) -> Result<()> {
    match current_branch(instance_path).as_deref() {
        None => return Ok(()),
        Some(current) if current == branch => {}
        Some(current) => bail!(
            "worktree is on `{current}`, not its recorded branch `{branch}`; refusing to detach it"
        ),
    }

    // Switching to the current commit changes only HEAD. Git leaves staged,
    // unstaged, and untracked work exactly where it is.
    git(instance_path, &["switch", "--detach", "HEAD"])?;
    Ok(())
}

/// Reattach a detached managed worktree to its recorded branch. Git performs
/// the safety checks: if another worktree still has the branch checked out, or
/// if switching would overwrite local changes, this fails without modifying
/// the worktree.
pub fn attach_branch(instance_path: &Path, branch: &str) -> Result<()> {
    match current_branch(instance_path).as_deref() {
        Some(current) if current == branch => return Ok(()),
        Some(current) => bail!(
            "worktree is on `{current}`, not detached; refusing to attach `{branch}`"
        ),
        None => {}
    }

    if !branch_exists(instance_path, branch) {
        bail!("recorded branch `{branch}` no longer exists");
    }
    let branch_ref = format!("refs/heads/{branch}");
    let head_is_contained = Command::new("git")
        .args(["merge-base", "--is-ancestor", "HEAD", &branch_ref])
        .current_dir(instance_path)
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !head_is_contained {
        bail!(
            "detached HEAD has commits that are not on `{branch}`; preserve them before reattaching"
        );
    }
    git(instance_path, &["switch", "--no-guess", branch])?;
    Ok(())
}

/// Drop registrations for worktrees whose directories no longer exist.
pub fn prune_worktrees(root: &Path) -> Result<()> {
    git(root, &["worktree", "prune"])?;
    Ok(())
}

/// Whether a local branch of this name exists in `root`.
pub fn branch_exists(root: &Path, branch: &str) -> bool {
    // `--output()` (not `status()`): `rev-parse --verify` prints the resolved
    // SHA on success, which must not leak to the daemon's stdout.
    Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(root)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Whether `branch` is fully contained in the main worktree's current HEAD
/// (i.e. deleting it loses no unique commits).
pub fn branch_is_merged(root: &Path, branch: &str) -> bool {
    Command::new("git")
        .args(["merge-base", "--is-ancestor", branch, "HEAD"])
        .current_dir(root)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Delete a local branch. `force` uses `-D` (drops unmerged commits).
pub fn delete_branch(root: &Path, branch: &str, force: bool) -> Result<()> {
    git(root, &["branch", if force { "-D" } else { "-d" }, branch])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn test_repo(label: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("asm-{label}-{}", uuid::Uuid::new_v4()));
        let worktree = std::env::temp_dir().join(format!(
            "asm-{label}-worktree-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-b", "main"]).unwrap();
        git(&root, &["config", "user.email", "asm-tests@example.invalid"]).unwrap();
        git(&root, &["config", "user.name", "ASM Tests"]).unwrap();
        // Byte-exact checkouts whatever the host says (Git for Windows ships a
        // system-wide `core.autocrlf=true`).
        git(&root, &["config", "core.autocrlf", "false"]).unwrap();
        fs::write(root.join("tracked.txt"), "initial\n").unwrap();
        git(&root, &["add", "tracked.txt"]).unwrap();
        git(&root, &["commit", "-m", "initial"]).unwrap();
        git(&root, &["branch", "feature/deploy-me"]).unwrap();
        create_worktree(
            &root,
            &worktree,
            BranchSpec::Existing {
                name: "feature/deploy-me",
            },
        )
        .unwrap();
        (root, worktree)
    }

    #[test]
    fn detach_releases_branch_and_attach_claims_it_again_without_losing_changes() {
        let (root, worktree) = test_repo("branch-attachment");
        fs::write(worktree.join("tracked.txt"), "staged\n").unwrap();
        git(&worktree, &["add", "tracked.txt"]).unwrap();
        fs::write(worktree.join("tracked.txt"), "staged\nunstaged\n").unwrap();
        fs::write(worktree.join("local.txt"), "keep me\n").unwrap();
        let dirty_state = git(
            &worktree,
            &["status", "--porcelain", "--untracked-files=all"],
        )
        .unwrap();

        detach_branch(&worktree, "feature/deploy-me").unwrap();
        assert_eq!(current_branch(&worktree), None);
        assert_eq!(
            git(
                &worktree,
                &["status", "--porcelain", "--untracked-files=all"],
            )
            .unwrap(),
            dirty_state
        );

        // Detaching releases Git's branch lock, so the source checkout can use
        // the feature branch while production is being verified.
        git(&root, &["switch", "feature/deploy-me"]).unwrap();
        let error = attach_branch(&worktree, "feature/deploy-me")
            .unwrap_err()
            .to_string();
        // Git ≥ 2.42 words it "already used by worktree".
        assert!(
            error.contains("already checked out") || error.contains("already used by worktree"),
            "{error}"
        );

        // Verification may advance the branch. Reattaching is still safe when
        // the session's detached commit is an ancestor of the new branch tip.
        fs::write(root.join("verified.txt"), "verified\n").unwrap();
        git(&root, &["add", "verified.txt"]).unwrap();
        git(&root, &["commit", "-m", "verified deployment"]).unwrap();
        git(&root, &["switch", "main"]).unwrap();
        attach_branch(&worktree, "feature/deploy-me").unwrap();
        assert_eq!(current_branch(&worktree).as_deref(), Some("feature/deploy-me"));
        assert_eq!(
            git(
                &worktree,
                &["status", "--porcelain", "--untracked-files=all"],
            )
            .unwrap(),
            dirty_state
        );
        assert_eq!(
            fs::read_to_string(worktree.join("verified.txt")).unwrap(),
            "verified\n"
        );

        remove_worktree(&root, &worktree, true).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn init_repo_births_the_default_branch_without_touching_files() {
        let root = std::env::temp_dir().join(format!("asm-init-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("existing.txt"), "precious\n").unwrap();

        init_repo(&root).unwrap();

        // HEAD resolves, so the default branch exists and worktrees are possible.
        assert!(head_exists(&root));
        assert!(current_branch(&root).is_some());
        // The bootstrap commit is empty: the user's files stay untracked.
        let status = git(&root, &["status", "--porcelain", "--untracked-files=all"]).unwrap();
        assert!(status.contains("?? existing.txt"), "{status}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repo_dir_name_follows_git_clone() {
        let cases = [
            ("https://github.com/owner/repo.git", Some("repo")),
            ("https://github.com/owner/repo", Some("repo")),
            ("https://github.com/owner/repo/", Some("repo")),
            ("https://github.com/owner/repo.git/", Some("repo")),
            ("  git@github.com:owner/repo.git  ", Some("repo")),
            ("git@host:repo.git", Some("repo")),
            ("ssh://git@host:2222/owner/my.repo.git", Some("my.repo")),
            ("/srv/git/project.git", Some("project")),
            ("/srv/git/project/.git", Some("project")),
            ("", None),
            ("/", None),
            ("..", None),
        ];
        for (url, want) in cases {
            assert_eq!(repo_dir_name(url).as_deref(), want, "{url:?}");
        }
    }

    fn bare_remote(label: &str, with_commit: bool) -> PathBuf {
        let base = std::env::temp_dir().join(format!("asm-{label}-{}", uuid::Uuid::new_v4()));
        let bare = base.join("remote.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        if with_commit {
            let seed = base.join("seed");
            fs::create_dir_all(&seed).unwrap();
            git(&seed, &["init", "-b", "main"]).unwrap();
            fs::write(seed.join("README.md"), "hello\n").unwrap();
            git(&seed, &["add", "README.md"]).unwrap();
            git(
                &seed,
                &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "seed"],
            )
            .unwrap();
            git(&seed, &["push", bare.to_str().unwrap(), "main"]).unwrap();
        }
        bare
    }

    #[test]
    fn clone_repo_creates_the_folder_with_the_remote_checked_out() {
        let bare = bare_remote("clone", true);
        let parent = bare.parent().unwrap().join("dest");
        fs::create_dir_all(&parent).unwrap();

        let dest = clone_repo(&parent, bare.to_str().unwrap(), "proj").unwrap();
        assert_eq!(dest, parent.join("proj"));
        assert_eq!(fs::read_to_string(dest.join("README.md")).unwrap(), "hello\n");
        assert!(is_git_repo(&dest));
        assert_eq!(current_branch(&dest).as_deref(), Some("main"));
        let origin = git(&dest, &["remote", "get-url", "origin"]).unwrap();
        assert_eq!(origin.trim(), bare.to_str().unwrap());

        // A second clone into the same folder is refused before git runs.
        let err = clone_repo(&parent, bare.to_str().unwrap(), "proj").unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        fs::remove_dir_all(bare.parent().unwrap()).unwrap();
    }

    #[test]
    fn clone_repo_gives_an_empty_remote_a_branch() {
        let bare = bare_remote("clone-empty", false);
        let parent = bare.parent().unwrap().to_path_buf();

        let dest = clone_repo(&parent, bare.to_str().unwrap(), "empty").unwrap();
        // Without the bootstrap commit HEAD would be unborn and no session
        // worktree could be created in the workspace.
        assert!(head_exists(&dest));

        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn clone_repo_leaves_nothing_behind_when_git_fails() {
        let parent = std::env::temp_dir().join(format!("asm-clone-fail-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&parent).unwrap();

        let missing = parent.join("no-such-remote.git");
        let err = clone_repo(&parent, missing.to_str().unwrap(), "proj").unwrap_err();
        assert!(err.to_string().starts_with("git clone failed:"), "{err}");
        assert!(!err.to_string().contains("Cloning into"), "{err}");
        assert!(!parent.join("proj").exists());

        // Input checks run before git: a dash-led URL can't become an option.
        for (url, name, needle) in [
            ("  ", "proj", "URL is empty"),
            ("x", "a/b", "invalid folder name"),
            ("x", "..", "invalid folder name"),
        ] {
            let err = clone_repo(&parent, url, name).unwrap_err().to_string();
            assert!(err.contains(needle), "{url:?} {name:?}: {err}");
        }
        let err = clone_repo(&parent, "--upload-pack=touch pwned", "proj").unwrap_err();
        assert!(err.to_string().starts_with("git clone failed:"), "{err}");
        assert!(!parent.join("pwned").exists());

        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn create_worktree_repairs_an_unborn_repo() {
        let root = std::env::temp_dir().join(format!("asm-unborn-{}", uuid::Uuid::new_v4()));
        let worktree =
            std::env::temp_dir().join(format!("asm-unborn-worktree-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        // A bare `git init` with no commit — the state that used to fail with
        // "invalid reference: HEAD" when a session was created against it.
        git(&root, &["init"]).unwrap();
        assert!(!head_exists(&root));

        let branch = create_worktree(
            &root,
            &worktree,
            BranchSpec::Auto { name: "asm-session/test", base: "HEAD" },
        )
        .unwrap();
        assert_eq!(branch.as_deref(), Some("asm-session/test"));
        assert!(head_exists(&root));

        remove_worktree(&root, &worktree, true).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detach_refuses_a_different_checked_out_branch() {
        let (root, worktree) = test_repo("branch-attachment-wrong-branch");
        git(&worktree, &["switch", "-c", "other"]).unwrap();

        let error = detach_branch(&worktree, "feature/deploy-me")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not its recorded branch"), "{error}");
        assert_eq!(current_branch(&worktree).as_deref(), Some("other"));

        remove_worktree(&root, &worktree, true).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn attach_refuses_to_abandon_commits_made_while_detached() {
        let (root, worktree) = test_repo("branch-attachment-detached-commit");
        detach_branch(&worktree, "feature/deploy-me").unwrap();
        fs::write(worktree.join("detached.txt"), "important\n").unwrap();
        git(&worktree, &["add", "detached.txt"]).unwrap();
        git(&worktree, &["commit", "-m", "detached work"]).unwrap();

        let detached_head = git(&worktree, &["rev-parse", "HEAD"]).unwrap();
        let error = attach_branch(&worktree, "feature/deploy-me")
            .unwrap_err()
            .to_string();
        assert!(error.contains("preserve them before reattaching"), "{error}");
        assert_eq!(current_branch(&worktree), None);
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]).unwrap(), detached_head);

        remove_worktree(&root, &worktree, true).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
