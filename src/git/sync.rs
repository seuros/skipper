//! Network git (fetch, fast-forward pull, push) through the `git` binary:
//! gitoxide cannot push, and credentials (ssh agent, credential helpers) are
//! git's own. Nothing here forces or deletes; prompts are off, so missing
//! credentials fail instead of hanging.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::git::{CurrentRemote, GitError};

const TIMEOUT: Duration = Duration::from_secs(120);

/// One remote's result.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SyncOutcome {
    pub remote: String,
    pub ok: bool,
    /// What git reported.
    pub output: String,
}

/// Fetch `remote` (default: the current remote; `all`: every remote), pruning
/// branches deleted upstream.
pub async fn fetch(cwd: &Path, remote: Option<&str>) -> Result<Vec<SyncOutcome>, GitError> {
    let mut outcomes = Vec::new();
    for remote in remotes(cwd, remote)? {
        outcomes.push(run(cwd, &remote, &["fetch", "--prune", "--", &remote]).await?);
    }
    Ok(outcomes)
}

/// Fast-forward the checked-out branch to its upstream; refuses to merge.
pub async fn pull(cwd: &Path) -> Result<SyncOutcome, GitError> {
    let upstream = crate::git::current_remote(cwd)?
        .filter(|current| current.source == crate::git::RemoteSource::Tracked)
        .ok_or_else(|| {
            GitError::InvalidInput(
                "branch has no upstream; set one with `git branch -u <remote>/<branch>`".into(),
            )
        })?;
    // Without --no-rebase, a configured rebase checks for a clean worktree even with --ff-only.
    run(cwd, &upstream.name, &["pull", "--no-rebase", "--ff-only"]).await
}

/// What a push will send where, settled before anyone is asked to approve it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPlan {
    pub remotes: Vec<String>,
    /// Each remote's push URLs without credentials, in the order of `remotes`.
    pub urls: Vec<Vec<String>>,
    /// The full name of the remote ref each object goes to.
    pub destinations: Vec<String>,
    /// The object each requested ref names, unpeeled, in the same order.
    pub objects: Vec<String>,
    /// Refuse the push while a submodule commit it needs is not on its remote.
    pub checks_submodules: bool,
}

impl PushPlan {
    pub fn summary(&self) -> String {
        let urls: Vec<_> = self.urls.iter().map(|urls| urls.join(" ")).collect();
        format!(
            "push {} to {}{}",
            listed(&self.destinations, &self.objects, 7),
            listed(&self.remotes, &urls, usize::MAX),
            if self.checks_submodules { ", checking submodules" } else { "" }
        )
    }
}

fn listed<'a>(names: &'a [String], details: &'a [String], keep: usize) -> impl fmt::Display + 'a {
    fmt::from_fn(move |f| {
        for (i, (name, detail)) in names.iter().zip(details).enumerate() {
            let separator = if i > 0 { ", " } else { "" };
            write!(f, "{separator}{name} ({})", detail.get(..keep).unwrap_or(detail))?;
        }
        Ok(())
    })
}

/// `refs` (default: the checked-out branch) and `tags` to each remote in
/// `targets` (default: the current remote; `all`: every remote).
pub async fn plan_push(
    cwd: &Path,
    targets: &[String],
    refs: &[String],
    tags: &[String],
) -> Result<PushPlan, GitError> {
    let mut refspecs = refs.iter().map(|r| checked_ref(r)).collect::<Result<Vec<_>, _>>()?;
    if refspecs.is_empty() && tags.is_empty() {
        let branch = crate::git::current_branch(cwd)?
            .ok_or_else(|| GitError::InvalidInput("detached HEAD; pass refs".into()))?;
        refspecs.push(format!("refs/heads/{branch}"));
    }
    for tag in tags {
        refspecs.push(format!("refs/tags/{}", checked_ref(tag)?));
    }

    // One read of the remotes resolves every target.
    let (info, current) = crate::git::remotes_with_current(cwd)?;
    let configured = info.remotes;
    let remotes = match targets {
        [] => resolve(&configured, current, None)?,
        [all] if all == "all" => resolve(&configured, current, Some("all"))?,
        named => {
            let mut resolved = Vec::new();
            for name in named {
                resolved.extend(resolve(&configured, None, Some(name))?);
            }
            resolved
        }
    };

    let ((destinations, objects), checks_submodules) = {
        let repo = crate::git::open_repo(cwd)?;
        let settled: Result<Vec<_>, _> = refspecs.iter().map(|name| settle(&repo, name)).collect();
        (settled?.into_iter().unzip(), checks_submodules(&repo)?)
    };
    let urls = push_urls(cwd, &remotes).await?;

    Ok(PushPlan { remotes, urls, destinations, objects, checks_submodules })
}

/// Whether git is configured to push submodule commits along. The plan does
/// not hold them, so such a push only checks that they are already there.
fn checks_submodules(repo: &gix::Repository) -> Result<bool, GitError> {
    let config = repo.config_snapshot();
    match config.string("push.recurseSubmodules") {
        Some(mode) if mode == "only" => Err(GitError::InvalidInput(
            "push.recurseSubmodules=only pushes submodules and not this repository; \
             skipper pushes this repository only"
                .into(),
        )),
        // Git lets the later of the two keys win; either one is reason enough to check.
        mode => Ok(mode.is_some_and(|mode| mode == "on-demand" || mode == "check")
            || config.boolean("submodule.recurse").unwrap_or(false)),
    }
}

/// Git's `ref_rev_parse_rules`: where a short name is looked for.
const REF_RULES: [(&str, &str); 6] = [
    ("", ""),
    ("refs/", ""),
    ("refs/tags/", ""),
    ("refs/heads/", ""),
    ("refs/remotes/", ""),
    ("refs/remotes/", "/HEAD"),
];

/// The remote ref `git push <remote> <name>` updates and the object it sends
/// there, minus `remote.<name>.push`: a name matching one local ref goes to
/// the ref of that name (to the branch's upstream under
/// `push.default=upstream`), `HEAD` to the checked-out branch.
fn settle(repo: &gix::Repository, name: &str) -> Result<(String, String), GitError> {
    let failed = |e: &dyn fmt::Display| GitError::Operation(e.to_string());
    let find = |full: &str| match repo.try_find_reference(full) {
        Ok(found) => Ok(found.filter(|found| found.name().as_bstr() == full)),
        Err(e) => Err(failed(&e)),
    };

    let (mut exact, mut loose) = (Vec::new(), Vec::new());
    for (rule, (prefix, suffix)) in REF_RULES.iter().enumerate() {
        let full = format!("{prefix}{name}{suffix}");
        if !full.starts_with("refs/") {
            continue;
        }
        if let Some(found) = find(&full)? {
            let named =
                rule < 2 || ["refs/heads/", "refs/tags/"].iter().any(|at| full.starts_with(at));
            if named { exact.push(found) } else { loose.push(found) }
        }
    }
    let matched = match (exact.len(), loose.len()) {
        (1, _) => exact.pop(),
        (0, 1) => loose.pop(),
        (0, 0) => None,
        _ => return Err(GitError::InvalidInput(format!("{name:?} names more than one ref"))),
    };
    let (source, upstream) = match matched {
        Some(source) => (source, true),
        None if name == "HEAD" || name == "@" => {
            let branch = repo.head_name().map_err(|e| failed(&e))?;
            let branch =
                branch.ok_or_else(|| GitError::InvalidInput("detached HEAD; pass refs".into()))?;
            let source = find(&branch.as_bstr().to_string())?;
            (source.ok_or_else(|| GitError::RefNotFound(name.to_owned()))?, false)
        }
        None => return Err(GitError::RefNotFound(format!("{name}: no such branch or tag"))),
    };
    let object = source.try_id().ok_or_else(|| {
        GitError::InvalidInput(format!("{name:?} is a symbolic ref; name the ref it points at"))
    })?;

    let mut destination = source.name().as_bstr().to_string();
    if upstream && let Some(branch) = destination.strip_prefix("refs/heads/") {
        let config = repo.config_snapshot();
        let tracks = config
            .string("push.default")
            .is_some_and(|default| default == "upstream" || default == "tracking");
        let merges = config.plumbing().strings(format!("branch.{branch}.merge").as_str());
        if let Some([merge]) = merges.as_deref()
            && tracks
            && config.string(format!("branch.{branch}.remote").as_str()).is_some()
        {
            destination = merge.to_string();
        }
    }
    Ok((destination, object.to_string()))
}

/// Each remote's push URLs as git will use them, rewritten by `insteadOf`,
/// without credentials. `get-url` separates them by line feed only, so a
/// configured URL holding one is refused rather than read as two; a rewrite
/// cannot add one, since git allows none in the `url.<base>` it puts in.
async fn push_urls(cwd: &Path, remotes: &[String]) -> Result<Vec<Vec<String>>, GitError> {
    let failed = |e: &dyn fmt::Display| GitError::Operation(e.to_string());
    let git = async |args: &[&str]| {
        let output = crate::executor::execute_in("git", args, cwd, &[], TIMEOUT).await;
        match output.map_err(|e| failed(&e))? {
            output if output.success() => Ok(output.stdout),
            output => Err(failed(&output.stderr.trim())),
        }
    };

    let config = git(&["config", "--null", "--list"]).await?;
    let configured = |key: &str| -> Vec<&str> {
        let values = config.split('\0').filter_map(|entry| entry.split_once('\n'));
        values.filter(|(name, _)| *name == key).map(|(_, value)| value).collect()
    };
    let mut urls = Vec::new();
    for remote in remotes {
        let mut raw = configured(&format!("remote.{remote}.pushurl"));
        raw.extend(configured(&format!("remote.{remote}.url")));
        if raw.iter().any(|url| url.contains(['\n', char::REPLACEMENT_CHARACTER])) {
            return Err(GitError::InvalidInput(format!(
                "remote {remote:?} has a URL holding a line break or bytes that are not UTF-8, \
                 which cannot be shown apart"
            )));
        }
        let used = git(&["remote", "get-url", "--push", "--all", "--", remote]).await?;
        let used = used.strip_suffix('\n').unwrap_or(&used);
        urls.push(used.split('\n').map(crate::remote::redact_url).collect());
    }
    Ok(urls)
}

/// Push as planned, one remote after the other; a failed remote does not stop
/// the rest. Objects go by id to full ref names, so every remote gets what
/// the plan holds whatever the refs, `remote.<name>.push`, `push.followTags`
/// or `push.recurseSubmodules` say by then.
pub async fn push(cwd: &Path, plan: &PushPlan) -> Result<Vec<SyncOutcome>, GitError> {
    let refspecs: Vec<_> = plan
        .objects
        .iter()
        .zip(&plan.destinations)
        .map(|(object, destination)| format!("{object}:{destination}"))
        .collect();
    let submodules = if plan.checks_submodules {
        "--recurse-submodules=check"
    } else {
        "--recurse-submodules=no"
    };
    let mut outcomes = Vec::new();
    for remote in &plan.remotes {
        let mut args = vec!["push", "--no-follow-tags", submodules, "--", remote.as_str()];
        args.extend(refspecs.iter().map(String::as_str));
        outcomes.push(run(cwd, remote, &args).await?);
    }
    Ok(outcomes)
}

/// Remote names for `spec`, from one read of the remotes.
fn remotes(cwd: &Path, spec: Option<&str>) -> Result<Vec<String>, GitError> {
    let (info, current) = crate::git::remotes_with_current(cwd)?;
    resolve(&info.remotes, current, spec)
}

/// Remote names among `configured`: `current`, every remote (`all`), or one
/// by name.
fn resolve(
    configured: &BTreeMap<String, String>,
    current: Option<CurrentRemote>,
    spec: Option<&str>,
) -> Result<Vec<String>, GitError> {
    let names = || {
        fmt::from_fn(|f| {
            for (i, name) in configured.keys().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                f.write_str(name)?;
            }
            Ok(())
        })
    };
    match spec {
        None => current.map(|r| vec![r.name]).ok_or_else(|| {
            GitError::InvalidInput(format!("no current remote among {}; name one", names()))
        }),
        Some("all") if !configured.is_empty() => Ok(configured.keys().cloned().collect()),
        Some(name) if configured.contains_key(name) => Ok(vec![name.to_owned()]),
        Some(name) => {
            Err(GitError::InvalidInput(format!("no remote {name:?}; remotes: {}", names())))
        }
    }
}

/// A branch or tag name, refused when it could force (`+x`), delete or
/// retarget (`a:b`), or read as an option (`-x`).
pub(crate) fn checked_ref(name: &str) -> Result<String, GitError> {
    let unsafe_char = |c: char| c == ':' || c.is_whitespace() || c.is_control();
    if name.is_empty() || name.starts_with(['+', '-']) || name.contains(unsafe_char) {
        return Err(GitError::InvalidInput(format!(
            "{name:?} is not a plain branch or tag name; skipper never forces or deletes"
        )));
    }
    Ok(name.to_string())
}

/// Git's words for a network that dropped, not a request that failed:
/// worth another try. A rejected push or a refused login is not.
const TRANSIENT: &[&str] = &[
    "connection reset",
    "connection refused",
    "connection timed out",
    "operation timed out",
    "could not resolve host",
    "temporary failure in name resolution",
    "failed to connect",
    "couldn't connect to server",
    "the remote end hung up unexpectedly",
    "connection closed by remote host",
    "kex_exchange_identification",
    "early eof",
    "rpc failed",
    "ssl_error_syscall",
    "gnutls_handshake",
    "the requested url returned error: 50",
];

pub(crate) fn transient(output: &str) -> bool {
    let output = output.to_lowercase();
    TRANSIENT.iter().any(|marker| output.contains(marker))
}

/// `git args`, tried up to three times (~1s doubling, jittered) while it
/// fails on the network. Fetch, fast-forward pull and push of the same refs
/// are all safe to repeat. A timeout is not retried: its wait is long already.
async fn run(cwd: &Path, remote: &str, args: &[&str]) -> Result<SyncOutcome, GitError> {
    let mut retry = crate::provider::network_backoff(3);
    loop {
        match run_once(cwd, remote, args).await {
            Ok(outcome) if !outcome.ok && transient(&outcome.output) => {
                match retry.failed(crate::provider::draw()) {
                    Ok(delay) => tokio::time::sleep(delay).await,
                    Err(_) => return Ok(outcome),
                }
            }
            result => return result,
        }
    }
}

/// `git args` in `cwd`, failing on missing credentials instead of prompting.
pub(super) async fn git(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<crate::executor::Output, GitError> {
    crate::executor::execute_in("git", args, cwd, &[("GIT_TERMINAL_PROMPT", "0")], timeout)
        .await
        .map_err(|e| GitError::Operation(e.to_string()))
}

async fn run_once(cwd: &Path, remote: &str, args: &[&str]) -> Result<SyncOutcome, GitError> {
    let output = git(cwd, args, TIMEOUT).await?;
    let (stdout, stderr) = (output.stdout.trim(), output.stderr.trim());
    let text = match (stdout.is_empty(), stderr.is_empty()) {
        (_, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    Ok(SyncOutcome { remote: remote.to_owned(), ok: output.success(), output: text })
}

#[cfg(test)]
mod tests;
