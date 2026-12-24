use super::{
    Ctx, Deserialize, JsonSchema, Parameters, SkipperServer, Step, ToolError, drive, mcp_tool,
};
use crate::git::{Discard, Removal, Worktree};

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GitWorktreeAction {
    Add,
    Remove,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(deny_unknown_fields)]
pub struct GitWorktreeParams {
    action: GitWorktreeAction,
    /// Worktree directory, absolute or relative to cwd.
    path: String,
    /// Add: branch to check out, created if missing. Omit to detach.
    #[serde(default)]
    branch: Option<String>,
    /// Add: revision for a new branch or detached HEAD (default: HEAD).
    #[serde(default)]
    start_point: Option<String>,
    /// Remove: discard uncommitted changes.
    #[serde(default)]
    force: bool,
}

impl SkipperServer {
    #[mcp_tool(
        name = "git_worktree",
        description = "Add or remove a worktree. Removal keeps the branch. \
                       List: skipper://worktrees",
        output = "Worktree",
        read_only = false,
        destructive = true,
        open_world = false,
        visible = "ctx.environment.map(|e| e.has_git_repo()).unwrap_or(false)",
        asks(form, optional)
    )]
    async fn git_worktree(
        &self,
        ctx: Ctx<'_>,
        params: Parameters<GitWorktreeParams>,
    ) -> Result<Worktree, ToolError> {
        use crate::environment::Environment as _;

        let GitWorktreeParams { action, path, branch, start_point, force } = params.0;
        let (cwd, ctx, path) = (self.env.cwd(), &ctx, path.as_str());
        match action {
            GitWorktreeAction::Add if force => {
                Err(ToolError::InvalidArguments("force is only valid for remove".into()))
            }
            GitWorktreeAction::Add => {
                let added =
                    crate::git::add_worktree(cwd, path, branch.as_deref(), start_point.as_deref());
                Ok(added.await?)
            }
            GitWorktreeAction::Remove if branch.is_some() || start_point.is_some() => Err(
                ToolError::InvalidArguments("branch and start_point are only valid for add".into()),
            ),
            GitWorktreeAction::Remove => {
                drive(ctx, |shown: Option<Discard>, answers| async move {
                    let discard = match crate::git::remove_worktree(cwd, path).await? {
                        Removal::Done(worktree) => return Ok(Step::Done(worktree)),
                        Removal::Discards(discard) if !force => {
                            return Err(ToolError::InvalidArguments(discard.reason));
                        }
                        Removal::Discards(discard) => discard,
                    };
                    let summary = discard.summary();
                    if let Some(ask) =
                        self.approval(ctx, shown.as_ref(), &answers, discard.clone(), &summary)?
                    {
                        return Ok(ask);
                    }
                    crate::git::force_remove_worktree(cwd, &discard.worktree).await?;
                    Ok(Step::Done(discard.worktree))
                })
                .await
            }
        }
    }
}
