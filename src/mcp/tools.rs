#[cfg(any(feature = "github", feature = "gitlab"))]
pub mod build_status;
#[cfg(any(feature = "github", feature = "gitlab"))]
pub mod build_watch;
#[cfg(feature = "github")]
pub mod gh_repo_list;
pub mod git_fetch;
pub mod git_pull;
pub mod git_push;
pub mod git_worktree;
#[cfg(feature = "gitlab")]
pub mod glab_project_list;
#[cfg(feature = "github")]
pub mod pr_build_wait;
#[cfg(feature = "github")]
pub mod pr_merge;
#[cfg(feature = "github")]
pub mod pr_watch;
#[cfg(feature = "tea")]
pub mod repo_search;
#[cfg(feature = "github")]
pub mod watch_until;

use mcp_host::prelude::*;
use schemars::JsonSchema;
use serde::Deserialize;
use std::sync::Arc;

#[cfg(any(feature = "github", feature = "gitlab"))]
use crate::provider::Provider;
#[cfg(any(feature = "github", feature = "gitlab"))]
use crate::provider::Registry;

pub struct SkipperServer {
    #[cfg(any(feature = "github", feature = "gitlab"))]
    pub(crate) registry: Arc<Registry>,
    #[cfg(feature = "tea")]
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) env: Arc<crate::environment::SkipperEnvironment>,
    pub(crate) writes: crate::config::WritesConfig,
    #[cfg(feature = "github")]
    pub(crate) pr_watcher: Arc<crate::pr_watch::PrWatcher>,
}

#[cfg(any(feature = "github", feature = "gitlab"))]
fn clamped_secs(value: Option<u64>, default: u64, min: u64, max: u64) -> std::time::Duration {
    std::time::Duration::from_secs(value.unwrap_or(default).clamp(min, max))
}

#[cfg(any(feature = "github", feature = "gitlab"))]
pub(super) const CI_PROVIDERS: &[&str] = &["github", "gitlab"];

#[cfg(any(feature = "github", feature = "gitlab"))]
impl SkipperServer {
    pub(super) fn ci_provider(
        &self,
        explicit: Option<&str>,
    ) -> Result<Arc<dyn Provider>, ToolError> {
        let usable = |name: &&str| self.registry.is_enabled(name) && self.env.has_forge(name);

        if let Some(name) = explicit {
            if !CI_PROVIDERS.contains(&name) {
                return Err(ToolError::InvalidArguments(format!(
                    "provider must be one of: {}",
                    CI_PROVIDERS.join(", ")
                )));
            }
            if !self.registry.is_enabled(name) {
                return Err(ToolError::Execution(format!(
                    "provider {name} is not available (CLI missing or unauthenticated)"
                )));
            }
            if !self.env.has_forge(name) {
                return Err(ToolError::Execution(format!(
                    "no remote of this workspace points at {name}"
                )));
            }
            self.registry
                .get_arc(name)
                .ok_or_else(|| ToolError::Internal(format!("provider {name} not registered")))
        } else {
            let mut enabled = CI_PROVIDERS.iter().copied().filter(usable);
            match (enabled.next(), enabled.next()) {
                (Some(name), None) => self.ci_provider(Some(name)),
                (None, _) => Err(ToolError::Execution(
                    "no CI-capable forge for this workspace (need a GitHub or GitLab \
                     remote with gh or glab authenticated)"
                        .to_string(),
                )),
                (Some(_), Some(_)) => Err(ToolError::InvalidArguments(format!(
                    "this workspace has remotes on several CI forges ({}), pass `provider`",
                    CI_PROVIDERS.iter().copied().filter(usable).collect::<Vec<_>>().join(", ")
                ))),
            }
        }
    }
}

#[cfg(feature = "github")]
impl SkipperServer {
    /// Refuse while GitHub is not usable here (gh missing or logged out).
    pub(super) fn require_github(&self) -> Result<(), ToolError> {
        if self.registry.is_enabled("github") {
            return Ok(());
        }
        Err(ToolError::Execution(
            "GitHub is not available (gh missing or not logged in)".to_string(),
        ))
    }

    /// The repo and PR a GitHub PR tool works on: `repo` and `pr` when
    /// given, else this branch's PR on the current remote.
    pub(super) async fn locate_pr(
        &self,
        repo: Option<&str>,
        pr: Option<u64>,
    ) -> Result<
        (crate::provider::github::GitHubProvider, crate::workspace::ForgeRepo, u64),
        ToolError,
    > {
        let gh = crate::provider::github::GitHubProvider::new();
        let (repo, number) = gh.locate_pr(&self.env, repo, pr).await.map_err(cli_error)?;
        Ok((gh, repo, number))
    }
}

impl SkipperServer {
    /// Ask the connected client to approve the write where elicitation is
    /// available. Headless clients have already selected unattended execution;
    /// requiring an impossible prompt here would make authorized writes fail.
    /// An approval holds only for the `bound` it was `shown`: a checkpoint is
    /// replayable, and what the arguments resolve to may have moved since.
    pub(super) fn approval<C: PartialEq, T>(
        &self,
        ctx: &Ctx<'_>,
        shown: Option<&C>,
        answers: &Answers,
        bound: C,
        summary: &str,
    ) -> Result<Option<Step<C, T>>, ToolError> {
        use mcp_host::protocol::elicitation::ElicitationSchema;
        use mcp_host::protocol::types::ElicitationAction;

        if !self.writes.confirm || (shown.is_none() && !ctx.supports_elicitation()) {
            return Ok(None);
        }
        let reason = match answers.elicitation("approve") {
            Some(answer) if answer.action == ElicitationAction::Cancel => "approval canceled",
            Some(answer)
                if answer.action != ElicitationAction::Accept
                    || answer.content.as_ref().is_none_or(|content| content["approve"] != true) =>
            {
                "approval declined by the client"
            }
            Some(_) if shown == Some(&bound) => return Ok(None),
            _ => {
                let schema = ElicitationSchema::confirm_with_field("approve");
                return Ok(Some(Step::ask(bound, "approve", form(summary, &schema))));
            }
        };
        Err(ToolError::InvalidArguments(format!("{reason}: {summary}")))
    }
}

#[cfg(any(feature = "github", feature = "gitlab", feature = "tea"))]
/// A forge failure as a tool error. A request skipper cannot serve (no PR for
/// the branch, no matching remote) is the caller's to fix: `InvalidArguments`,
/// which does not trip the tool's circuit breaker.
pub(super) fn cli_error(e: crate::error::CliError) -> ToolError {
    match e {
        crate::error::CliError::NoTarget(message) => ToolError::InvalidArguments(message),
        e => ToolError::Execution(e.to_string()),
    }
}

#[must_use]
pub fn router() -> McpRouter<SkipperServer> {
    McpRouter::new(tool_router(), McpPromptRouter::new(), resource_router(), template_router())
}

fn tool_router() -> McpToolRouter<SkipperServer> {
    #[allow(unused_mut)]
    let mut tools = McpToolRouter::new()
        .with_tool(
            SkipperServer::git_fetch_tool_info(),
            SkipperServer::git_fetch_handler,
            Some(SkipperServer::git_fetch_visibility),
        )
        .with_tool(
            SkipperServer::git_pull_tool_info(),
            SkipperServer::git_pull_handler,
            Some(SkipperServer::git_pull_visibility),
        )
        .with_tool_at(
            SkipperServer::git_push_tool_info(),
            SkipperServer::git_push_handler,
            Some(SkipperServer::git_push_visibility),
            "git_push",
            Some(SkipperServer::git_push_tool_asks()),
        )
        .with_tool_at(
            SkipperServer::git_worktree_tool_info(),
            SkipperServer::git_worktree_handler,
            Some(SkipperServer::git_worktree_visibility),
            "git_worktree",
            Some(SkipperServer::git_worktree_tool_asks()),
        );

    #[cfg(feature = "github")]
    {
        tools = tools
            .with_tool(
                SkipperServer::gh_repo_list_tool_info(),
                SkipperServer::gh_repo_list_handler,
                Some(SkipperServer::gh_repo_list_visibility),
            )
            .with_tool(
                SkipperServer::pr_build_wait_tool_info(),
                SkipperServer::pr_build_wait_handler,
                Some(SkipperServer::pr_build_wait_visibility),
            )
            .with_tool(
                SkipperServer::pr_watch_tool_info(),
                SkipperServer::pr_watch_handler,
                Some(SkipperServer::pr_watch_visibility),
            )
            .with_tool(
                SkipperServer::watch_until_tool_info(),
                SkipperServer::watch_until_handler,
                Some(SkipperServer::watch_until_visibility),
            )
            .with_tool_at(
                SkipperServer::pr_merge_tool_info(),
                SkipperServer::pr_merge_handler,
                Some(SkipperServer::pr_merge_visibility),
                "pr_merge",
                Some(SkipperServer::pr_merge_tool_asks()),
            );
    }

    #[cfg(feature = "gitlab")]
    {
        tools = tools.with_tool(
            SkipperServer::glab_project_list_tool_info(),
            SkipperServer::glab_project_list_handler,
            Some(SkipperServer::glab_project_list_visibility),
        );
    }

    #[cfg(feature = "tea")]
    {
        tools = tools.with_tool(
            SkipperServer::repo_search_tool_info(),
            SkipperServer::repo_search_handler,
            Some(SkipperServer::repo_search_visibility),
        );
    }

    #[cfg(any(feature = "github", feature = "gitlab"))]
    {
        tools = tools
            .with_tool(
                SkipperServer::build_status_tool_info(),
                SkipperServer::build_status_handler,
                Some(SkipperServer::build_status_visibility),
            )
            .with_tool(
                SkipperServer::build_watch_tool_info(),
                SkipperServer::build_watch_handler,
                Some(SkipperServer::build_watch_visibility),
            );
    }

    tools
}

fn resource_router() -> McpResourceRouter<SkipperServer> {
    #[allow(unused_mut)]
    let mut resources = McpResourceRouter::new()
        .with_resource(
            SkipperServer::workspace_resource_info(),
            SkipperServer::workspace_handler,
            None,
        )
        .with_resource(
            SkipperServer::worktrees_resource_info(),
            SkipperServer::worktrees_handler,
            Some(SkipperServer::worktrees_visibility),
        );

    #[cfg(feature = "github")]
    {
        resources = resources.with_resource(
            SkipperServer::watch_resource_info(),
            SkipperServer::watch_handler,
            Some(SkipperServer::watch_visibility),
        );
    }

    #[cfg(feature = "tea")]
    {
        resources = resources.with_resource(
            SkipperServer::repo_resource_info(),
            SkipperServer::repo_handler,
            Some(SkipperServer::repo_visibility),
        );
    }

    resources
}

fn template_router() -> McpResourceTemplateRouter<SkipperServer> {
    #[allow(unused_mut)]
    let mut templates = McpResourceTemplateRouter::new();

    #[cfg(feature = "github")]
    {
        templates = templates
            .with_template(SkipperServer::pr_template_info(), SkipperServer::pr_handler, None)
            .with_template(
                SkipperServer::pr_files_template_info(),
                SkipperServer::pr_files_handler,
                None,
            )
            .with_template(
                SkipperServer::pr_checks_template_info(),
                SkipperServer::pr_checks_handler,
                None,
            )
            .with_template(
                SkipperServer::pr_comments_template_info(),
                SkipperServer::pr_comments_handler,
                None,
            )
            .with_template(
                SkipperServer::pr_comments_kind_template_info(),
                SkipperServer::pr_comments_kind_handler,
                None,
            )
            .with_template(
                SkipperServer::watch_comments_template_info(),
                SkipperServer::watch_comments_handler,
                Some(SkipperServer::watch_comments_visibility),
            )
            .with_template(
                SkipperServer::pr_list_template_info(),
                SkipperServer::pr_list_handler,
                None,
            );
    }

    #[cfg(any(feature = "github", feature = "tea"))]
    {
        templates = templates
            .with_template(
                SkipperServer::issues_template_info(),
                SkipperServer::issues_handler,
                Some(SkipperServer::issues_visibility),
            )
            .with_template(
                SkipperServer::issue_template_info(),
                SkipperServer::issue_handler,
                Some(SkipperServer::issue_visibility),
            );
    }

    templates
}

#[cfg(all(test, feature = "github"))]
mod tests;
