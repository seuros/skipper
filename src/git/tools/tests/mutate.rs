use super::*;
use crate::git::tools::target_repo;
#[test]
fn execute_git_add_and_commit_create_initial_and_followup_commits() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    init_repo(dir);

    let file = dir.join("file.txt");
    fs::write(&file, "alpha\n").expect("write file");

    let added =
        execute_git_add_structured(dir, GitAddParams { paths: vec!["file.txt".to_string()] })
            .expect("add");
    assert_eq!(added["staged"], serde_json::json!(["file.txt"]));
    assert_eq!(added["removed"], serde_json::json!([]));

    let status = crate::git::status(dir).expect("status");
    assert_eq!(status.staged.len(), 1);
    assert_eq!(status.staged[0].path, "file.txt");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let hook = dir.join(".git/hooks/pre-commit");
        fs::create_dir_all(hook.parent().expect("hook parent")).expect("create hooks dir");
        fs::write(&hook, "#!/bin/sh\necho hook-ran > \"$PWD/hook-ran\"\nexit 1\n")
            .expect("write hook");
        let mut permissions = fs::metadata(&hook).expect("hook metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions).expect("make hook executable");
    }

    let committed = commit(dir, "initial commit", false).expect("commit");
    assert_eq!(committed["operation"], "create");
    assert_eq!(committed["previous_sha"], serde_json::Value::Null);
    assert_eq!(committed["signed"], false, "commit.gpgsign is unset");
    assert_eq!(committed["subject"], "initial commit");
    assert_eq!(committed["trailers"], serde_json::json!([]));
    assert_eq!(committed["committed_paths"], serde_json::json!(["file.txt"]));
    assert_ne!(committed["sha"].as_str().unwrap_or_default(), "");
    assert_eq!(git_output(dir, &["show", "HEAD:file.txt"]), "alpha\n");
    assert!(!dir.join("hook-ran").exists(), "Git hooks must not run");

    fs::write(&file, "beta\n").expect("modify tracked file");
    fs::write(dir.join("untracked.txt"), "leave me out\n").expect("write untracked file");

    execute_git_add_structured(dir, GitAddParams { paths: vec!["file.txt".to_string()] })
        .expect("stage tracked file");
    commit(dir, "update tracked file", false).expect("followup commit");

    assert_eq!(git_output(dir, &["show", "HEAD:file.txt"]), "beta\n");
    assert!(
        git_output(dir, &["status", "--porcelain"]).contains("?? untracked.txt"),
        "unrequested files must remain untracked"
    );

    let empty = commit(dir, "empty", false).expect_err("empty commit must fail");
    assert_eq!(empty, GitToolError::Caller("nothing staged to commit".to_string()));
}

#[test]
fn execute_git_commit_appends_structured_trailers_and_returns_them() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    init_repo(dir);
    fs::write(dir.join("file.txt"), "alpha\n").expect("write file");
    git(dir, &["add", "file.txt"]);

    let committed = execute_git_commit_structured(
        dir,
        GitCommitParams {
            message: " Implement commit trailers\n\nKeep the API structured. ".to_string(),
            trailers: vec![
                CommitTrailer {
                    token: " Signed-off-by ".to_string(),
                    value: " Mira Tenner <mira-agent@agentmail.to> ".to_string(),
                },
                CommitTrailer {
                    token: "Co-authored-by".to_string(),
                    value: "Daniel Tenner <daniel@tenner.org>".to_string(),
                },
            ],
            amend: false,
        },
    )
    .expect("commit with trailers");

    assert_eq!(committed["operation"], "create");
    assert_eq!(committed["previous_sha"], serde_json::Value::Null);
    assert_eq!(
        committed["trailers"],
        serde_json::json!([
            {
                "token": "Signed-off-by",
                "value": "Mira Tenner <mira-agent@agentmail.to>"
            },
            {
                "token": "Co-authored-by",
                "value": "Daniel Tenner <daniel@tenner.org>"
            }
        ])
    );
    assert_eq!(
        git_output(dir, &["show", "-s", "--format=%B", "HEAD"]),
        concat!(
            "Implement commit trailers\n\n",
            "Keep the API structured.\n\n",
            "Signed-off-by: Mira Tenner <mira-agent@agentmail.to>\n",
            "Co-authored-by: Daniel Tenner <daniel@tenner.org>\n"
        )
    );

    let shown = crate::git::show(dir, None).expect("show committed trailers");
    assert_eq!(
        shown.trailers,
        vec![
            CommitTrailer {
                token: "Signed-off-by".to_string(),
                value: "Mira Tenner <mira-agent@agentmail.to>".to_string(),
            },
            CommitTrailer {
                token: "Co-authored-by".to_string(),
                value: "Daniel Tenner <daniel@tenner.org>".to_string(),
            },
        ]
    );
}

#[test]
fn execute_git_commit_rejects_invalid_structured_trailers() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    init_repo(dir);
    fs::write(dir.join("file.txt"), "alpha\n").expect("write file");
    git(dir, &["add", "file.txt"]);

    let invalid = [
        (
            CommitTrailer {
                token: "Signed off by".to_string(),
                value: "Test User <test@example.com>".to_string(),
            },
            "invalid commit trailer token",
        ),
        (
            CommitTrailer {
                token: "Signed-off-by".to_string(),
                value: "Test User\nInjected-by: Someone".to_string(),
            },
            "must be a single line",
        ),
        (
            CommitTrailer { token: "Signed-off-by".to_string(), value: "   ".to_string() },
            "must not be empty",
        ),
    ];

    for (trailer, expected) in invalid {
        let error = execute_git_commit_structured(
            dir,
            GitCommitParams {
                message: "invalid trailer".to_string(),
                trailers: vec![trailer],
                amend: false,
            },
        )
        .expect_err("invalid trailer must be rejected");
        assert!(error.to_string().contains(expected), "unexpected error: {error}");
    }

    assert_eq!(
        git_output(dir, &["rev-list", "--count", "--all"]),
        "0\n",
        "invalid trailers must not create a commit"
    );
}

#[test]
fn execute_git_add_stages_deletions_and_rejects_unsafe_paths() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    init_repo(dir);

    fs::write(dir.join("tracked.txt"), "tracked\n").expect("write tracked file");
    git(dir, &["add", "tracked.txt"]);
    git(dir, &["commit", "-m", "initial"]);

    fs::remove_file(dir.join("tracked.txt")).expect("remove tracked file");
    let deleted =
        execute_git_add_structured(dir, GitAddParams { paths: vec!["tracked.txt".to_string()] })
            .expect("stage deletion");
    assert_eq!(deleted["removed"], serde_json::json!(["tracked.txt"]));

    fs::write(dir.join(".gitignore"), "*.log\n").expect("write ignore file");
    fs::write(dir.join("ignored.log"), "ignored\n").expect("write ignored file");
    let ignored =
        execute_git_add_structured(dir, GitAddParams { paths: vec!["ignored.log".to_string()] })
            .expect_err("ignored file must fail");
    assert!(ignored.to_string().contains("path is ignored: ignored.log"));

    let traversal =
        execute_git_add_structured(dir, GitAddParams { paths: vec!["../outside.txt".to_string()] })
            .expect_err("path traversal must fail");
    assert!(traversal.to_string().contains("may not escape the repository"));

    let directory =
        execute_git_add_structured(dir, GitAddParams { paths: vec![".git".to_string()] })
            .expect_err("git directory must fail");
    assert!(directory.to_string().contains("Git directory"));
}

#[test]
fn execute_git_add_bulk_deduplicates_in_request_order() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();
    git(dir, &["init"]);
    let expected: Vec<_> = (0..40).rev().map(|i| format!("file-{i}.txt")).collect();
    for path in &expected {
        fs::write(dir.join(path), "content\n").expect("write file");
    }
    let mut paths = expected.clone();
    paths.extend(expected.iter().map(|path| format!("./{path}")));
    let added = execute_git_add_structured(dir, GitAddParams { paths }).expect("bulk add");
    assert_eq!(added["staged"], serde_json::json!(expected));
}

#[test]
fn execute_git_add_paths_are_relative_to_repository_root() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    git(dir, &["init"]);
    fs::create_dir(dir.join("nested")).expect("create nested directory");
    fs::write(dir.join("root.txt"), "root\n").expect("write root file");

    let added = execute_git_add_structured(
        &dir.join("nested"),
        GitAddParams { paths: vec!["root.txt".to_string()] },
    )
    .expect("stage root-relative path from nested cwd");

    assert_eq!(added["staged"], serde_json::json!(["root.txt"]));
    assert_eq!(git_output(dir, &["diff", "--cached", "--name-only"]), "root.txt\n");
}

#[test]
fn execute_git_commit_preserves_an_unchecked_out_gitlink() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    init_repo(dir);

    fs::write(dir.join("file.txt"), "alpha\n").expect("write file");
    git(dir, &["add", "file.txt"]);
    git(dir, &["commit", "-m", "initial"]);

    let gitlink_id = git_output(dir, &["rev-parse", "HEAD"]).trim().to_string();
    git(dir, &["update-index", "--add", "--cacheinfo", "160000", &gitlink_id, "vendor/reference"]);
    git(dir, &["commit", "-m", "add gitlink"]);

    fs::write(dir.join("file.txt"), "beta\n").expect("modify file");
    execute_git_add_structured(dir, GitAddParams { paths: vec!["file.txt".to_string()] })
        .expect("stage file");
    commit(dir, "update file", false).expect("commit while preserving gitlink");

    assert!(
        git_output(dir, &["ls-tree", "HEAD", "vendor/reference"]).contains(&gitlink_id),
        "unchanged gitlink must be preserved"
    );
}

#[test]
fn git_add_and_commit_stage_only_the_checked_out_submodule_pin() {
    let parent = tempdir().expect("parent");
    let upstream = tempdir().expect("upstream");
    let dir = parent.path();
    let source = upstream.path();
    init_repo(dir);
    repo_with_commit(source, "base\n");
    git(source, &["commit", "--allow-empty", "-m", "next"]);
    let pin = git_output(source, &["rev-parse", "HEAD"]);
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.to_str().expect("source path"),
            "sub",
        ],
    );
    // A gitlink staged by native Git is also valid for Skipper to commit.
    commit(dir, "add submodule", false).expect("initial commit");
    let sub = dir.join("sub");
    assert_eq!(target_repo(dir, Some("sub")).expect("target"), sub.canonicalize().unwrap());
    for invalid in ["..", "sub/file.txt", ".git", "/"] {
        assert!(target_repo(dir, Some(invalid)).is_err());
    }
    git(&sub, &["checkout", "--detach", "HEAD^"]);
    git(dir, &["add", "sub"]);
    git(dir, &["commit", "-m", "pin base"]);
    git(&sub, &["checkout", pin.trim()]);
    fs::write(sub.join("file.txt"), "dirty\n").expect("dirty submodule");

    let add =
        |path: &str| execute_git_add_structured(dir, GitAddParams { paths: vec![path.into()] });
    add("sub/file.txt").expect_err("cannot stage a child of a gitlink");
    let added = add("sub").expect("stage pin");
    assert_eq!(added["staged"], serde_json::json!(["sub"]));
    assert_eq!(
        git_output(dir, &["ls-files", "--stage", "sub"]),
        format!("160000 {} 0\tsub\n", pin.trim()),
    );
    assert_eq!(git_output(&sub, &["diff", "--cached", "--name-only"]), "");

    // Commit reads the parent's index, not the submodule's current HEAD.
    git(&sub, &["checkout", "HEAD^"]);
    let committed = commit(dir, "pin next", false).expect("commit pin");
    assert_eq!(committed["committed_paths"], serde_json::json!(["sub"]));
    assert_eq!(git_output(dir, &["rev-parse", "HEAD:sub"]), pin);
    let child = target_repo(dir, Some("sub")).expect("resolve submodule");
    git(&child, &["config", "user.email", "test@example.com"]);
    git(&child, &["config", "user.name", "Test"]);
    fs::write(child.join("file.txt"), "submodule commit\n").expect("write");
    execute_git_add_structured(&child, GitAddParams { paths: vec!["file.txt".into()] })
        .expect("add");
    commit(&child, "child only", false).expect("commit in child");
    assert_eq!(git_output(dir, &["rev-parse", "HEAD:sub"]), pin);
    git(dir, &["submodule", "deinit", "-f", "sub"]);
    add("sub").expect_err("uninitialized checkout has no HEAD to stage");
    assert_eq!(git_output(dir, &["diff", "--cached", "--name-only"]), "");
    fs::create_dir(dir.join("embedded")).expect("embedded directory");
    repo_with_commit(&dir.join("embedded"), "embedded\n");
    add("embedded").expect_err("do not create an untracked gitlink");
}

#[test]
fn execute_git_commit_amends_message_and_includes_staged_changes() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();

    init_repo(dir);
    fs::write(dir.join("file.txt"), "alpha\n").expect("write file");
    git(dir, &["add", "file.txt"]);
    git(dir, &["commit", "-m", "initial"]);
    fs::write(dir.join("second.txt"), "second\n").expect("write second file");
    git(dir, &["add", "second.txt"]);
    git(dir, &["commit", "-m", "second"]);

    let original_sha = git_output(dir, &["rev-parse", "HEAD"]).trim().to_string();
    let original_parent = git_output(dir, &["rev-parse", "HEAD^"]).trim().to_string();
    let original_author = git_output(dir, &["show", "-s", "--format=%an|%ae|%at", "HEAD"]);

    let message_only = commit(dir, "second, revised", true).expect("amend message");

    assert_eq!(message_only["operation"], "amend");
    assert_eq!(message_only["previous_sha"].as_str(), Some(original_sha.as_str()));
    assert_eq!(message_only["subject"], "second, revised");
    assert_eq!(message_only["trailers"], serde_json::json!([]));
    assert_eq!(message_only["committed_paths"], serde_json::json!([]));
    assert_ne!(message_only["sha"].as_str().expect("amended sha"), original_sha);
    assert_eq!(git_output(dir, &["rev-parse", "HEAD^"]).trim(), original_parent);
    assert_eq!(
        git_output(dir, &["show", "-s", "--format=%an|%ae|%at", "HEAD"]),
        original_author,
        "amend must preserve the original author"
    );
    assert_eq!(git_output(dir, &["rev-list", "--count", "HEAD"]), "2\n");

    fs::write(dir.join("second.txt"), "updated\n").expect("update second file");
    execute_git_add_structured(dir, GitAddParams { paths: vec!["second.txt".to_string()] })
        .expect("stage amended content");
    let with_changes =
        commit(dir, "second, revised again", true).expect("amend with staged change");

    assert_eq!(with_changes["committed_paths"], serde_json::json!(["second.txt"]));
    assert_eq!(git_output(dir, &["show", "HEAD:second.txt"]), "updated\n");
    assert_eq!(git_output(dir, &["rev-parse", "HEAD^"]).trim(), original_parent);
    assert_eq!(git_output(dir, &["rev-list", "--count", "HEAD"]), "2\n");

    git(dir, &["checkout", "--detach", "HEAD"]);
    let detached = commit(dir, "detached revision", true).expect("amend detached HEAD");
    assert_eq!(detached["detached"], true);
    assert_eq!(detached["branch"], serde_json::Value::Null);
    assert_eq!(git_output(dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD\n");
    assert_eq!(git_output(dir, &["rev-parse", "HEAD^"]).trim(), original_parent);
}

#[test]
fn execute_git_commit_rejects_amend_without_head_commit() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();
    git(dir, &["init"]);

    let error = commit(dir, "cannot exist", true).expect_err("unborn HEAD must not be amendable");

    assert!(error.to_string().contains("cannot amend because HEAD has no commit"));
}

#[test]
fn execute_git_add_stages_several_new_files_in_one_call() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();
    repo_with_commit(dir, "alpha\n");
    for name in ["zeta.txt", "beta.txt", "file.txt"] {
        fs::write(dir.join(name), format!("{name} changed\n")).expect("write file");
    }

    let paths = ["zeta.txt", "beta.txt", "file.txt", "zeta.txt"].map(String::from).to_vec();
    let added = execute_git_add_structured(dir, GitAddParams { paths }).expect("add");
    assert_eq!(added["staged"], serde_json::json!(["zeta.txt", "beta.txt", "file.txt"]));

    // git itself reads the written index: sorted, every entry there.
    assert_eq!(
        git_output(dir, &["diff", "--cached", "--name-only"]),
        "beta.txt\nfile.txt\nzeta.txt\n"
    );
}

#[test]
fn execute_git_commit_signs_when_commit_gpgsign_is_set() {
    let temp = tempdir().expect("tempdir");
    let dir = temp.path();
    repo_with_commit(dir, "alpha\n");

    // REAL: a throwaway key, no passphrase; git config asks for ssh signing.
    let key = dir.join(".git").join("signing-key");
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .expect("run ssh-keygen");
    assert!(made.success(), "ssh-keygen failed");
    git(dir, &["config", "gpg.format", "ssh"]);
    git(dir, &["config", "user.signingKey", key.to_str().expect("utf8 key path")]);
    git(dir, &["config", "commit.gpgsign", "true"]);

    fs::write(dir.join("file.txt"), "beta\n").expect("write file");
    git(dir, &["add", "file.txt"]);
    let signed = commit(dir, "signed", false).expect("signed commit");
    assert_eq!(signed["signed"], true);
    assert!(
        git_output(dir, &["cat-file", "commit", "HEAD"]).contains("-----BEGIN SSH SIGNATURE-----"),
        "HEAD carries an SSH signature"
    );
    // git itself accepts it for the committer's key.
    let public = fs::read_to_string(key.with_extension("pub")).expect("public key");
    let allowed = dir.join(".git").join("allowed-signers");
    fs::write(&allowed, format!("test@example.com {public}")).expect("allowed signers");
    let allowed = format!("gpg.ssh.allowedSignersFile={}", allowed.display());
    git(dir, &["-c", &allowed, "verify-commit", "HEAD"]);

    // A key that cannot sign refuses the commit and leaves HEAD where it was.
    let head = git_output(dir, &["rev-parse", "HEAD"]);
    git(dir, &["config", "user.signingKey", "/nonexistent/signing-key"]);
    fs::write(dir.join("file.txt"), "gamma\n").expect("write file");
    git(dir, &["add", "file.txt"]);
    let refused = commit(dir, "unsignable", false).expect_err("signing must fail");
    assert!(refused.to_string().contains("signing failed"), "{refused}");
    assert_eq!(git_output(dir, &["rev-parse", "HEAD"]), head);
}
