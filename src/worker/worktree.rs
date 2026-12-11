//! A worker's git worktree: created by the parent, written by the worker, committed and
//! removed by the parent. The worker never runs git; its profile denies it the
//! repository's `.git`, so every git command here runs in the parent.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// One worker's worktree and the branch it sits on.
#[derive(Debug)]
pub struct Worktree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
}

/// What the parent committed for a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The new commit, or `None` when the worker changed nothing.
    pub sha: Option<String>,
    /// `git diff --stat` of that commit; empty when nothing changed.
    pub stat: String,
}

/// A worker name is part of a branch and a path: lowercase letters, digits and `-` only.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .await
        .context("worker: cannot run git")?;
    if !out.status.success() {
        bail!(
            "worker: git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The repository's common `.git` directory (shared by all its worktrees), absolute.
pub async fn git_dir(repo: &Path) -> Result<PathBuf> {
    let d = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    Ok(PathBuf::from(d))
}

impl Worktree {
    /// Add a worktree for `name` at `parent/name` on a new branch `re-worker/<name>` from
    /// `base`. `parent` must lie outside the repository.
    pub async fn create(repo: &Path, parent: &Path, name: &str, base: &str) -> Result<Self> {
        if !valid_name(name) {
            bail!("worker: invalid name {name:?}");
        }
        let repo = repo.canonicalize().context("worker: repository")?;
        let parent = parent.canonicalize().context("worker: worktree parent")?;
        if parent.starts_with(&repo) {
            bail!("worker: worktrees must live outside the repository");
        }
        let base = git(
            &repo,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
        )
        .await?;
        let path = parent.join(name);
        let branch = format!("re-worker/{name}");
        let p = path.to_str().context("worker: path is not UTF-8")?;
        git(&repo, &["worktree", "add", "-q", "-b", &branch, p, &base]).await?;
        Ok(Self {
            repo,
            path,
            branch,
            base,
        })
    }

    /// Commit everything the worker left in the worktree, as the parent.
    pub async fn commit(&self, message: &str) -> Result<Committed> {
        git(&self.path, &["add", "-A"]).await?;
        let staged = git(&self.path, &["diff", "--cached", "--name-only"]).await?;
        if staged.is_empty() {
            return Ok(Committed {
                sha: None,
                stat: String::new(),
            });
        }
        git(&self.path, &["commit", "-q", "--no-verify", "-m", message]).await?;
        let sha = git(&self.path, &["rev-parse", "HEAD"]).await?;
        let stat = git(&self.path, &["diff", "--stat", &self.base, &sha]).await?;
        Ok(Committed {
            sha: Some(sha),
            stat,
        })
    }

    /// Remove the worktree. The branch stays when it holds a commit; a branch with no
    /// commit of its own is deleted too.
    pub async fn remove(&self, keep_branch: bool) -> Result<()> {
        let p = self.path.to_str().context("worker: path is not UTF-8")?;
        git(&self.repo, &["worktree", "remove", "--force", p]).await?;
        if !keep_branch {
            git(&self.repo, &["branch", "-q", "-D", &self.branch]).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod tests;
