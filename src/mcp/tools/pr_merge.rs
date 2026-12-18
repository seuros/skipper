use super::{
    Ctx, Deserialize, JsonSchema, Parameters, SkipperServer, Step, ToolError, cli_error, drive,
    mcp_tool,
};
use crate::provider::github::PrOverview;
use serde::Serialize;

#[derive(Deserialize, JsonSchema)]
pub struct PrMergeParams {
    /// PR number (default: the PR belonging to the current branch)
    pr: Option<u64>,
    /// Repo to read: a remote name or owner/name (default: the current remote)
    repo: Option<String>,
    /// merge | squash | rebase (default: the repo's default for this account)
    method: Option<String>,
    /// Refuse while checks fail or run (default: true)
    require_checks: Option<bool>,
}

#[derive(Serialize, JsonSchema)]
pub struct PrMergeResult {
    pub pr: u64,
    pub method: &'static str,
    /// The merge commit.
    pub sha: String,
}

impl SkipperServer {
    #[mcp_tool(
        name = "pr_merge",
        description = "Merge a GitHub PR at the head sha it was checked at. Refuses drafts, conflicts, and failing or running checks unless require_checks=false. Asks the user to approve unless confirm is off",
        task_support = "optional",
        output = "PrMergeResult",
        destructive = true,
        open_world = true,
        visible = "ctx.environment.map(|e| e.has_git_repo() && e.has_custom(\"forge:github\") && e.has_custom(\"writes\")).unwrap_or(false)",
        asks(form, optional)
    )]
    async fn pr_merge(
        &self,
        ctx: Ctx<'_>,
        params: Parameters<PrMergeParams>,
    ) -> Result<PrMergeResult, ToolError> {
        let (ctx, params) = (&ctx, &params.0);
        drive(ctx, |shown: Option<(String, String)>, answers| async move {
            let (gh, repo, number) = self.locate_pr(params.repo.as_deref(), params.pr).await?;
            let pr = gh.pr_overview(&repo, number).await.map_err(cli_error)?;
            let method = merge_method(&pr, params.method.as_deref())?;

            if params.require_checks.unwrap_or(true) {
                let counts = &pr.checks.counts;
                if counts.fail > 0 || counts.cancelled > 0 || counts.pending > 0 {
                    return Err(ToolError::InvalidArguments(format!(
                        "#{number} checks are {}: {} failed, {} cancelled, {} pending; wait, \
                         fix, or pass require_checks=false",
                        pr.checks.conclusion, counts.fail, counts.cancelled, counts.pending
                    )));
                }
            }

            let summary = format!(
                "{method} #{number} \"{}\" ({} at {:.7} → {}) in {}/{}",
                pr.title,
                pr.head,
                pr.head_sha,
                pr.base,
                repo.host,
                repo.full_name()
            );
            let bound = (summary.clone(), pr.head_sha.clone());
            if let Some(ask) = self.approval(ctx, shown.as_ref(), &answers, bound, &summary)? {
                return Ok(ask);
            }
            let sha = gh.merge_pr(&repo, number, method, &pr.head_sha).await.map_err(cli_error)?;
            Ok(Step::Done(PrMergeResult { pr: number, method, sha }))
        })
        .await
    }
}

/// The method to merge `pr` by, after refusing what GitHub would refuse anyway
/// with a less useful message.
fn merge_method(pr: &PrOverview, requested: Option<&str>) -> Result<&'static str, ToolError> {
    let refuse = |why: String| Err(ToolError::InvalidArguments(format!("#{}: {why}", pr.pr)));
    if pr.state != "open" {
        return refuse(format!("is {}", pr.state));
    }
    if pr.draft {
        return refuse("is a draft".to_string());
    }
    if pr.mergeable == "conflicting" {
        return refuse(format!("conflicts with {}", pr.base));
    }
    let wanted = requested.unwrap_or(&pr.default_method);
    match pr.merge_methods.iter().find(|method| method.eq_ignore_ascii_case(wanted)) {
        Some(method) => Ok(method),
        None => refuse(format!(
            "the repo does not allow {}; allowed: {}",
            wanted.to_ascii_lowercase(),
            pr.merge_methods.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests;
