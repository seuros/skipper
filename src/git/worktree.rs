//! Linked worktrees through the `git` binary: gitoxide reads them but cannot
//! add or remove one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::git::{GitError, open_repo};

const TIMEOUT: Duration = Duration::from_secs(110);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Worktree {
    pub path: PathBuf,
    /// Null when bare.
    pub head: Option<String>,
    /// Null when detached or bare.
    pub branch: Option<String>,
    /// The one this server runs in.
    pub current: bool,
    /// Why it is locked; empty when no reason was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<String>,
    /// Why git considers it stale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prunable: Option<String>,
}

/// What a plain `git worktree remove` came to.
pub enum Removal {
    Done(Worktree),
    /// Git refused: only force removes it, and that loses something.
    Discards(Discard),
}

/// What force would throw away, settled before anyone is asked to approve it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discard {
    pub worktree: Worktree,
    /// Why git refused.
    pub reason: String,
    pub changed: Vec<String>,
}

impl Discard {
    pub fn summary(&self) -> String {
        const SHOWN: usize = 10;
        let Worktree { path, branch, .. } = &self.worktree;
        let branch = branch.as_deref().unwrap_or("detached");
        let lost = match self.changed.len() {
            0 => String::new(),
            n if n > SHOWN => {
                format!("; discards {} and {} more", self.changed[..SHOWN].join(", "), n - SHOWN)
            }
            _ => format!("; discards {}", self.changed.join(", ")),
        };
        format!("force-remove worktree {} ({branch}): {}{lost}", path.display(), self.reason)
    }
}

/// Every worktree of the repository, the main one first.
pub async fn list(cwd: &Path) -> Result<Vec<Worktree>, GitError> {
    let current = open_repo(cwd)?.workdir().and_then(|dir| dir.canonicalize().ok());
    let output = git(cwd, &["worktree", "list", "--porcelain", "-z"]).await?;
    Ok(output
        .split("\0\0")
        .filter(|record| !record.is_empty())
        .map(|record| parse(record, current.as_deref()))
        .collect())
}

fn parse(record: &str, current: Option<&Path>) -> Worktree {
    let field = |key: &str| {
        record.split('\0').find_map(|line| {
            let (name, value) = line.split_once(' ').unwrap_or((line, ""));
            (name == key).then_some(value)
        })
    };
    let path = PathBuf::from(field("worktree").unwrap_or_default());
    Worktree {
        current: current == Some(path.as_path()),
        path,
        head: field("HEAD").map(str::to_owned),
        branch: field("branch").map(|name| name.trim_start_matches("refs/heads/").to_owned()),
        locked: field("locked").map(str::to_owned),
        prunable: field("prunable").map(str::to_owned),
    }
}

/// Check out `branch` at `path`, creating it from `start_point` (default:
/// HEAD) when it does not exist. Without a branch, HEAD is detached there.
pub async fn add(
    cwd: &Path,
    path: &str,
    branch: Option<&str>,
    start_point: Option<&str>,
) -> Result<Worktree, GitError> {
    let start = start_point.unwrap_or("HEAD");
    match branch {
        None => git(cwd, &["worktree", "add", "--detach", "--", path, start]).await?,
        Some(branch) => {
            crate::git::checked_ref(branch)?;
            let exists = open_repo(cwd)?
                .try_find_reference(&format!("refs/heads/{branch}"))
                .map_err(|e| GitError::InvalidInput(e.to_string()))?
                .is_some();
            if exists && start_point.is_some() {
                return Err(GitError::InvalidInput(format!(
                    "branch {branch:?} exists; start_point is only for a new one"
                )));
            }
            if exists {
                git(cwd, &["worktree", "add", "--", path, branch]).await?
            } else {
                let args = ["worktree", "add", "--no-track", "-b", branch, "--", path, start];
                git(cwd, &args).await?
            }
        }
    };
    find(cwd, path).await
}

/// Remove the worktree at `path`, keeping its branch, unless that loses
/// something. Git never removes a locked or the main worktree.
pub async fn remove(cwd: &Path, path: &str) -> Result<Removal, GitError> {
    let worktree = find(cwd, path).await?;
    if worktree.current {
        return Err(GitError::InvalidInput("cannot remove the worktree skipper runs in".into()));
    }
    let target = worktree.path.to_string_lossy();
    let reason = match git(cwd, &["worktree", "remove", "--", &target]).await {
        Ok(_) => return Ok(Removal::Done(worktree)),
        Err(GitError::InvalidInput(reason)) => reason,
        Err(e) => return Err(e),
    };
    let main = list(cwd).await?.first().is_some_and(|main| main.path == worktree.path);
    if main || worktree.locked.is_some() {
        return Err(GitError::InvalidInput(reason));
    }
    let changed = git(&worktree.path, &["status", "--porcelain", "-z", "--no-renames"]).await?;
    let changed = changed.split('\0').filter_map(|entry| entry.get(3..)).map(str::to_owned);
    let changed = changed.collect();
    let reason = reason.trim_start_matches("fatal: ").to_owned();
    Ok(Removal::Discards(Discard { worktree, reason, changed }))
}

/// Remove a worktree with everything uncommitted in it.
pub async fn force_remove(cwd: &Path, worktree: &Worktree) -> Result<(), GitError> {
    let target = worktree.path.to_string_lossy();
    git(cwd, &["worktree", "remove", "--force", "--", &target]).await.map(drop)
}

async fn find(cwd: &Path, path: &str) -> Result<Worktree, GitError> {
    let wanted = resolved(&cwd.join(path));
    list(cwd)
        .await?
        .into_iter()
        .find(|worktree| worktree.path == wanted)
        .ok_or_else(|| GitError::PathNotFound(format!("no worktree at {}", wanted.display())))
}

/// `path` with symlinks resolved, as git records it. The directory of a stale
/// worktree is gone, so then only its parent is resolved.
fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| {
        path.parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(path.file_name())
            .map_or_else(|| path.to_owned(), |(parent, name)| parent.join(name))
    })
}

/// Git's refusals (path taken, branch checked out, uncommitted changes) are
/// the caller's to fix.
async fn git(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = crate::git::sync::git(cwd, args, TIMEOUT).await?;
    if output.success() {
        Ok(output.stdout)
    } else {
        Err(GitError::InvalidInput(output.stderr.trim().to_owned()))
    }
}

#[cfg(test)]
mod tests;
