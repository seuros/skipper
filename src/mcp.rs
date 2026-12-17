pub mod git;
pub mod instructions;
pub mod resources;
pub mod tools;

pub use tools::SkipperServer;

use crate::config::{Config, WritesConfig};
use crate::environment::{Environment as _, SkipperEnvironment};
use crate::provider::Registry;
use crate::remote::ForgeHosts;
use crate::tracing;
use crate::watcher::{GitStatusWatcher, RemoteWatcher, WatcherManager};
use mcp_host::breaker_machines::{Policy, Recovery, Threshold};
use mcp_host::prelude::*;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub struct McpEnvironment {
    env: Arc<SkipperEnvironment>,
    registry: Arc<Registry>,
    writes: WritesConfig,
}

impl Environment for McpEnvironment {
    fn has_git_repo(&self) -> bool {
        self.env.has_git_repo()
    }

    fn git_is_clean(&self) -> bool {
        self.env.git_is_clean()
    }

    fn git_has_staged(&self) -> bool {
        self.env.git_has_staged()
    }

    fn cwd(&self) -> &Path {
        self.env.cwd()
    }

    /// What the visibility predicates ask: `writes`, `forge:<name>` (enabled
    /// and a remote is on it), `provider:<name>` (enabled). Runs per tool on
    /// every listing.
    fn has_custom(&self, key: &str) -> bool {
        if key == "writes" {
            self.writes.enabled
        } else if let Some(name) = key.strip_prefix("forge:") {
            self.registry.is_enabled(name) && self.env.has_forge(name)
        } else {
            key.strip_prefix("provider:").is_some_and(|name| self.registry.is_enabled(name))
        }
    }
}

/// Re-reads the workspace's remotes before every `tools/list` and `tools/call`,
/// so forge tool visibility follows `git remote add` or a switched upstream at
/// once instead of on the next watcher tick. The watcher still notifies.
struct RemoteHydrator(Arc<SkipperEnvironment>);

impl CapabilityHydrator for RemoteHydrator {
    fn hydrate<'a>(
        &'a self,
        _ctx: &'a CapabilityHydrationContext,
    ) -> CapabilityHydrationFuture<'a> {
        self.0.refresh();
        Box::pin(std::future::ready(Ok(())))
    }
}

const BREAKER_POLICY: Policy = match Policy::new(
    match Threshold::new(NonZeroU32::new(3), None, 0) {
        Some(threshold) => threshold,
        None => panic!("breaker: three failures is a valid threshold"),
    },
    Duration::from_secs(60),
    match Recovery::new(Duration::from_secs(30), 0.0, NonZeroU32::MIN, NonZeroU32::MIN) {
        Some(recovery) => recovery,
        None => panic!("breaker: an unjittered 30s cooldown is a valid recovery"),
    },
    None,
) {
    Some(policy) => policy,
    None => panic!("breaker: a minute is a valid failure window"),
};

/// Forge tools fail fast while the forge is down: three upstream failures in a
/// minute open a tool's breaker for 30s. Caller errors (bad ref, no PR for the
/// branch) answer `InvalidArguments` and never count. Calls past the adaptive
/// in-flight limit queue for a slot rather than fail; `RATE_LIMIT` is the
/// tighter bound in practice.
const fn breaker() -> ToolBreakerConfig {
    ToolBreakerConfig {
        policy: BREAKER_POLICY,
        call_timeout_secs: 120.0,
        max_concurrent_calls: 64,
        max_queued_calls: 256,
    }
}

/// Requests per second, and burst, across the server: far above an agent's
/// pace, low enough to stop a runaway loop before it spends the forge's API
/// rate limit.
const RATE_LIMIT: (f64, usize) = (20.0, 40);

pub async fn build_server() -> std::io::Result<(Server, Arc<WatcherManager>)> {
    let config = Config::load();
    let registry = Arc::new(Registry::with_defaults(|forge| config.is_disabled(forge)));
    registry.detect_all().await;

    let mut hosts = ForgeHosts::with_defaults();
    hosts.extend(&config.hosts);

    let cwd = std::env::current_dir()?;
    let env = Arc::new(SkipperEnvironment::with_hosts(&cwd, hosts));
    let has_repo = env.has_git_repo();

    tracing::info!(
        forges = ?env.forges(),
        unmapped_hosts = ?env.unknown_hosts(),
        "resolved forges from git remotes"
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let manager = Arc::new(WatcherManager::new(tx));

    let server = Server::builder("skipper", env!("CARGO_PKG_VERSION"))
        .with_instructions(instructions::BASE)
        .with_instructions_provider(instructions::for_client)
        .with_resource_errors_as_content(instructions::HIDES_RESOURCE_ERRORS)
        .map_err(std::io::Error::other)?
        .with_tools(true)
        .with_resources(false, false)
        .with_resource_templates()
        .with_tasks(true, true)
        .with_circuit_breaker(breaker())
        .with_rate_limit(RATE_LIMIT.0, RATE_LIMIT.1)
        .map_err(std::io::Error::other)?
        .with_capability_hydrator(RemoteHydrator(env.clone()))
        .with_logging()
        .with_environment(McpEnvironment {
            env: env.clone(),
            registry: registry.clone(),
            writes: config.writes,
        })
        .build();

    server
        .register_router(
            tools::router(),
            Arc::new(SkipperServer {
                #[cfg(any(feature = "github", feature = "gitlab"))]
                registry: registry.clone(),
                #[cfg(feature = "tea")]
                cwd: cwd.clone(),
                env: env.clone(),
                writes: config.writes,
                #[cfg(feature = "github")]
                pr_watcher: crate::pr_watch::PrWatcher::new(env.clone()),
            }),
        )
        .map_err(std::io::Error::other)?;
    declare_asks(&server);

    server
        .register_router(git::router(), Arc::new(crate::git::GitServer))
        .map_err(std::io::Error::other)?;

    // A probe that timed out at startup (slow `gh auth status`, flaky network)
    // hides that forge's tools; retry and surface them once it answers.
    if !registry.unreachable().is_empty() {
        let broadcaster = server.broadcaster();
        tokio::spawn(async move {
            registry
                .retry_unreachable(|online| {
                    tracing::info!(providers = ?online, "providers reachable; refreshing tools");
                    broadcaster.broadcast(ListChanged::Tools);
                })
                .await;
        });
    }

    if has_repo {
        manager.add(Arc::new(GitStatusWatcher::new(&cwd)));
    }

    manager.add(Arc::new(RemoteWatcher::new(env)));

    let watcher_server = server.clone();
    tokio::spawn(async move {
        while let Some(n) = rx.recv().await {
            notify_watcher(&watcher_server, &n);
        }
    });

    Ok((server, manager))
}

fn declare_asks(server: &Server) {
    for tool in tools::ASKS_APPROVAL {
        server.tool_registry().set_tool_asks(*tool, asking(true, false, false).optional());
    }
}

/// Watchers have no request origin. Send through each session's gated logger,
/// never the shared notification queue, honoring logging/setLevel as well.
fn notify_watcher(server: &Server, notification: &crate::watcher::Notification) {
    if notification.watcher == RemoteWatcher::NAME {
        server.broadcaster().broadcast(ListChanged::Tools);
    }
    for session in server.active_sessions() {
        server
            .logger_for_session(session.id())
            .child(notification.watcher)
            .info(format!("{}: {}", notification.message, notification.data));
    }
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let (server, manager) = build_server().await?;
    let result = server.run(StdioTransport::new()).await;
    manager.stop();
    result
}

#[cfg(test)]
mod tests;
