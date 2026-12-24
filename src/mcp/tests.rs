use super::*;
use mcp_host::protocol::meta::{CLIENT_CAPABILITIES_KEY, PROTOCOL_VERSION_KEY};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git").current_dir(cwd).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn initialize(server: &Server, id: &str) {
    let response = server
        .handle_request(
            id,
            JsonRpcRequest::new(
                json!(1),
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "skipper-regression", "version": "1"}
                })),
            ),
        )
        .await
        .unwrap();
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(response.result.unwrap()["protocolVersion"], "2025-11-25");
    server
        .handle_request(id, JsonRpcRequest::notification("notifications/initialized", None))
        .await;
}

#[tokio::test]
async fn watcher_delivery_honors_declared_capabilities_and_log_level() {
    for (logging, list_changed, quiet, expected) in [
        (true, true, false, 2),
        (true, true, true, 1),
        (false, true, false, 1),
        (true, false, false, 1),
        (false, false, false, 0),
    ] {
        let mut builder = Server::builder("skipper-test", "1").with_tools(list_changed);
        if logging {
            builder = builder.with_logging();
        }
        let server = builder.build();
        initialize(&server, "watcher").await;
        if quiet {
            let response = server
                .handle_request(
                    "watcher",
                    JsonRpcRequest::new(
                        json!(2),
                        "logging/setLevel",
                        Some(json!({"level": "error"})),
                    ),
                )
                .await
                .unwrap();
            assert!(response.error.is_none(), "{response:?}");
        }
        let before = server.notification_queue_stats().queued;
        notify_watcher(
            &server,
            &crate::watcher::Notification {
                watcher: RemoteWatcher::NAME,
                message: "remote changed".into(),
                data: json!({"forges": ["github"]}),
            },
        );
        assert_eq!(
            server.notification_queue_stats().queued - before,
            expected,
            "logging={logging}, list_changed={list_changed}, quiet={quiet}"
        );
    }
}

#[tokio::test]
async fn registered_git_tools_negotiate_and_reject_invalid_arguments() {
    let server = Server::builder("skipper-test", "1")
        .with_tools(true)
        .with_environment(McpEnvironment {
            env: Arc::new(crate::environment::SkipperEnvironment::with_hosts(
                std::env::current_dir().unwrap(),
                ForgeHosts::with_defaults(),
            )),
            registry: Arc::new(Registry::with_defaults(|_| true)),
            writes: WritesConfig::default(),
        })
        .build();
    server.register_router(git::router(), Arc::new(crate::git::GitServer)).unwrap();
    initialize(&server, "git").await;
    let listed = server
        .handle_request("git", JsonRpcRequest::new(json!(2), "tools/list", None))
        .await
        .unwrap()
        .result
        .unwrap();
    assert!(listed["tools"].as_array().unwrap().iter().any(|t| t["name"] == "git_log"));
    let response = server
        .handle_request(
            "git",
            JsonRpcRequest::new(
                json!(3),
                "tools/call",
                Some(json!({"name": "git_log", "arguments": {"limit": "invalid"}})),
            ),
        )
        .await
        .unwrap();
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(response.result.unwrap()["isError"], true);
    let response = server
        .handle_request(
            "git",
            JsonRpcRequest::new(
                json!(4),
                "tools/call",
                Some(json!({"name": "git_log", "arguments": {"limit": 1}})),
            ),
        )
        .await
        .unwrap();
    assert!(response.error.is_none(), "{response:?}");
    let result = response.result.unwrap();
    assert_ne!(result["isError"], true, "{result}");
    assert!(result["structuredContent"].is_object(), "{result}");
}

struct PushFixture {
    _temp: tempfile::TempDir,
    bare: PathBuf,
    work: PathBuf,
    server: Server,
}

impl PushFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let bare = temp.path().join("remote.git");
        let work = temp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(temp.path(), &["init", "--bare", bare.to_str().unwrap()]);
        git(&work, &["init", "--initial-branch=main"]);
        git(&work, &["config", "user.name", "Skipper test"]);
        git(&work, &["config", "user.email", "skipper-test@example.invalid"]);
        git(&work, &["commit", "--allow-empty", "-m", "initial"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);

        let env = Arc::new(crate::environment::SkipperEnvironment::with_hosts(
            &work,
            ForgeHosts::with_defaults(),
        ));
        let registry = Arc::new(Registry::with_defaults(|_| true));
        let writes = WritesConfig { enabled: true, confirm: true };
        let server = Server::builder("skipper-test", "1")
            .with_tools(true)
            .with_environment(McpEnvironment {
                env: env.clone(),
                registry: registry.clone(),
                writes,
            })
            .build();
        server
            .register_router(
                tools::router(),
                Arc::new(SkipperServer {
                    #[cfg(any(feature = "github", feature = "gitlab"))]
                    registry,
                    #[cfg(feature = "tea")]
                    cwd: work.clone(),
                    env,
                    writes,
                    #[cfg(feature = "github")]
                    pr_watcher: crate::pr_watch::PrWatcher::new(Arc::new(
                        crate::environment::SkipperEnvironment::with_hosts(
                            &work,
                            ForgeHosts::with_defaults(),
                        ),
                    )),
                }),
            )
            .unwrap();
        Self { _temp: temp, bare, work, server }
    }

    fn commit(&self, message: &str) -> String {
        git(&self.work, &["commit", "--allow-empty", "-m", message]);
        main_of(&["-C", self.work.to_str().unwrap()]).unwrap()
    }

    fn pushed(&self) -> Option<String> {
        main_of(&["--git-dir", self.bare.to_str().unwrap()])
    }

    fn bare(&self, name: &str) -> PathBuf {
        let bare = self.work.with_file_name(name);
        git(&self.work, &["init", "--bare", bare.to_str().unwrap()]);
        bare
    }

    fn prompt(&self, object: &str) -> String {
        format!("push refs/heads/main ({}) to origin ({})", &object[..7], self.bare.display())
    }

    async fn push(&self, capabilities: Value, mut extra: Value) -> Value {
        if extra["name"].is_null() {
            extra["name"] = json!("git_push");
        }
        if extra["arguments"].is_null() {
            extra["arguments"] = json!({"remotes": ["origin"]});
        }
        extra["_meta"] =
            json!({PROTOCOL_VERSION_KEY: "2026-07-28", CLIENT_CAPABILITIES_KEY: capabilities});
        let response = self
            .server
            .handle_stateless_request(
                "stateless",
                JsonRpcRequest::new(json!(1), "tools/call", Some(extra)),
            )
            .await
            .unwrap();
        assert!(response.error.is_none(), "{response:?}");
        response.result.unwrap()
    }

    async fn asked(&self) -> (String, Value) {
        self.asked_again(json!({})).await
    }

    async fn asked_again(&self, extra: Value) -> (String, Value) {
        let mut result = self.push(forms(), extra).await;
        assert_eq!(result["resultType"], "input_required", "{result}");
        let prompt = result["inputRequests"]["approve"]["params"]["message"].as_str().unwrap();
        (prompt.to_owned(), result["requestState"].take())
    }
}

fn main_of(repo: &[&str]) -> Option<String> {
    rev_of(repo, "refs/heads/main")
}

fn rev_of(repo: &[&str], name: &str) -> Option<String> {
    let rev = ["rev-parse", "--verify", "--quiet", name];
    let rev = Command::new("git").args(repo).args(rev).output().unwrap();
    rev.status.success().then(|| String::from_utf8(rev.stdout).unwrap().trim().to_owned())
}

fn forms() -> Value {
    json!({"elicitation": {"form": {}}})
}

fn answering(state: &Value, action: &str, approve: bool) -> Value {
    let mut answer = json!({"action": action});
    if action == "accept" {
        answer["content"] = json!({"approve": approve});
    }
    json!({"requestState": state, "inputResponses": {"approve": answer}})
}

#[tokio::test]
async fn client_without_elicitation_can_push_when_writes_are_enabled_and_confirm_is_defaulted_on() {
    let fixture = PushFixture::new();
    initialize(&fixture.server, "headless").await;

    let response = fixture
        .server
        .handle_request(
            "headless",
            JsonRpcRequest::new(
                json!(2),
                "tools/call",
                Some(json!({"name": "git_push", "arguments": {"remotes": ["origin"]}})),
            ),
        )
        .await
        .unwrap();
    assert!(response.error.is_none(), "{response:?}");
    let result = response.result.unwrap();
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["pushed"].as_array().unwrap().len(), 1);
    assert!(fixture.pushed().is_some(), "headless git_push did not update the local remote");

    let second = fixture.commit("second");
    let result = fixture.push(json!({}), json!({})).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(
        fixture.pushed(),
        Some(second),
        "stateless git_push without elicitation did not update the local remote"
    );
}

#[tokio::test]
async fn stateless_push_waits_for_the_approval_of_the_commit_it_showed() {
    let fixture = PushFixture::new();
    let first = fixture.commit("first");

    let (prompt, state) = fixture.asked().await;
    assert_eq!(prompt, fixture.prompt(&first));
    assert_eq!(fixture.pushed(), None, "pushed before the approval");

    let result = fixture.push(forms(), answering(&state, "accept", true)).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["pushed"][0]["ok"], true, "{result}");
    assert_eq!(fixture.pushed(), Some(first));
}

#[tokio::test]
async fn stateless_push_declined_or_cancelled_pushes_nothing() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;

    for answer in [
        answering(&state, "decline", false),
        answering(&state, "cancel", false),
        answering(&state, "accept", false),
    ] {
        let result = fixture.push(forms(), answer).await;
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(fixture.pushed(), None);
    }
}

#[tokio::test]
async fn stateless_push_approved_before_head_moved_asks_again() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    let moved = fixture.commit("moved");

    let (prompt, state) = fixture.asked_again(answering(&state, "accept", true)).await;
    assert_eq!(prompt, fixture.prompt(&moved));
    assert_eq!(fixture.pushed(), None, "pushed a commit nobody approved");

    let result = fixture.push(forms(), answering(&state, "accept", true)).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(fixture.pushed(), Some(moved));
}

#[tokio::test]
async fn stateless_push_declined_after_head_moved_pushes_nothing() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    fixture.commit("moved");

    let result = fixture.push(forms(), answering(&state, "decline", false)).await;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(fixture.pushed(), None);
}

#[tokio::test]
async fn stateless_push_approved_before_the_remote_was_repointed_asks_again() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    let other = fixture.work.with_file_name("other.git");
    git(&fixture.work, &["init", "--bare", other.to_str().unwrap()]);
    git(&fixture.work, &["remote", "set-url", "origin", other.to_str().unwrap()]);

    let (prompt, _) = fixture.asked_again(answering(&state, "accept", true)).await;
    assert!(prompt.ends_with(&format!("to origin ({})", other.display())), "{prompt}");
    assert_eq!(fixture.pushed(), None);
    assert_eq!(
        main_of(&["--git-dir", other.to_str().unwrap()]),
        None,
        "pushed where nobody approved"
    );
}

#[tokio::test]
async fn stateless_push_approved_before_the_tag_was_remade_asks_again() {
    let fixture = PushFixture::new();
    let tag = |message| {
        git(&fixture.work, &["tag", "--force", "--annotate", "v1", "-m", message]);
        rev_of(&["-C", fixture.work.to_str().unwrap()], "refs/tags/v1").unwrap()
    };
    let arguments = json!({"remotes": ["origin"], "tags": ["v1"]});
    let first = tag("first");
    let (prompt, state) = fixture.asked_again(json!({"arguments": arguments})).await;
    assert!(prompt.starts_with(&format!("push refs/tags/v1 ({})", &first[..7])), "{prompt}");

    let second = tag("second");
    let mut retry = answering(&state, "accept", true);
    retry["arguments"] = arguments;
    let (prompt, _) = fixture.asked_again(retry).await;
    assert!(prompt.starts_with(&format!("push refs/tags/v1 ({})", &second[..7])), "{prompt}");
    assert_eq!(rev_of(&["--git-dir", fixture.bare.to_str().unwrap()], "refs/tags/v1"), None);
}

#[tokio::test]
async fn stateless_push_prompt_shows_the_remote_without_its_credentials() {
    let fixture = PushFixture::new();
    let url = "https://skipper:hunter2@example.invalid/skipper/test.git";
    git(&fixture.work, &["remote", "set-url", "origin", url]);
    let (prompt, _) = fixture.asked().await;
    assert!(prompt.ends_with("to origin (https://example.invalid/skipper/test.git)"), "{prompt}");
}

#[tokio::test]
async fn push_sends_each_remote_the_planned_commit_though_the_branch_moves_between_them() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = PushFixture::new();
    let second = fixture.bare("second.git");
    git(&fixture.work, &["remote", "add", "second", second.to_str().unwrap()]);
    let hook = fixture.work.join(".git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ngit commit --quiet --allow-empty -m moved\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let planned = main_of(&["-C", fixture.work.to_str().unwrap()]);

    let arguments = json!({"remotes": ["origin", "second"]});
    let result = fixture.push(json!({}), json!({"arguments": arguments})).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_ne!(main_of(&["-C", fixture.work.to_str().unwrap()]), planned, "the hook did not run");
    assert_eq!(fixture.pushed(), planned);
    assert_eq!(main_of(&["--git-dir", second.to_str().unwrap()]), planned);
}

#[tokio::test]
async fn stateless_push_approved_before_remote_push_config_changed_keeps_its_destination() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    let approved = main_of(&["-C", fixture.work.to_str().unwrap()]);
    git(&fixture.work, &["config", "remote.origin.push", "+refs/heads/main:refs/heads/other"]);

    let result = fixture.push(forms(), answering(&state, "accept", true)).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(fixture.pushed(), approved);
    assert_eq!(rev_of(&["--git-dir", fixture.bare.to_str().unwrap()], "refs/heads/other"), None);
}

#[tokio::test]
async fn stateless_push_approved_before_follow_tags_was_set_pushes_no_tag() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    git(&fixture.work, &["config", "push.followTags", "true"]);
    git(&fixture.work, &["tag", "--annotate", "v9", "-m", "unapproved"]);

    let result = fixture.push(forms(), answering(&state, "accept", true)).await;
    assert_ne!(result["isError"], true, "{result}");
    assert!(fixture.pushed().is_some());
    assert_eq!(rev_of(&["--git-dir", fixture.bare.to_str().unwrap()], "refs/tags/v9"), None);
}

#[tokio::test]
async fn stateless_push_approved_before_the_branch_became_a_tag_asks_again() {
    let fixture = PushFixture::new();
    git(&fixture.work, &["branch", "topic"]);
    let arguments = json!({"remotes": ["origin"], "refs": ["topic"]});
    let (prompt, state) = fixture.asked_again(json!({"arguments": arguments})).await;
    assert!(prompt.starts_with("push refs/heads/topic ("), "{prompt}");

    git(&fixture.work, &["branch", "--delete", "topic"]);
    git(&fixture.work, &["tag", "topic"]);
    let mut retry = answering(&state, "accept", true);
    retry["arguments"] = arguments;
    let (prompt, _) = fixture.asked_again(retry).await;
    assert!(prompt.starts_with("push refs/tags/topic ("), "{prompt}");
    assert_eq!(rev_of(&["--git-dir", fixture.bare.to_str().unwrap()], "topic"), None);
}

#[tokio::test]
async fn stateless_push_approved_before_a_file_remote_changed_past_a_hash_asks_again() {
    let fixture = PushFixture::new();
    let url = |name| format!("file://{}#{name}", fixture.bare.display());
    git(&fixture.work, &["remote", "set-url", "origin", &url("first")]);
    let (prompt, state) = fixture.asked().await;
    assert!(prompt.ends_with(&format!("to origin ({})", url("first"))), "{prompt}");

    git(&fixture.work, &["remote", "set-url", "origin", &url("second")]);
    let (prompt, _) = fixture.asked_again(answering(&state, "accept", true)).await;
    assert!(prompt.ends_with(&format!("to origin ({})", url("second"))), "{prompt}");
}

#[tokio::test]
async fn push_refuses_a_remote_whose_url_holds_a_line_break() {
    let fixture = PushFixture::new();
    let url = format!("{}\n{}", fixture.bare.display(), fixture.bare("second.git").display());
    git(&fixture.work, &["remote", "set-url", "origin", &url]);

    let result = fixture.push(json!({}), json!({})).await;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(fixture.pushed(), None);
}

#[tokio::test]
async fn push_goes_to_the_upstream_branch_when_push_default_says_so() {
    let fixture = PushFixture::new();
    for (key, value) in [
        ("push.default", "upstream"),
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/trunk"),
    ] {
        git(&fixture.work, &["config", key, value]);
    }

    let result = fixture.push(json!({}), json!({})).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(fixture.pushed(), None);
    assert_eq!(
        rev_of(&["--git-dir", fixture.bare.to_str().unwrap()], "refs/heads/trunk"),
        main_of(&["-C", fixture.work.to_str().unwrap()])
    );
    assert!(
        rev_of(&["-C", fixture.work.to_str().unwrap()], "refs/remotes/origin/trunk").is_some(),
        "the remote-tracking ref was not updated"
    );
}

#[tokio::test]
async fn stateless_push_binds_the_submodule_check_and_refuses_submodules_only() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    git(&fixture.work, &["config", "push.recurseSubmodules", "on-demand"]);
    let (prompt, _) = fixture.asked_again(answering(&state, "accept", true)).await;
    assert!(prompt.ends_with(", checking submodules"), "{prompt}");

    git(&fixture.work, &["config", "push.recurseSubmodules", "only"]);
    let result = fixture.push(json!({}), json!({})).await;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(fixture.pushed(), None);
}

#[tokio::test]
async fn stateless_push_approved_before_the_remote_gained_a_carriage_return_asks_again() {
    let fixture = PushFixture::new();
    let (_, state) = fixture.asked().await;
    let url = format!("{}\r", fixture.bare.display());
    git(&fixture.work, &["remote", "set-url", "origin", &url]);

    let (prompt, _) = fixture.asked_again(answering(&state, "accept", true)).await;
    assert!(prompt.ends_with(&format!("to origin ({url})")), "{prompt:?}");
    assert_eq!(fixture.pushed(), None);
}

#[tokio::test]
async fn push_follows_a_rewrite_that_leaves_fewer_push_urls_than_configured() {
    let fixture = PushFixture::new();
    let rewritten = fixture.bare("rewritten.git");
    let rule = format!("url.{}.pushInsteadOf", rewritten.display());
    git(&fixture.work, &["config", "--add", "remote.origin.url", "alias:repo"]);
    git(&fixture.work, &["config", &rule, "alias:repo"]);

    let (prompt, _) = fixture.asked().await;
    assert!(prompt.ends_with(&format!("to origin ({})", rewritten.display())), "{prompt}");
    let result = fixture.push(json!({}), json!({})).await;
    assert_ne!(result["isError"], true, "{result}");
    assert!(main_of(&["--git-dir", rewritten.to_str().unwrap()]).is_some());
    assert_eq!(fixture.pushed(), None);
}

#[tokio::test]
async fn push_takes_the_spellings_of_a_ref_git_push_takes() {
    let fixture = PushFixture::new();
    let head = main_of(&["-C", fixture.work.to_str().unwrap()]).unwrap();
    let asking = |name: &str| json!({"arguments": {"remotes": ["origin"], "refs": [name]}});

    for name in ["@", "HEAD", "main", "heads/main", "refs/heads/main"] {
        let (prompt, _) = fixture.asked_again(asking(name)).await;
        assert_eq!(prompt, fixture.prompt(&head), "{name}");
    }
    for name in ["@{u}", "main~0", "refs/heads/*", "tag", &head] {
        let result = fixture.push(forms(), asking(name)).await;
        assert_eq!(result["isError"], true, "{name}: {result}");
    }
}

fn removing(mut answer: Value) -> Value {
    answer["name"] = json!("git_worktree");
    answer["arguments"] = json!({"action": "remove", "path": "../topic", "force": true});
    answer
}

#[tokio::test]
async fn forced_worktree_removal_asks_only_when_it_discards_something() {
    let fixture = PushFixture::new();
    let topic = fixture.work.with_file_name("topic");
    let add = || git(&fixture.work, &["worktree", "add", "-B", "topic", "../topic"]);

    add();
    let result = fixture.push(forms(), removing(json!({}))).await;
    assert_eq!(result["structuredContent"]["branch"], "topic", "{result}");
    assert!(!topic.exists(), "a clean worktree goes without asking");

    add();
    std::fs::write(topic.join("work.txt"), "work").unwrap();
    let (prompt, state) = fixture.asked_again(removing(json!({}))).await;
    assert!(prompt.contains("discards work.txt"), "{prompt}");
    let result = fixture.push(forms(), removing(answering(&state, "decline", false))).await;
    assert_eq!(result["isError"], true, "{result}");
    assert!(topic.join("work.txt").exists());

    std::fs::write(topic.join("later.txt"), "later").unwrap();
    let approved = || removing(answering(&state, "accept", true));
    let (prompt, state) = fixture.asked_again(approved()).await;
    assert!(prompt.contains("later.txt"), "an approval covers only what it showed: {prompt}");

    let result = fixture.push(forms(), removing(answering(&state, "accept", true))).await;
    assert_ne!(result["isError"], true, "{result}");
    assert!(!topic.exists());
}
