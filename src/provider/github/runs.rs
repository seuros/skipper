//! Actions workflow runs and the account's repositories, over REST.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{GitHubProvider, rest_url};
use crate::error::Result;
use crate::provider::BuildRun;
use crate::workspace::ForgeRepo;

impl GitHubProvider {
    /// The latest `limit` workflow runs of `repo`, on `branch` when given.
    pub async fn runs(
        &self,
        repo: &ForgeRepo,
        branch: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BuildRun>> {
        let url = runs_url(
            repo,
            format_args!("per_page={}{}", limit.clamp(1, super::PAGE), on_branch(branch)),
        );
        let runs = self.workflow_runs(repo, &url).await?;
        Ok(runs.into_iter().map(Into::into).collect())
    }

    /// The 50 newest workflow runs of `repo` (on `branch` or tag when given)
    /// with their creation times, newest first.
    pub async fn dated_runs(
        &self,
        repo: &ForgeRepo,
        branch: Option<&str>,
    ) -> Result<Vec<DatedRun>> {
        let url = runs_url(repo, format_args!("per_page=50{}", on_branch(branch)));
        let runs = self.workflow_runs(repo, &url).await?;
        Ok(runs
            .into_iter()
            .map(|mut run| DatedRun {
                created_at: run.created_at.take(),
                head_sha: run.head_sha.take(),
                run: run.into(),
            })
            .collect())
    }

    /// Every workflow run of commit `sha`.
    pub async fn commit_runs(&self, repo: &ForgeRepo, sha: &str) -> Result<Vec<BuildRun>> {
        let url = runs_url(
            repo,
            format_args!("head_sha={}&per_page={}", urlencoding::encode(sha), super::PAGE),
        );
        let runs = self.workflow_runs(repo, &url).await?;
        Ok(runs.into_iter().map(Into::into).collect())
    }

    async fn workflow_runs(&self, repo: &ForgeRepo, url: &str) -> Result<Vec<WorkflowRun>> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<WorkflowRun>,
        }
        let runs: Runs = self.api_json_at(&repo.host, url).await?;
        Ok(runs.workflow_runs)
    }

    pub async fn run(&self, repo: &ForgeRepo, id: &str) -> Result<BuildRun> {
        let url = rest_url(
            &repo.host,
            format_args!("{}/actions/runs/{}", repo_path(repo), urlencoding::encode(id)),
        );
        let run: WorkflowRun = self.api_json_at(&repo.host, &url).await?;
        Ok(run.into())
    }

    /// Repositories the account owns on `host`, most recently pushed first.
    pub async fn owned_repos(&self, host: &str, limit: usize) -> Result<Vec<OwnedRepo>> {
        #[derive(Deserialize)]
        struct Repo {
            name: String,
            owner: super::User,
            description: Option<String>,
        }
        let url = rest_url(
            host,
            format_args!(
                "user/repos?affiliation=owner&sort=pushed&per_page={}",
                limit.clamp(1, super::PAGE)
            ),
        );
        let repos: Vec<Repo> = self.api_json_at(host, &url).await?;
        Ok(repos
            .into_iter()
            .map(|r| OwnedRepo { name: r.name, owner: r.owner.login, description: r.description })
            .collect())
    }
}

/// `repos/{owner}/{name}`, written straight into the URL being built.
fn runs_url(repo: &ForgeRepo, query: fmt::Arguments<'_>) -> String {
    rest_url(&repo.host, format_args!("{}/actions/runs?{query}", repo_path(repo)))
}

fn on_branch(branch: Option<&str>) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| match branch {
        Some(branch) => write!(f, "&branch={}", urlencoding::encode(branch)),
        None => Ok(()),
    })
}

pub(super) fn repo_path(repo: &ForgeRepo) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| {
        write!(f, "repos/{}/{}", urlencoding::encode(&repo.owner), urlencoding::encode(&repo.name))
    })
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct OwnedRepo {
    pub name: String,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A run, when it was created (RFC 3339) and the commit it ran on.
#[derive(Debug, Clone)]
pub struct DatedRun {
    pub run: BuildRun,
    pub created_at: Option<String>,
    pub head_sha: Option<String>,
}

/// A workflow run as the REST API reports it.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    #[serde(default)]
    pub status: String,
    pub conclusion: Option<String>,
    pub head_branch: Option<String>,
    /// The workflow's name.
    pub name: Option<String>,
    pub display_title: Option<String>,
    pub html_url: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
}

impl From<WorkflowRun> for BuildRun {
    fn from(run: WorkflowRun) -> Self {
        let status = match run.status.as_str() {
            "completed" => match run.conclusion.as_deref() {
                Some("success") => "success",
                Some("failure" | "startup_failure" | "timed_out") => "failure",
                Some("cancelled") => "cancelled",
                Some("skipped") => "skipped",
                _ => "completed",
            },
            "in_progress" => "running",
            "queued" | "requested" | "waiting" | "pending" => "queued",
            _ => "unknown",
        };

        Self {
            id: run.id.to_string(),
            status,
            branch: run.head_branch,
            workflow: run.name,
            title: run.display_title,
            url: run.html_url,
        }
    }
}
