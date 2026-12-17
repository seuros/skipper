//! Progress heartbeats for tools that block for minutes. A client gives up on
//! a call that stays silent too long (Claude Code after 1800s), so a waiting
//! tool reports `notifications/progress` every [`INTERVAL`], saying what it
//! is waiting on.
//!
//! MCP only carries progress for a request that sent `_meta.progressToken`;
//! without one there is nothing to report to and the heartbeat is inert.

use std::sync::Mutex;
use std::time::Duration;

use mcp_host::prelude::Progress;
use tokio::time::{Instant, MissedTickBehavior};

/// Time between heartbeats: well inside the shortest client silence limit.
pub const INTERVAL: Duration = Duration::from_secs(30);

/// Takes (elapsed, total, message) of one heartbeat.
type Sink = Box<dyn Fn(Duration, Duration, String) + Send + Sync>;

pub struct Heartbeat {
    sink: Option<Sink>,
    total: Duration,
    begun: Instant,
    waiting_on: Mutex<String>,
}

impl Heartbeat {
    /// A heartbeat for a wait of up to `total`, first `waiting_on` what the
    /// caller names. `progress` is the call's, absent when the client sent
    /// no progress token.
    pub fn new(
        progress: Option<&Progress>,
        total: Duration,
        waiting_on: impl Into<String>,
    ) -> Self {
        let sink = progress.cloned().map(|progress| -> Sink {
            Box::new(move |elapsed, total, message| {
                // Whole seconds, which grow between beats as progress must.
                progress.report(
                    elapsed.as_secs_f64().floor(),
                    Some(total.as_secs_f64()),
                    Some(message),
                );
            })
        });
        Self::with_sink(sink, total, waiting_on)
    }

    fn with_sink(sink: Option<Sink>, total: Duration, waiting_on: impl Into<String>) -> Self {
        Self { sink, total, begun: Instant::now(), waiting_on: Mutex::new(waiting_on.into()) }
    }

    /// Name what the wait is on now; the next heartbeat says it.
    pub fn waiting_on(&self, what: impl Into<String>) {
        *self.waiting_on.lock().expect("heartbeat lock poisoned") = what.into();
    }

    /// Run `work`, reporting at once if it has to wait and then every
    /// [`INTERVAL`] until it finishes.
    pub async fn during<T>(&self, work: impl Future<Output = T>) -> T {
        let Some(sink) = &self.sink else {
            return work.await;
        };
        let mut work = std::pin::pin!(work);
        let mut beats = tokio::time::interval(INTERVAL);
        beats.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                done = &mut work => return done,
                _ = beats.tick() => {
                    let elapsed = self.begun.elapsed();
                    let what = self.waiting_on.lock().expect("heartbeat lock poisoned").clone();
                    sink(elapsed, self.total, message(&what, elapsed, self.total));
                }
            }
        }
    }
}

fn message(waiting_on: &str, elapsed: Duration, total: Duration) -> String {
    format!("waiting on {waiting_on} ({}s of up to {}s)", elapsed.as_secs(), total.as_secs())
}

#[cfg(test)]
pub(crate) mod tests;
