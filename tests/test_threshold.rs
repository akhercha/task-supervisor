mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use task_supervisor::{task_fn, PermanentError, SupervisorBuilder, SupervisorError, TaskStatus};
use tokio::time::pause;

use common::{sleep_ms, Cooperative, Failing};

fn builder() -> SupervisorBuilder {
    SupervisorBuilder::new()
        .with_restart_limit(0, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(10))
}

#[tokio::test]
async fn supervisor_shuts_down_when_threshold_reached() {
    pause();
    let steady = Cooperative::default();
    let handle = builder()
        .with_dead_tasks_threshold(0.5)
        .with_task("steady", steady.clone())
        .with_task("flaky", Failing::default())
        .spawn();

    let err = handle.wait().await.unwrap_err();
    assert!(
        matches!(
            err,
            SupervisorError::TooManyDeadTasks {
                dead: 1,
                total: 2,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(
        err.to_string(),
        "too many dead tasks: 1/2 (50%) >= threshold 50%"
    );
    assert!(steady.stopped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn supervisor_keeps_running_below_threshold() {
    pause();
    let handle = builder()
        .with_dead_tasks_threshold(0.6)
        .with_task("steady", Cooperative::default())
        .with_task("flaky", Failing::default())
        .spawn();

    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("steady").await.unwrap(),
        TaskStatus::Running
    );
    assert_eq!(handle.task_status("flaky").await.unwrap(), TaskStatus::Dead);
    assert!(handle.shutdown().await.is_ok());
}

#[tokio::test]
async fn intentional_kills_do_not_trigger_dead_tasks_threshold() {
    pause();
    let handle = builder()
        .with_dead_tasks_threshold(0.5)
        .with_task("a", Cooperative::default())
        .with_task("b", Cooperative::default())
        .spawn();

    handle.kill_task("a").await.unwrap();
    handle.kill_task("b").await.unwrap();
    sleep_ms(50).await;

    assert!(!handle.is_closed());
    assert_eq!(handle.task_status("a").await.unwrap(), TaskStatus::Killed);
    assert_eq!(handle.task_status("b").await.unwrap(), TaskStatus::Killed);
    assert!(handle.shutdown().await.is_ok());
}

#[tokio::test]
async fn removing_healthy_task_rechecks_dead_tasks_threshold() {
    pause();
    let handle = builder()
        .with_dead_tasks_threshold(0.5)
        .with_task("s1", Cooperative::default())
        .with_task("s2", Cooperative::default())
        .with_task("flaky", Failing::default())
        .spawn();

    sleep_ms(20).await;
    // 1/3 dead (33% < 50%): still running.
    assert_eq!(handle.task_status("flaky").await.unwrap(), TaskStatus::Dead);
    assert!(!handle.is_closed());

    // Removing `s2` raises ratio to 1/2 = 50% >= 50%.
    handle.remove_task("s2").await.unwrap();
    assert!(matches!(
        handle.wait().await,
        Err(SupervisorError::TooManyDeadTasks {
            dead: 1,
            total: 2,
            ..
        })
    ));
}

#[tokio::test]
async fn threshold_zero_waits_for_a_crash_death() {
    pause();
    let handle = builder()
        .with_dead_tasks_threshold(0.0)
        .with_task("steady", Cooperative::default())
        .spawn();

    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("steady").await.unwrap(),
        TaskStatus::Running
    );

    handle
        .add_task(
            "fatal",
            task_fn(|_cancel| async move { Err(PermanentError::boxed("boom")) }),
        )
        .await
        .unwrap();

    assert!(matches!(
        handle.wait().await,
        Err(SupervisorError::TooManyDeadTasks {
            dead: 1,
            total: 2,
            ..
        })
    ));
}

#[tokio::test]
async fn threshold_zero_ignores_restarts_and_kills() {
    pause();
    let handle = builder()
        .with_dead_tasks_threshold(0.0)
        .with_task("steady", Cooperative::default())
        .with_task("victim", Cooperative::default())
        .spawn();

    handle.restart_task("steady").await.unwrap();
    handle.kill_task("victim").await.unwrap();
    handle.remove_task("victim").await.unwrap();
    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("steady").await.unwrap(),
        TaskStatus::Running
    );
    assert!(handle.shutdown().await.is_ok());
}
