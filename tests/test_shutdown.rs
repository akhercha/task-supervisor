mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use task_supervisor::{task_fn, SupervisorBuilder, SupervisorError, SupervisorHandleError};
use tokio::time::{pause, Instant};

use common::{sleep_ms, Cooperative, Stubborn};

#[tokio::test]
async fn shutdown_lets_cooperative_tasks_finish() {
    pause();
    let a = Cooperative::default();
    let b = Cooperative::default();
    let handle = SupervisorBuilder::new()
        .with_task("a", a.clone())
        .with_task("b", b.clone())
        .spawn();

    handle.shutdown().await.unwrap();
    assert!(a.stopped.load(Ordering::SeqCst));
    assert!(b.stopped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn shutdown_is_bounded_by_stop_timeout() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_stop_timeout(Duration::from_millis(200))
        .with_task("stubborn", Stubborn)
        .spawn();

    let started = Instant::now();
    handle.shutdown().await.unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(300), "{elapsed:?}");
}

#[tokio::test]
async fn dropping_last_handle_shuts_down_and_waiter_observes_completion() {
    pause();
    let task = Cooperative::default();
    let handle = SupervisorBuilder::new()
        .with_task("t", task.clone())
        .spawn();
    let waiter = handle.waiter();
    let clone = handle.clone();

    drop(handle);
    sleep_ms(10).await;
    assert!(
        !task.stopped.load(Ordering::SeqCst),
        "one handle still alive"
    );
    assert_eq!(waiter.try_outcome(), None);

    drop(clone);
    waiter.wait().await.unwrap();
    assert!(task.stopped.load(Ordering::SeqCst));
    assert_eq!(waiter.try_outcome(), Some(Ok(())));
}

#[tokio::test]
async fn dropping_one_clone_keeps_supervisor_running() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_task("t", Cooperative::default())
        .spawn();

    {
        let _short_lived = handle.clone();
    }
    sleep_ms(10).await;
    assert!(handle.task_status("t").await.is_ok());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn wait_can_be_called_repeatedly_and_concurrently() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_task("t", Cooperative::default())
        .spawn();

    let h = handle.clone();
    tokio::spawn(async move {
        sleep_ms(5).await;
        h.shutdown().await.unwrap();
    });

    let (r1, r2) = tokio::join!(handle.wait(), handle.wait());
    assert!(r1.is_ok() && r2.is_ok());
    assert!(handle.wait().await.is_ok());
}

#[test]
fn wait_reports_runtime_abort_and_spawn_on_works_outside_ambient_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    // Called directly from an OS thread without `runtime.block_on`!
    let handle = SupervisorBuilder::new()
        .with_task("t", Stubborn)
        .spawn_on(runtime.handle());
    let waiter = handle.waiter();
    drop(runtime);

    assert_eq!(handle.try_outcome(), Some(Err(SupervisorError::Aborted)));
    assert_eq!(waiter.try_outcome(), Some(Err(SupervisorError::Aborted)));
    let other = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    assert_eq!(other.block_on(handle.wait()), Err(SupervisorError::Aborted));
}

#[tokio::test]
async fn kill_pending_at_shutdown_on_stubborn_task_resolves_ok() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_stop_timeout(Duration::from_millis(200))
        .with_task("t", Stubborn)
        .spawn();

    let h = handle.clone();
    let kill = tokio::spawn(async move { h.kill_task("t").await });
    sleep_ms(1).await;
    handle.shutdown().await.unwrap();

    assert_eq!(kill.await.unwrap(), Ok(()));
}

#[tokio::test]
async fn kill_pending_at_shutdown_resolves_promptly_without_waiting_for_stubborn_sibling() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_stop_timeout(Duration::from_secs(30))
        .with_task(
            "fast_200ms",
            task_fn(|cancel| async move {
                cancel.cancelled().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(())
            }),
        )
        .with_task("stubborn_30s", Stubborn)
        .spawn();

    sleep_ms(1).await;
    let h = handle.clone();
    let kill = tokio::spawn(async move {
        let start = Instant::now();
        h.kill_task("fast_200ms").await.unwrap();
        start.elapsed()
    });

    sleep_ms(10).await;
    let h_shut = handle.clone();
    let shut = tokio::spawn(async move { h_shut.shutdown().await });

    let kill_elapsed = kill.await.unwrap();
    assert!(
        kill_elapsed < Duration::from_secs(1),
        "fast kill must not block on 30s stubborn sibling, got {kill_elapsed:?}"
    );
    shut.await.unwrap().unwrap();
}

#[tokio::test]
async fn restart_pending_at_shutdown_reports_closed_immediately() {
    pause();
    let handle = SupervisorBuilder::new()
        .with_stop_timeout(Duration::from_secs(10))
        .with_task("t", Stubborn)
        .spawn();

    let h = handle.clone();
    let restart = tokio::spawn(async move {
        let start = Instant::now();
        let res = h.restart_task("t").await;
        (res, start.elapsed())
    });
    sleep_ms(1).await;

    let h_shut = handle.clone();
    let shut = tokio::spawn(async move { h_shut.shutdown().await });

    let (res, elapsed) = restart.await.unwrap();
    assert_eq!(res, Err(SupervisorHandleError::Closed));
    assert!(elapsed < Duration::from_millis(50), "{elapsed:?}");
    shut.await.unwrap().unwrap();
}
