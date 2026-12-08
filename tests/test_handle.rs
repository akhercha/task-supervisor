mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{runs, sleep_ms, Completes, Cooperative, Failing, Stubborn};
use task_supervisor::{
    task_fn, CancellationToken, FailureKind, SupervisedTask, SupervisorBuilder,
    SupervisorHandleError, TaskPolicy, TaskResult, TaskStatus,
};
use tokio::time::{pause, Instant};

fn builder() -> SupervisorBuilder {
    SupervisorBuilder::new()
        .with_restart_limit(5, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(100))
        .with_max_restart_delay(Duration::from_millis(100))
        .with_stop_timeout(Duration::from_millis(200))
}

#[tokio::test]
async fn add_duplicate_name_is_rejected() {
    pause();
    let handle = builder().spawn();
    handle.add_task("t", Cooperative::default()).await.unwrap();

    let err = handle
        .add_task("t", Cooperative::default())
        .await
        .unwrap_err();
    assert!(matches!(err, SupervisorHandleError::TaskAlreadyExists(name) if name == "t"));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_task_is_reported() {
    pause();
    let handle = builder().spawn();

    assert!(matches!(
        handle.restart_task("nope").await.unwrap_err(),
        SupervisorHandleError::TaskNotFound(name) if name == "nope"
    ));
    assert!(matches!(
        handle.kill_task("nope").await.unwrap_err(),
        SupervisorHandleError::TaskNotFound(_)
    ));
    assert!(matches!(
        handle.remove_task("nope").await.unwrap_err(),
        SupervisorHandleError::TaskNotFound(_)
    ));
    assert!(matches!(
        handle
            .replace_task("nope", Cooperative::default())
            .await
            .unwrap_err(),
        SupervisorHandleError::TaskNotFound(_)
    ));
    assert!(matches!(
        handle.task_status("nope").await.unwrap_err(),
        SupervisorHandleError::TaskNotFound(_)
    ));
    assert!(matches!(
        handle.task_info("nope").await.unwrap_err(),
        SupervisorHandleError::TaskNotFound(_)
    ));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn kill_stops_cooperative_task_into_killed_state() {
    pause();
    let handle = builder().spawn();
    let task = Cooperative::default();
    handle.add_task("t", task.clone()).await.unwrap();

    handle.kill_task("t").await.unwrap();
    let status = handle.task_status("t").await.unwrap();
    assert_eq!(status, TaskStatus::Killed);
    assert!(status.is_killed());
    assert!(status.is_terminal());
    assert!(!status.is_active());
    assert!(task.stopped.load(Ordering::SeqCst));

    // Killing an already-killed task is a no-op.
    handle.kill_task("t").await.unwrap();
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn kill_of_stubborn_task_resolves_at_stop_timeout() {
    pause();
    let handle = builder().spawn();
    handle.add_task("t", Stubborn).await.unwrap();

    let observer = handle.clone();
    let status_check = tokio::spawn(async move {
        sleep_ms(100).await;
        observer.task_status("t").await.unwrap()
    });

    let started = Instant::now();
    handle.kill_task("t").await.unwrap();
    let elapsed = started.elapsed();
    assert!((200..210).contains(&elapsed.as_millis()), "{elapsed:?}");
    assert_eq!(status_check.await.unwrap(), TaskStatus::Stopping);

    let info = handle.task_info("t").await.unwrap();
    assert_eq!(info.status, TaskStatus::Killed);
    assert_eq!(info.last_failure, Some(FailureKind::StopTimedOut));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn requests_during_shutdown_drain_fail_immediately() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_stop_timeout(Duration::from_secs(5))
        .with_task("t", Stubborn)
        .spawn();

    let shutting_down = handle.clone();
    let shutdown = tokio::spawn(async move { shutting_down.shutdown().await });
    sleep_ms(1).await;

    assert!(handle.is_closed());
    let started = Instant::now();
    assert!(matches!(
        handle.task_status("t").await,
        Err(SupervisorHandleError::Closed)
    ));
    assert!(started.elapsed() < Duration::from_millis(10));
    assert!(shutdown.await.unwrap().is_ok());
    assert_eq!(handle.try_outcome(), Some(Ok(())));
}

#[tokio::test]
async fn kill_during_backoff_stays_killed() {
    pause();
    let handle = builder().spawn();
    let task = Failing::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(1).await;
    assert_eq!(
        handle.task_status("t").await.unwrap(),
        TaskStatus::Restarting
    );
    handle.kill_task("t").await.unwrap();
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Killed);

    sleep_ms(500).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Killed);
    assert_eq!(runs(&task.runs), 1);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_during_backoff_does_not_double_run() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(5, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_secs(1))
        .with_max_restart_delay(Duration::from_secs(1))
        .with_restart_jitter(0.0)
        .spawn();
    let task = Failing::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(100).await;
    handle.restart_task("t").await.unwrap();
    sleep_ms(1).await;
    assert_eq!(runs(&task.runs), 2);

    sleep_ms(950).await;
    assert_eq!(runs(&task.runs), 2);
    sleep_ms(100).await;
    assert_eq!(runs(&task.runs), 3);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_restart_resets_consecutive_failures() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(1, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(100))
        .spawn();
    let task = Failing::default();
    handle.add_task("t", task.clone()).await.unwrap();

    sleep_ms(500).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    assert_eq!(runs(&task.runs), 2);

    handle.restart_task("t").await.unwrap();
    sleep_ms(500).await;
    let info = handle.task_info("t").await.unwrap();
    assert_eq!(info.status, TaskStatus::Dead);
    assert_eq!(info.total_failures, 4);
    assert_eq!(runs(&task.runs), 4);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_running_task_stops_it_then_starts_a_fresh_run() {
    pause();
    let handle = builder().spawn();
    let task = Cooperative::default();
    handle.add_task("t", task.clone()).await.unwrap();

    handle.restart_task("t").await.unwrap();
    assert_eq!(runs(&task.runs), 2);
    assert!(task.stopped.load(Ordering::SeqCst));
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Running);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn operations_after_shutdown_report_closed() {
    pause();
    let handle = builder().spawn();
    handle.add_task("t", Cooperative::default()).await.unwrap();
    handle.shutdown().await.unwrap();

    assert!(matches!(
        handle.add_task("u", Cooperative::default()).await,
        Err(SupervisorHandleError::Closed)
    ));
    assert!(matches!(
        handle.task_status("t").await,
        Err(SupervisorHandleError::Closed)
    ));
}

#[tokio::test]
async fn completed_task_can_be_restarted_or_killed() {
    pause();
    let handle = builder().spawn();
    let task = Completes {
        after: Duration::from_millis(10),
    };
    handle.add_task("a", task.clone()).await.unwrap();
    handle.add_task("b", task).await.unwrap();
    sleep_ms(50).await;
    assert_eq!(
        handle.task_status("a").await.unwrap(),
        TaskStatus::Completed
    );

    handle.restart_task("a").await.unwrap();
    assert_eq!(handle.task_status("a").await.unwrap(), TaskStatus::Running);
    sleep_ms(50).await;
    assert_eq!(
        handle.task_status("a").await.unwrap(),
        TaskStatus::Completed
    );

    handle.kill_task("b").await.unwrap();
    assert_eq!(handle.task_status("b").await.unwrap(), TaskStatus::Killed);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_then_kill_while_stopping_reports_superseded_to_restart() {
    pause();
    let handle = builder().spawn();
    handle.add_task("t", Stubborn).await.unwrap();

    let h = handle.clone();
    let restart = tokio::spawn(async move { h.restart_task("t").await });
    sleep_ms(1).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Stopping);

    handle.kill_task("t").await.unwrap();

    assert_eq!(
        restart.await.unwrap(),
        Err(SupervisorHandleError::Superseded("t".to_owned()))
    );
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Killed);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn kill_then_restart_while_stopping_reports_superseded_to_kill() {
    pause();
    let handle = builder().spawn();
    handle.add_task("t", Stubborn).await.unwrap();

    let h = handle.clone();
    let kill = tokio::spawn(async move { h.kill_task("t").await });
    sleep_ms(1).await;
    handle.restart_task("t").await.unwrap();

    assert_eq!(
        kill.await.unwrap(),
        Err(SupervisorHandleError::Superseded("t".to_owned()))
    );
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Running);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn replace_and_remove_task_manage_dynamic_slots_and_free_resources() {
    pause();
    let payload = Arc::new([0u8; 64]);
    let p_clone = Arc::clone(&payload);

    let handle = builder().spawn();
    handle
        .add_task(
            String::from("dynamic"),
            task_fn(move |cancel| {
                let _hold = Arc::clone(&p_clone);
                async move {
                    cancel.cancelled().await;
                    Ok(())
                }
            }),
        )
        .await
        .unwrap();
    assert!(Arc::strong_count(&payload) >= 2);

    // Replace task + policy while running
    let counter = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&counter);
    let custom_policy = TaskPolicy::new().with_restart_limit(0, Duration::from_secs(10));
    handle
        .replace_task_with_policy(
            "dynamic",
            task_fn(move |cancel| {
                let c = Arc::clone(&c2);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    cancel.cancelled().await;
                    Ok(())
                }
            }),
            custom_policy,
        )
        .await
        .unwrap();

    // Old task closure & Arc payload were dropped upon replacement!
    assert_eq!(Arc::strong_count(&payload), 1);
    sleep_ms(1).await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);

    // Remove slot completely, then re-add under the same name
    handle.remove_task("dynamic").await.unwrap();
    assert!(matches!(
        handle.task_status("dynamic").await,
        Err(SupervisorHandleError::TaskNotFound(_))
    ));
    handle
        .add_task("dynamic", Cooperative::default())
        .await
        .unwrap();
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn kill_resolves_immediately_when_task_panics_during_stop() {
    struct PanicsOnCancel;
    impl SupervisedTask for PanicsOnCancel {
        async fn run(&mut self, cancel: CancellationToken) -> TaskResult {
            cancel.cancelled().await;
            panic!("cleanup panicked");
        }
    }

    pause();
    let handle = builder().spawn();
    handle.add_task("t", PanicsOnCancel).await.unwrap();

    let started = Instant::now();
    handle.kill_task("t").await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(10));
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Killed);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn kill_resolves_when_task_panics_during_drop() {
    struct PanickingGuard;
    impl Drop for PanickingGuard {
        fn drop(&mut self) {
            panic!("guard panicked during forced future drop");
        }
    }

    struct StubbornWithPanickingDrop;
    impl SupervisedTask for StubbornWithPanickingDrop {
        async fn run(&mut self, _cancel: CancellationToken) -> TaskResult {
            let _guard = PanickingGuard;
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    pause();
    let handle = builder().spawn();
    handle
        .add_task("drop_panic", StubbornWithPanickingDrop)
        .await
        .unwrap();

    let started = Instant::now();
    handle.kill_task("drop_panic").await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(250));
    assert_eq!(
        handle.task_status("drop_panic").await.unwrap(),
        TaskStatus::Killed
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn remove_then_readd_same_name_ignores_stale_backoff_timer() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_base_restart_delay(Duration::from_millis(100))
        .with_max_restart_delay(Duration::from_millis(100))
        .with_restart_jitter(0.0)
        .spawn();

    handle.add_task("worker", Failing::default()).await.unwrap();
    sleep_ms(1).await;
    assert_eq!(
        handle.task_status("worker").await.unwrap(),
        TaskStatus::Restarting
    );

    handle.remove_task("worker").await.unwrap();

    let second = Failing::default();
    handle
        .add_task_with_policy(
            "worker",
            second.clone(),
            TaskPolicy::new()
                .with_base_restart_delay(Duration::from_secs(60))
                .with_restart_jitter(0.0),
        )
        .await
        .unwrap();
    sleep_ms(10).await;
    assert_eq!(runs(&second.runs), 1);

    // At t=150ms the removed slot's 100ms timer fires; it must NOT start `second`!
    sleep_ms(200).await;
    assert_eq!(runs(&second.runs), 1);
    assert_eq!(
        handle.task_status("worker").await.unwrap(),
        TaskStatus::Restarting
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn superseded_restart_does_not_clear_consecutive_failures_and_replace_resets_all_counters() {
    pause();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);

    let handle = SupervisorBuilder::new()
        .with_base_restart_delay(Duration::from_millis(20))
        .with_restart_jitter(0.0)
        .with_stop_timeout(Duration::from_millis(100))
        .with_task(
            "t",
            task_fn(move |_cancel| {
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n == 1 {
                        Err("first run fails".into())
                    } else {
                        std::future::pending::<()>().await;
                        Ok(())
                    }
                }
            }),
        )
        .spawn();

    // Run 1 fails (`consecutive_failures == 1`), Run 2 starts at 20ms and hangs.
    sleep_ms(30).await;
    assert_eq!(handle.task_info("t").await.unwrap().consecutive_failures, 1);

    // Start a restart, then supersede it with `kill_task` before `stop_timeout` expires.
    let h = handle.clone();
    let restart = tokio::spawn(async move { h.restart_task("t").await });
    sleep_ms(5).await;
    handle.kill_task("t").await.unwrap();
    assert!(matches!(
        restart.await.unwrap(),
        Err(SupervisorHandleError::Superseded(_))
    ));
    let killed_info = handle.task_info("t").await.unwrap();
    assert_eq!(killed_info.consecutive_failures, 1);
    assert_eq!(killed_info.total_failures, 2);

    // `replace_task` installs a new task with clean counters.
    handle
        .replace_task("t", Cooperative::default())
        .await
        .unwrap();
    let replaced_info = handle.task_info("t").await.unwrap();
    assert_eq!(replaced_info.consecutive_failures, 0);
    assert_eq!(replaced_info.total_failures, 0);
    assert_eq!(replaced_info.last_failure, None);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn with_task_same_name_replaces_earlier_task_and_preserves_order() {
    pause();
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = |label: &'static str| {
        let order = Arc::clone(&order);
        task_fn(move |_cancel| {
            let order = Arc::clone(&order);
            async move {
                order.lock().unwrap().push(label);
                Ok(())
            }
        })
    };

    let first = Cooperative::default();
    let handle = SupervisorBuilder::new()
        .with_task("t1", first.clone())
        .with_task("t2", record("t2"))
        .with_task("t1", record("t1_v2"))
        .with_task("t3", record("t3"))
        .spawn();

    sleep_ms(10).await;
    assert_eq!(runs(&first.runs), 0);
    assert_eq!(*order.lock().unwrap(), vec!["t1_v2", "t2", "t3"]);
    assert_eq!(handle.task_statuses().await.unwrap().len(), 3);
    handle.shutdown().await.unwrap();
}
