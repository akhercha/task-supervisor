mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::pause;

use common::sleep_ms;
use task_supervisor::{
    task_fn, BoxedTask, CancellationToken, Cloned, SupervisedTask, SupervisorBuilder, TaskResult,
    TaskStatus,
};

#[derive(Clone)]
struct PrototypeTask {
    owned_counter: u64,
    shared_counter: Arc<AtomicUsize>,
    runs_seeing_initial_owned_value: Arc<AtomicUsize>,
}

impl SupervisedTask for PrototypeTask {
    async fn run(&mut self, _cancel: CancellationToken) -> TaskResult {
        if self.owned_counter == 42 {
            self.runs_seeing_initial_owned_value
                .fetch_add(1, Ordering::SeqCst);
        }
        self.owned_counter += 1000;
        self.shared_counter.fetch_add(1, Ordering::SeqCst);
        Err("intentional failure".into())
    }
}

#[tokio::test]
async fn mutable_self_persists_owned_state_across_restarts_by_default() {
    pause();
    let shared = Arc::new(AtomicUsize::new(0));
    let saw_initial = Arc::new(AtomicUsize::new(0));
    let task = PrototypeTask {
        owned_counter: 42,
        shared_counter: Arc::clone(&shared),
        runs_seeing_initial_owned_value: Arc::clone(&saw_initial),
    };

    let handle = SupervisorBuilder::new()
        .with_restart_limit(3, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(50))
        .with_task("stateful", task)
        .spawn();

    sleep_ms(1000).await;
    assert_eq!(
        handle.task_status("stateful").await.unwrap(),
        TaskStatus::Dead
    );
    assert_eq!(shared.load(Ordering::SeqCst), 4);
    assert_eq!(saw_initial.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cloned_adapter_resets_owned_fields_on_every_restart() {
    pause();
    let task = PrototypeTask {
        owned_counter: 42,
        shared_counter: Arc::default(),
        runs_seeing_initial_owned_value: Arc::default(),
    };

    let handle = SupervisorBuilder::new()
        .with_restart_limit(3, Duration::from_secs(60))
        .with_base_restart_delay(Duration::from_millis(50))
        .with_task("cloned", Cloned(task.clone()))
        .spawn();

    sleep_ms(1000).await;
    assert_eq!(
        handle.task_status("cloned").await.unwrap(),
        TaskStatus::Dead
    );
    assert_eq!(task.shared_counter.load(Ordering::SeqCst), 4);
    assert_eq!(
        task.runs_seeing_initial_owned_value.load(Ordering::SeqCst),
        4
    );
}

#[tokio::test]
async fn non_clone_single_owner_receiver_is_supervised_across_restarts() {
    struct ReceiverActor {
        rx: mpsc::UnboundedReceiver<u32>,
        sum: Arc<AtomicUsize>,
    }

    impl SupervisedTask for ReceiverActor {
        async fn run(&mut self, cancel: CancellationToken) -> TaskResult {
            while let Some(val) = cancel.run_until_cancelled(self.rx.recv()).await {
                let Some(val) = val else {
                    return Ok(());
                };
                if val == 0 {
                    return Err("poison message".into());
                }
                self.sum.fetch_add(val as usize, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    pause();

    let (tx, rx) = mpsc::unbounded_channel();
    let sum = Arc::new(AtomicUsize::new(0));
    let handle = SupervisorBuilder::new()
        .with_base_restart_delay(Duration::from_millis(20))
        .with_restart_jitter(0.0)
        .with_task(
            "actor",
            ReceiverActor {
                rx,
                sum: Arc::clone(&sum),
            },
        )
        .spawn();

    tx.send(10).unwrap();
    tx.send(0).unwrap(); // fails run 1
    tx.send(32).unwrap(); // processed by run 2 on the same `rx`!
    drop(tx);

    sleep_ms(100).await;
    assert_eq!(
        handle.task_status("actor").await.unwrap(),
        TaskStatus::Completed
    );
    assert_eq!(sum.load(Ordering::SeqCst), 42);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn task_fn_and_boxed_task_work_heterogeneously() {
    pause();
    let counter = Arc::new(AtomicUsize::new(0));
    let c1 = Arc::clone(&counter);

    let tasks: Vec<(&str, BoxedTask)> = vec![
        (
            "closure",
            BoxedTask::new(task_fn(move |_cancel| {
                let c = Arc::clone(&c1);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })),
        ),
        (
            "struct",
            BoxedTask::new(common::Completes {
                after: Duration::from_millis(10),
            }),
        ),
    ];

    let mut builder = SupervisorBuilder::new();
    for (name, task) in tasks {
        builder = builder.with_task(name, task);
    }
    let handle = builder.spawn();
    sleep_ms(30).await;

    assert_eq!(counter.load(Ordering::SeqCst), 1);
    assert_eq!(
        handle.task_status("closure").await.unwrap(),
        TaskStatus::Completed
    );
    assert_eq!(
        handle.task_status("struct").await.unwrap(),
        TaskStatus::Completed
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn anyhow_errors_convert_with_question_mark() {
    fn fallible() -> anyhow::Result<()> {
        anyhow::bail!("anyhow error")
    }

    struct AnyhowTask;

    impl SupervisedTask for AnyhowTask {
        async fn run(&mut self, _cancel: CancellationToken) -> TaskResult {
            fallible()?;
            Ok(())
        }
    }

    pause();
    let handle = SupervisorBuilder::new()
        .with_restart_limit(0, Duration::from_secs(60))
        .with_task("t", AnyhowTask)
        .spawn();

    sleep_ms(10).await;
    assert_eq!(handle.task_status("t").await.unwrap(), TaskStatus::Dead);
    handle.shutdown().await.unwrap();
}
