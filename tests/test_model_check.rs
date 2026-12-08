use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use task_supervisor::{
    CancellationToken, PermanentError, SupervisedTask, SupervisorBuilder, SupervisorHandle,
    TaskResult,
};
use tokio::time::{pause, Instant};

#[derive(Clone, Default)]
struct Tracker {
    active: Arc<AtomicUsize>,
    max_concurrent: Arc<AtomicUsize>,
    total_runs: Arc<AtomicUsize>,
}

struct InstrumentedTask {
    tracker: Tracker,
    mode: usize,
}

impl SupervisedTask for InstrumentedTask {
    async fn run(&mut self, cancel: CancellationToken) -> TaskResult {
        let prev = self.tracker.active.fetch_add(1, Ordering::SeqCst);
        self.tracker
            .max_concurrent
            .fetch_max(prev + 1, Ordering::SeqCst);
        let run_no = self.tracker.total_runs.fetch_add(1, Ordering::SeqCst);

        let res = match (self.mode + run_no) % 6 {
            0 => {
                tokio::select! {
                    () = cancel.cancelled() => Ok(()),
                    () = tokio::time::sleep(Duration::from_millis(25)) => Ok(()),
                }
            }
            1 => {
                tokio::select! {
                    () = cancel.cancelled() => Ok(()),
                    () = tokio::time::sleep(Duration::from_millis(15)) => Err("transient".into()),
                }
            }
            2 => {
                cancel.cancelled().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                Ok(())
            }
            3 => {
                self.tracker.active.fetch_sub(1, Ordering::SeqCst);
                panic!("simulated panic");
            }
            4 => Err(PermanentError::boxed("fatal config")),
            _ => Err("immediate err".into()),
        };

        self.tracker.active.fetch_sub(1, Ordering::SeqCst);
        res
    }
}

async fn run_step(
    handle: &SupervisorHandle,
    name: String,
    op: u64,
    mode: usize,
    trackers: &mut HashMap<String, Tracker>,
    terminal_snapshot: &mut HashMap<String, usize>,
) {
    match op % 8 {
        0 => {
            let tracker = Tracker::default();
            let task = InstrumentedTask {
                tracker: tracker.clone(),
                mode,
            };
            if handle.add_task(&name, task).await.is_ok() {
                trackers.insert(name.clone(), tracker);
                terminal_snapshot.remove(&name);
            }
        }
        1 => {
            if handle.kill_task(&name).await.is_ok() {
                if let Some(t) = trackers.get(&name) {
                    terminal_snapshot.insert(name, t.total_runs.load(Ordering::SeqCst));
                }
            }
        }
        2 => {
            terminal_snapshot.remove(&name);
            let _ = handle.restart_task(&name).await;
        }
        3 => {
            let tracker = Tracker::default();
            let task = InstrumentedTask {
                tracker: tracker.clone(),
                mode,
            };
            if handle.replace_task(&name, task).await.is_ok() {
                trackers.insert(name.clone(), tracker);
                terminal_snapshot.remove(&name);
            }
        }
        4 => {
            if handle.remove_task(&name).await.is_ok() {
                if let Some(t) = trackers.remove(&name) {
                    assert_eq!(t.active.load(Ordering::SeqCst), 0);
                }
                terminal_snapshot.remove(&name);
            }
        }
        5 => {
            if let Ok(status) = handle.task_status(&name).await {
                if status.is_terminal() {
                    if let Some(t) = trackers.get(&name) {
                        let now_runs = t.total_runs.load(Ordering::SeqCst);
                        if let Some(&frozen) = terminal_snapshot.get(&name) {
                            assert_eq!(
                                now_runs, frozen,
                                "Terminal task {name} ({status}) ran again without restart/replace"
                            );
                        } else {
                            terminal_snapshot.insert(name, now_runs);
                        }
                    }
                }
            }
        }
        _ => {
            tokio::time::sleep(Duration::from_millis((op % 70) + 1)).await;
        }
    }
}

#[tokio::test]
async fn randomized_state_machine_upholds_all_invariants() {
    pause();

    let mut seed: u64 = 0xDEAD_BEEF_CAFE_BABEu64;
    let mut next_rand = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for scenario in 0..60 {
        let handle = SupervisorBuilder::new()
            .with_restart_limit(3, Duration::from_millis(400))
            .with_base_restart_delay(Duration::from_millis(20))
            .with_max_restart_delay(Duration::from_millis(80))
            .with_stop_timeout(Duration::from_millis(60))
            .spawn();

        let mut trackers: HashMap<String, Tracker> = HashMap::new();
        let mut terminal_snapshot: HashMap<String, usize> = HashMap::new();

        for _ in 0..45 {
            let idx = next_rand() % 5;
            let name = format!("t_{scenario}_{idx}");
            let op = next_rand();
            let mode = (next_rand() % 6) as usize;
            run_step(
                &handle,
                name,
                op,
                mode,
                &mut trackers,
                &mut terminal_snapshot,
            )
            .await;

            for (tname, t) in &trackers {
                assert!(
                    t.max_concurrent.load(Ordering::SeqCst) <= 1,
                    "Concurrent runs > 1 on {tname}"
                );
            }
        }

        let shutdown_start = Instant::now();
        let outcome = handle.shutdown().await;
        assert!(outcome.is_ok(), "unexpected outcome: {outcome:?}");
        assert!(
            shutdown_start.elapsed() <= Duration::from_millis(70),
            "shutdown exceeded stop_timeout: {:?}",
            shutdown_start.elapsed()
        );
        for (tname, t) in &trackers {
            assert_eq!(
                t.active.load(Ordering::SeqCst),
                0,
                "run survived on {tname}"
            );
            assert!(t.max_concurrent.load(Ordering::SeqCst) <= 1);
        }
    }
}
