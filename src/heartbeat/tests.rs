use super::*;
use std::sync::Arc;

pub(crate) type Beats = Arc<Mutex<Vec<(u64, u64, String)>>>;

/// A heartbeat that reports nowhere, as for a call without a progress token.
pub(crate) fn quiet() -> Heartbeat {
    Heartbeat::new(None, Duration::ZERO, "")
}

/// A heartbeat and the (elapsed secs, total secs, message) of each beat.
pub(crate) fn recording(total: Duration, waiting_on: &str) -> (Heartbeat, Beats) {
    let beats = Beats::default();
    let seen = Arc::clone(&beats);
    let sink: Sink = Box::new(move |elapsed, total, message| {
        seen.lock().unwrap().push((elapsed.as_secs(), total.as_secs(), message));
    });
    (Heartbeat::with_sink(Some(sink), total, waiting_on), beats)
}

#[test]
fn test_interval_stays_inside_a_minute() {
    assert!(INTERVAL <= Duration::from_mins(1));
}

#[tokio::test(start_paused = true)]
async fn test_beats_at_once_then_every_interval_until_the_work_ends() {
    let (heartbeat, beats) = recording(Duration::from_hours(1), "run 7 (build) running");

    let answer = heartbeat
        .during(async {
            tokio::time::sleep(Duration::from_secs(95)).await;
            42
        })
        .await;

    assert_eq!(answer, 42);
    let beats = beats.lock().unwrap();
    let times: Vec<u64> = beats.iter().map(|beat| beat.0).collect();
    assert_eq!(times, [0, 30, 60, 90]);
    assert!(beats.iter().all(|beat| beat.1 == 3600));
    assert_eq!(beats[2].2, "waiting on run 7 (build) running (60s of up to 3600s)");
}

#[tokio::test(start_paused = true)]
async fn test_a_long_wait_is_never_silent_for_more_than_a_minute() {
    let (heartbeat, beats) = recording(Duration::from_hours(4), "PR #6 checks");

    heartbeat.during(tokio::time::sleep(Duration::from_hours(1))).await;

    let beats = beats.lock().unwrap();
    assert!(beats.len() >= 120, "{} beats in an hour", beats.len());
    assert!(beats.windows(2).all(|pair| {
        let gap = pair[1].0 - pair[0].0;
        (1..=60).contains(&gap)
    }));
}

#[tokio::test(start_paused = true)]
async fn test_heartbeat_names_what_the_wait_moved_on_to() {
    let (heartbeat, beats) = recording(Duration::from_mins(10), "step 1/2 pr_merged: PR #6 open");

    heartbeat
        .during(async {
            tokio::time::sleep(Duration::from_secs(40)).await;
            heartbeat.waiting_on("step 2/2 run_finished: no matching run yet");
            tokio::time::sleep(Duration::from_secs(30)).await;
        })
        .await;

    let beats = beats.lock().unwrap();
    assert!(beats[1].2.starts_with("waiting on step 1/2 pr_merged: PR #6 open (30s"));
    assert!(beats[2].2.starts_with("waiting on step 2/2 run_finished: no matching run yet (60s"));
}

#[tokio::test(start_paused = true)]
async fn test_work_that_does_not_wait_sends_nothing() {
    let (heartbeat, beats) = recording(Duration::from_mins(10), "PR #6");

    heartbeat.during(async {}).await;

    assert!(beats.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_without_a_progress_token_the_work_still_runs() {
    let heartbeat = Heartbeat::new(None, Duration::from_mins(10), "PR #6");

    let answer = heartbeat
        .during(async {
            tokio::time::sleep(Duration::from_mins(5)).await;
            "done"
        })
        .await;

    assert_eq!(answer, "done");
}
