use std::fs;

use tempfile::{TempDir, tempdir};

use super::*;
use crate::git::test_support::{git, git_output, repo_with_commit};

fn repo() -> (TempDir, PathBuf) {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    repo_with_commit(&repo, "initial\n");
    (temp, repo)
}

async fn removed(cwd: &Path, path: &str) -> Worktree {
    match remove(cwd, path).await.unwrap() {
        Removal::Done(worktree) => worktree,
        Removal::Discards(discard) => panic!("{discard:?}"),
    }
}

async fn discards(cwd: &Path, path: &str) -> Discard {
    match remove(cwd, path).await.unwrap() {
        Removal::Discards(discard) => discard,
        Removal::Done(worktree) => panic!("removed {worktree:?}"),
    }
}

#[tokio::test]
async fn add_creates_a_branch_and_remove_keeps_it() {
    let (_temp, repo) = repo();

    let added = add(&repo, "../topic", Some("feat/topic"), None).await.unwrap();
    assert_eq!(added.branch.as_deref(), Some("feat/topic"));
    assert!(added.path.join("file.txt").exists());

    let listed = list(&repo).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!((listed[0].branch.as_deref(), listed[0].current), (Some("main"), true));
    assert_eq!(listed[1], added);
    assert!(list(&added.path).await.unwrap()[1].current);

    assert_eq!(removed(&repo, "../topic").await, added);
    assert!(!added.path.exists());
    assert!(git_output(&repo, &["branch"]).contains("feat/topic"));

    let again = add(&repo, "../topic", Some("feat/topic"), None).await.unwrap();
    assert_eq!(again, added, "an existing branch is checked out");
}

#[tokio::test]
async fn add_without_a_branch_detaches_at_the_start_point() {
    let (_temp, repo) = repo();
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "second"]);

    let added = add(&repo, "../old", None, Some("HEAD~1")).await.unwrap();

    assert_eq!(added.branch, None);
    assert_eq!(added.head.unwrap(), git_output(&repo, &["rev-parse", "HEAD~1"]).trim());
}

#[tokio::test]
async fn a_new_branch_does_not_track_its_start_point() {
    let (temp, repo) = repo();
    git(temp.path(), &["clone", "-q", "repo", "clone"]);
    let clone = temp.path().join("clone");
    assert!(repo.exists());

    add(&clone, "../topic", Some("topic"), Some("origin/main")).await.unwrap();

    let upstream =
        git_output(&clone, &["for-each-ref", "--format=%(upstream)", "refs/heads/topic"]);
    assert_eq!(upstream.trim(), "");
}

#[tokio::test]
async fn refusals_are_caller_errors() {
    let (_temp, repo) = repo();
    let topic = add(&repo, "../topic", Some("topic"), None).await.unwrap();

    for refused in [
        add(&repo, "../second", Some("topic"), None).await,
        add(&repo, "../topic", Some("other"), None).await,
        add(&repo, "../third", Some("main"), Some("HEAD")).await,
        add(&repo, "../fourth", Some("--force"), None).await,
    ] {
        assert!(refused.as_ref().is_err_and(GitError::is_caller_error), "{refused:?}");
    }
    for (cwd, path) in
        [(&repo, "../missing"), (&repo, "."), (&topic.path, "."), (&topic.path, "../repo")]
    {
        let refused = remove(cwd, path).await.err().expect("must be refused");
        assert!(refused.is_caller_error(), "{refused:?}");
    }
    assert!(repo.exists() && topic.path.exists());
}

#[tokio::test]
async fn remove_keeps_changes_until_forced_and_never_takes_a_locked_one() {
    let (_temp, repo) = repo();
    let topic = add(&repo, "../topic", Some("topic"), None).await.unwrap();
    fs::write(topic.path.join("file.txt"), "edited\n").unwrap();
    fs::write(topic.path.join("untracked.txt"), "work\n").unwrap();

    let discard = discards(&repo, "../topic").await;
    assert_eq!(discard.changed, ["file.txt", "untracked.txt"]);

    git(&repo, &["worktree", "lock", "--reason", "in use", "../topic"]);
    assert_eq!(list(&repo).await.unwrap()[1].locked.as_deref(), Some("in use"));
    assert!(remove(&repo, "../topic").await.is_err());
    force_remove(&repo, &topic).await.unwrap_err();
    assert!(topic.path.join("untracked.txt").exists());

    git(&repo, &["worktree", "unlock", "../topic"]);
    force_remove(&repo, &topic).await.unwrap();
    assert!(!topic.path.exists());
}

#[tokio::test]
async fn a_clean_worktree_with_submodules_still_counts_as_a_loss() {
    let (temp, repo) = repo();
    let library = temp.path().join("library");
    fs::create_dir(&library).unwrap();
    repo_with_commit(&library, "library\n");
    let allow = ["-c", "protocol.file.allow=always", "submodule", "-q"];
    git(&repo, &[&allow[..], &["add", library.to_str().unwrap(), "library"]].concat());
    git(&repo, &["commit", "-q", "-m", "submodule"]);
    let topic = add(&repo, "../topic", Some("topic"), None).await.unwrap();
    git(&topic.path, &[&allow[..], &["update", "--init"]].concat());

    let discard = discards(&repo, "../topic").await;

    assert_eq!(discard.changed, [""; 0]);
    assert!(discard.reason.contains("submodules"), "{}", discard.reason);
}

#[tokio::test]
async fn remove_clears_a_worktree_whose_directory_is_gone() {
    let (_temp, repo) = repo();
    let topic = add(&repo, "../topic", Some("topic"), None).await.unwrap();
    fs::remove_dir_all(&topic.path).unwrap();
    assert!(list(&repo).await.unwrap()[1].prunable.is_some());

    removed(&repo, "../topic").await;

    assert_eq!(list(&repo).await.unwrap().len(), 1);
}
