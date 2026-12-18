use super::{
    Ctx, Deserialize, JsonSchema, Parameters, SkipperServer, Step, ToolError, drive, mcp_tool,
};
use crate::git::{PushPlan, SyncOutcome};
use serde::Serialize;

#[derive(Deserialize, JsonSchema)]
pub struct GitPushParams {
    /// Remotes to push to (default: the current remote); `["all"]` for every remote
    #[serde(default)]
    remotes: Vec<String>,
    /// Branches to push (default: the checked-out branch)
    #[serde(default)]
    refs: Vec<String>,
    /// Tags to push
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct GitPushResult {
    /// One entry per remote; a failed remote does not stop the others.
    pub pushed: Vec<SyncOutcome>,
}

impl SkipperServer {
    #[mcp_tool(
        name = "git_push",
        description = "Push branches and tags to remotes. Never forces or deletes. Asks the user to approve unless confirm is off; check ok per remote",
        task_support = "optional",
        output = "GitPushResult",
        destructive = false,
        idempotent = true,
        open_world = true,
        visible = "ctx.environment.map(|e| e.has_git_repo() && e.has_custom(\"writes\")).unwrap_or(false)",
        asks(form, optional)
    )]
    async fn git_push(
        &self,
        ctx: Ctx<'_>,
        params: Parameters<GitPushParams>,
    ) -> Result<GitPushResult, ToolError> {
        use crate::environment::Environment as _;

        let (cwd, ctx, params) = (self.env.cwd(), &ctx, &params.0);
        drive(ctx, |shown: Option<PushPlan>, answers| async move {
            let plan =
                crate::git::plan_push(cwd, &params.remotes, &params.refs, &params.tags).await?;
            let summary = plan.summary();
            if let Some(ask) =
                self.approval(ctx, shown.as_ref(), &answers, plan.clone(), &summary)?
            {
                return Ok(ask);
            }
            let pushed = crate::git::push(cwd, &plan).await?;
            Ok(Step::Done(GitPushResult { pushed }))
        })
        .await
    }
}
