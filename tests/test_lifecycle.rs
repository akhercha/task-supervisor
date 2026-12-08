mod common;

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use task_supervisor::{
    task_fn, CancellationToken, FailureKind, PermanentError, SupervisedTask, SupervisorBuilder,
    SupervisorEvent, TaskPolicy, TaskResult, TaskStatus,
};
use tokio::time::pause;

use common::{runs, sleep_ms, Completes, Cooperative, Failing, Panicking};

fn builder() -> SupervisorBuilder {
    SupervisorBuilder::new()
        .with_restart_limit(3, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(100))
        .with_max_restart_delay(Duration::from_millis(100))
}

#[tokio::test]
async fn task_runs_then_completes() {
    pause();
    let handle = builder().spawn();
    let task = Completes {
        after: Duration::from_millis(50),
    };
    handle.add_task("t", task).await.unwrap();

    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Running);
    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("t").await.unwrap(),
        TaskStatus::Completed
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn failing_task_restarts_with_backoff_then_dies() {
    pause();
    let handle = builder().spawn();
    let task = Failing::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(1).await;
    assert_eq!(
        handle.task_status("t").await.unwrap(),
        TaskStatus::Restarting
    );
    assert_eq!(runs(&task.runs), 1);

    sleep_ms(1000).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert_eq!(runs(&task.runs), 4, "initial run + 3 restarts");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn backoff_doubles_and_is_capped() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(4, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(100))
        .with_max_restart_delay(Duration::from_millis(250))
        .with_restart_jitter(0.0)
        .spawn();
    let task = Failing::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(50).await;
    assert_eq!(runs(&task.runs), 1);
    sleep_ms(100).await;
    assert_eq!(runs(&task.runs), 2);
    sleep_ms(200).await;
    assert_eq!(runs(&task.runs), 3);
    sleep_ms(250).await;
    assert_eq!(runs(&task.runs), 4);
    sleep_ms(250).await;
    assert_eq!(runs(&task.runs), 5);
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn default_config_kills_slow_timeout_task_deterministically() {
    pause();
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&attempts);

    // Pure default SupervisorBuilder::new() (5 restarts, healthy_after = 60s, 1s..30s backoff)
    let handle = SupervisorBuilder::new()
        .with_task(
            "db",
            task_fn(move |_cancel| {
                let a = Arc::clone(&a);
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(11)).await;
                    Err("connection timed out after 11s".into())
                }
            }),
        )
        .spawn();

    sleep_ms(150_000).await;
    assert_eq!(handle.task_status("db").await.unwrap(), TaskStatus::Dead);
    assert_eq!(attempts.load(Ordering::SeqCst), 6, "1 initial + 5 restarts");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn base_restart_delay_above_default_max_raises_max_automatically() {
    pause();
    let task = Failing::default();
    let handle = SupervisorBuilder::new()
        .with_base_restart_delay(Duration::from_secs(60))
        .with_restart_jitter(0.0)
        .with_task("t", task.clone())
        .spawn();

    sleep_ms(59_000).await;
    assert_eq!(
        runs(&task.runs),
        1,
        "must wait full 60s, not clamped to 30s"
    );
    sleep_ms(2_000).await;
    assert_eq!(runs(&task.runs), 2);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn permanent_error_skips_retries_and_marks_task_dead() {
    pause();
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&attempts);

    let handle = SupervisorBuilder::new()
        .with_unlimited_restarts()
        .with_task(
            "auth",
            task_fn(move |_cancel| {
                let a = Arc::clone(&a);
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    Err(PermanentError::new("invalid API key"))?
                }
            }),
        )
        .spawn();

    sleep_ms(100).await;
    let info = handle.task_info("auth").await.unwrap();
    assert_eq!(info.status, TaskStatus::Dead);
    assert_eq!(info.consecutive_failures, 1);
    assert_eq!(info.total_failures, 1);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        info.last_failure,
        Some(FailureKind::Error(Arc::from("invalid API key")))
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn permanent_error_survives_anyhow_conversion_and_context_wrapping() {
    use anyhow::Context;

    fn fail_bare_anyhow() -> anyhow::Result<()> {
        Err(PermanentError::new("bad credentials").into())
    }

    pause();
    let a_runs = Arc::new(AtomicUsize::new(0));
    let b_runs = Arc::new(AtomicUsize::new(0));
    let ar = Arc::clone(&a_runs);
    let br = Arc::clone(&b_runs);

    let handle = SupervisorBuilder::new()
        .with_unlimited_restarts()
        .with_task(
            "bare_anyhow",
            task_fn(move |_cancel| {
                let ar = Arc::clone(&ar);
                async move {
                    ar.fetch_add(1, Ordering::SeqCst);
                    fail_bare_anyhow()?;
                    Ok(())
                }
            }),
        )
        .with_task(
            "context_anyhow",
            task_fn(move |_cancel| {
                let br = Arc::clone(&br);
                async move {
                    br.fetch_add(1, Ordering::SeqCst);
                    fail_bare_anyhow().context("handshake failed")?;
                    Ok(())
                }
            }),
        )
        .spawn();

    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("bare_anyhow").await.unwrap(),
        TaskStatus::Dead
    );
    assert_eq!(
        handle.task_status("context_anyhow").await.unwrap(),
        TaskStatus::Dead
    );
    assert_eq!(a_runs.load(Ordering::SeqCst), 1);
    assert_eq!(b_runs.load(Ordering::SeqCst), 1);
    let msg = handle
        .task_info("context_anyhow")
        .await
        .unwrap()
        .last_failure
        .unwrap()
        .to_string();
    assert_eq!(msg, "handshake failed: bad credentials");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn healthy_after_zero_resets_backoff_and_panicking_listener_is_isolated() {
    pause();
    let runs_counter = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&runs_counter);
    let steady = Cooperative::default();

    let handle = SupervisorBuilder::new()
        .with_restart_limit(1, Duration::ZERO)
        .with_base_restart_delay(Duration::from_millis(20))
        .with_restart_jitter(0.0)
        .with_event_listener(|_ev| panic!("metrics callback bug"))
        .with_task("steady", steady.clone())
        .with_task(
            "flaky",
            task_fn(move |_cancel| {
                let rc = Arc::clone(&rc);
                async move {
                    let n = rc.fetch_add(1, Ordering::SeqCst) + 1;
                    if n <= 4 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Err("transient".into())
                    } else {
                        Ok(())
                    }
                }
            }),
        )
        .spawn();

    sleep_ms(200).await;
    assert_eq!(
        handle.task_status("flaky").await.unwrap(),
        TaskStatus::Completed
    );
    assert_eq!(runs_counter.load(Ordering::SeqCst), 5);
    assert_eq!(
        handle.task_status("steady").await.unwrap(),
        TaskStatus::Running
    );
    handle.shutdown().await.unwrap();
    assert!(steady.stopped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn task_calling_cancel_on_its_own_token_does_not_trigger_supervisor_timeout() {
    pause();
    let finished = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&finished);

    let handle = SupervisorBuilder::new()
        .with_stop_timeout(Duration::from_secs(1))
        .with_task(
            "self_coord",
            task_fn(move |cancel| {
                let f = Arc::clone(&f);
                async move {
                    cancel.cancel();
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    f.store(true, Ordering::SeqCst);
                    Ok(())
                }
            }),
        )
        .spawn();

    sleep_ms(6_000).await;
    assert!(finished.load(Ordering::SeqCst));
    assert_eq!(
        handle.task_status("self_coord").await.unwrap(),
        TaskStatus::Completed
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn synchronous_panic_in_run_constructor_is_caught_without_crashing_supervisor() {
    struct SyncPanicker;
    impl SupervisedTask for SyncPanicker {
        #[allow(clippy::manual_async_fn)]
        fn run(&mut self, _cancel: CancellationToken) -> impl Future<Output = TaskResult> + Send {
            panic!("sync setup panic");
            #[allow(unreachable_code)]
            async {
                Ok(())
            }
        }
    }

    pause();
    let steady = Cooperative::default();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(0, Duration::from_secs(60))
        .with_task("steady", steady.clone())
        .with_task("bad", SyncPanicker)
        .spawn();

    sleep_ms(10).await;
    assert_eq!(handle.task_status("bad").await.unwrap(), TaskStatus::Dead);
    assert_eq!(
        handle.task_status("steady").await.unwrap(),
        TaskStatus::Running
    );
    handle.shutdown().await.unwrap();
    assert!(steady.stopped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn error_chain_preserves_full_anyhow_context_causes_and_emits_events() {
    use anyhow::Context;

    pause();
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev = Arc::clone(&events);

    let handle = SupervisorBuilder::new()
        .with_restart_limit(0, Duration::from_secs(60))
        .with_event_listener(move |event| {
            ev.lock().unwrap().push(event.clone());
        })
        .with_task(
            "db_sync",
            task_fn(|_cancel| async move {
                let io_err = std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "tcp 10.0.0.42:5432 refused",
                );
                Err::<(), _>(io_err)
                    .context("querying users")
                    .context("sync tick failed")?;
                Ok(())
            }),
        )
        .spawn();

    sleep_ms(10).await;
    let info = handle.task_info("db_sync").await.unwrap();
    let Some(FailureKind::Error(msg)) = info.last_failure else {
        panic!("expected FailureKind::Error, got {info:?}");
    };
    assert!(msg.contains("sync tick failed"), "{msg}");
    assert!(msg.contains("querying users"), "{msg}");
    assert!(msg.contains("10.0.0.42:5432"), "{msg}");

    let recorded = events.lock().unwrap().clone();
    assert!(recorded
        .iter()
        .any(|e| matches!(e, SupervisorEvent::TaskStarted { generation: 1, .. })));
    assert!(recorded
        .iter()
        .any(|e| matches!(e, SupervisorEvent::TaskDead { .. })));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn per_task_policy_overrides_supervisor_defaults() {
    pause();
    let fast_runs = Failing::default();
    let unlimited_runs = Failing::default();

    let handle = SupervisorBuilder::new()
        .with_restart_limit(1, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(50))
        .with_task("default_1_retry", fast_runs.clone())
        .with_task_policy(
            "unlimited_task",
            unlimited_runs.clone(),
            TaskPolicy::new()
                .with_unlimited_restarts()
                .with_base_restart_delay(Duration::from_millis(50))
                .with_max_restart_delay(Duration::from_millis(50)),
        )
        .spawn();

    sleep_ms(500).await;
    assert_eq!(
        handle.task_status("default_1_retry").await.unwrap(),
        TaskStatus::Dead
    );
    assert_eq!(runs(&fast_runs.runs), 2);
    assert!(runs(&unlimited_runs.runs) >= 6);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_limit_above_32_is_enforced() {
    pause();
    let task = Failing::default();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(33, Duration::from_secs(3600))
        .with_base_restart_delay(Duration::from_millis(1))
        .with_max_restart_delay(Duration::from_millis(1))
        .with_restart_jitter(0.0)
        .with_task("t", task.clone())
        .spawn();

    sleep_ms(1000).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert_eq!(runs(&task.runs), 34);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn jitter_spreads_restarts_of_tasks_that_failed_together() {
    pause();
    let mut builder = SupervisorBuilder::new()
        .with_base_restart_delay(Duration::from_secs(1))
        .with_max_restart_delay(Duration::from_secs(1))
        .with_restart_jitter(0.5);
    let tasks: Vec<Failing> = (0..40).map(|_| Failing::default()).collect();
    for (i, task) in tasks.iter().enumerate() {
        builder = builder.with_task(format!("t{i}"), task.clone());
    }
    let handle = builder.spawn();

    sleep_ms(750).await;
    let restarted = tasks.iter().filter(|t| runs(&t.runs) == 2).count();
    assert!(restarted > 0);
    assert!(restarted < 40);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn unlimited_restarts_never_die() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_unlimited_restarts()
        .with_base_restart_delay(Duration::from_millis(50))
        .with_max_restart_delay(Duration::from_millis(50))
        .spawn();
    let task = Failing::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(1000).await;
    assert_ne!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert!(runs(&task.runs) > 10);
    handle.shutdown().await.unwrap();
}

#[derive(Clone, Default)]
struct FlakyThenStable {
    runs: Arc<AtomicUsize>,
}

impl SupervisedTask for FlakyThenStable {
    async fn run(&mut self, _cancel: CancellationToken) -> TaskResult {
        let run = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        if run == 3 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err("boom".into())
    }
}

#[tokio::test]
async fn healthy_uptime_resets_consecutive_failures() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(2, Duration::from_millis(500))
        .with_base_restart_delay(Duration::from_millis(10))
        .with_max_restart_delay(Duration::from_millis(10))
        .spawn();
    let task = FlakyThenStable::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(2000).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert_eq!(runs(&task.runs), 5);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn short_uptime_below_healthy_after_accumulates_failures() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(2, Duration::from_secs(5))
        .with_base_restart_delay(Duration::from_millis(10))
        .with_max_restart_delay(Duration::from_millis(10))
        .spawn();
    let task = FlakyThenStable::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(2000).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert_eq!(runs(&task.runs), 3);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn panicking_task_is_restarted() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(1, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(10))
        .spawn();
    let task = Panicking::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(100).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert_eq!(runs(&task.runs), 2);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn huge_restart_delay_keeps_task_in_backoff() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_base_restart_delay(Duration::MAX)
        .with_max_restart_delay(Duration::MAX)
        .with_restart_jitter(1e-17)
        .with_task("t", Failing::default())
        .spawn();

    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("t").await.unwrap(),
        TaskStatus::Restarting
    );
    assert!(handle.shutdown().await.is_ok());
}

#[tokio::test]
async fn tasks_are_supervised_independently() {
    pause();
    let handle = builder()
        .with_task("steady", Cooperative::default())
        .with_task("flaky", Failing::default())
        .spawn();

    sleep_ms(1000).await;
    let statuses = handle.task_statuses().await.unwrap();
    assert_eq!(statuses["steady"], TaskStatus::Running);
    assert_eq!(statuses["flaky"], TaskStatus::Dead);
    assert_eq!(statuses.len(), 2);
    handle.shutdown().await.unwrap();
}

#[test]
#[should_panic(expected = "restart_jitter cannot be NaN")]
fn nan_jitter_panics_on_builder() {
    let _ = SupervisorBuilder::new().with_restart_jitter(f64::NAN);
}

#[test]
#[should_panic(expected = "dead_tasks_threshold cannot be NaN")]
fn nan_threshold_panics_on_builder() {
    let _ = SupervisorBuilder::new().with_dead_tasks_threshold(f64::NAN);
}
