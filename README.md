# task-supervisor

[![Crates.io](https://img.shields.io/crates/v/task-supervisor.svg)](https://crates.io/crates/task-supervisor)
[![Docs.rs](https://docs.rs/task-supervisor/badge.svg)](https://crates.io/crates/task-supervisor)

Keeps long-lived Tokio tasks alive. Restarts them with exponential backoff when they fail or panic, stops them cleanly, and lets you add, replace, restart, kill, remove, or inspect them at runtime.

```bash
cargo add task-supervisor
```

## Example

```rust,no_run
use std::time::Duration;
use tokio::sync::mpsc;
use task_supervisor::{task_fn, CancellationToken, SupervisedTask, SupervisorBuilder, TaskResult};

struct Consumer {
    rx: mpsc::Receiver<String>,
}

impl SupervisedTask for Consumer {
    async fn run(&mut self, cancel: CancellationToken) -> TaskResult {
        while let Some(msg) = cancel.run_until_cancelled(self.rx.recv()).await {
            let Some(msg) = msg else { return Ok(()) };
            println!("got {msg}");
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() {
    let (_tx, rx) = mpsc::channel(64);

    let handle = SupervisorBuilder::new()
        .with_task("consumer", Consumer { rx })
        .with_task("heartbeat", task_fn(|cancel| async move {
            cancel.run_until_cancelled(async {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }).await;
            Ok(())
        }))
        .spawn();

    tokio::signal::ctrl_c().await.unwrap();
    handle.shutdown().await.unwrap();
}
```

[`examples/simple.rs`](https://github.com/akhercha/task-supervisor/blob/main/examples/simple.rs) shows restarts, runtime control, and `tracing` output.

## How it works

```text
            add_task / with_task
                     │
                     ▼
   ┌────────────► Running ──── Ok(()) ─────────────► Completed
   │                 │
   │            PermanentError ────────────────────► Dead
   │                 │
   │            Err / panic
   │                 │
   │                 ▼
   │            Restarting ── limit reached ───────► Dead
   │                 │
   └─── backoff ─────┘

   kill_task: Stopping ──► Killed
   restart_task / replace_task: Stopping ──► Running
   remove_task: Stopping ──► (slot removed)
```

* `SupervisedTask::run(&mut self, cancel)` reuses the same task instance across restarts, so tasks can own single-consumer handles (`mpsc::Receiver`, `TcpListener`). Wrap a task in `Cloned(task)` to reset owned fields from a fresh clone on every run, or use `task_fn` for closures and `BoxedTask` for heterogeneous collections.
* A failed run restarts after `base_restart_delay * 2^n` (capped at `max_restart_delay`, minus random jitter up to `restart_jitter`), where `n` is the consecutive failure count. A run that stays alive for at least `healthy_after` resets `n` to `0`. Exceeding `max_restarts` or returning `PermanentError` marks the task `Dead`.
* The supervisor catches panics in `run` (including setup and future destructors) and treats them as task failures.
* Stopping a task cancels its `CancellationToken`. The run has `stop_timeout` to return before its future is dropped.

## Handling cancellation

Pick the level that fits the task:

* **Ignore the token** (`run(&mut self, _cancel: CancellationToken)`): kill, restart, and shutdown wait `stop_timeout` (5s by default) before dropping the run.
* **`cancel.run_until_cancelled(work).await`** stops at the next `.await` when no cleanup is needed.
* **`tokio::select!` on `cancel.cancelled()`** lets the task flush or close resources before returning.

## Configuration

`SupervisorBuilder` configures the default `TaskPolicy` and supervisor-wide options. Pass a `TaskPolicy` to `with_task_policy`, `add_task_with_policy`, or `replace_task_with_policy` to override retry and timeout settings per task.

| Method | Default | Meaning |
| --- | --- | --- |
| `with_restart_limit(n, healthy_after)` | 5, 60s | Max consecutive restarts (6th failure marks `Dead`). Surviving `healthy_after` resets the counter; `0` disables restarts; `Duration::MAX` never resets. |
| `with_unlimited_restarts()` | off | Never stop restarting a failing task. |
| `with_healthy_after(d)` | 60s | Continuous uptime required to reset consecutive failures and backoff. |
| `with_base_restart_delay(d)` | 1s | Delay before the first restart; doubles on each consecutive failure. Raises `max_restart_delay` if smaller. |
| `with_max_restart_delay(d)` | 30s | Cap on the restart delay. Lowers `base_restart_delay` if larger. |
| `with_restart_jitter(f)` | 0.1 | Shortens each delay by up to `f` (`0.0..=1.0`) at random. `0.0` disables. |
| `with_stop_timeout(d)` | 5s | Grace period after cancellation before dropping the run future. |
| `with_dead_tasks_threshold(f)` | off | Shut down once `dead / total >= f` and `dead >= 1`. `Killed` tasks do not count. |
| `with_event_listener(fn)` | off | Synchronous callback invoked on every `SupervisorEvent`. |

Use `spawn()` on an active Tokio runtime, or `spawn_on(&runtime_handle)` from outside one.

## Runtime control

`SupervisorHandle` is cheap to clone. Dropping the last `SupervisorHandle` triggers graceful shutdown; call `handle.waiter()` beforehand to await completion without keeping the supervisor alive. Commands resolve once their effect is visible, and if two conflicting commands overlap on a `Stopping` task, the earlier caller receives `Err(Superseded)`.

| Method | Errors |
| --- | --- |
| `add_task(name, task).await` | `TaskAlreadyExists`, `Closed` |
| `add_task_with_policy(name, task, policy).await` | `TaskAlreadyExists`, `Closed` |
| `replace_task(name, task).await` | `TaskNotFound`, `Superseded`, `Closed` |
| `replace_task_with_policy(name, task, policy).await` | `TaskNotFound`, `Superseded`, `Closed` |
| `restart_task(name).await` | `TaskNotFound`, `Superseded`, `Closed` |
| `kill_task(name).await` | `TaskNotFound`, `Superseded`, `Closed` |
| `remove_task(name).await` | `TaskNotFound`, `Superseded`, `Closed` |
| `task_status(name).await` / `task_info(name).await` | `TaskNotFound`, `Closed` |
| `task_statuses().await` / `task_infos().await` | `Closed` |
| `shutdown().await` / `wait().await` | `TooManyDeadTasks`, `Panicked`, `Aborted` |
| `is_closed()` / `try_outcome()` / `waiter()` | synchronous, infallible |

## Errors and observability

* `TaskError` is `Box<dyn Error + Send + Sync>`, so `?` works on any standard error and `anyhow::Error`. The supervisor formats the full `.source()` cause chain into logs and `TaskInfo::last_failure`.
* Return `Err(PermanentError::new(err).into())` (or `Err(PermanentError::boxed(err))`) to fail straight into `TaskStatus::Dead` without retries, even when wrapped in `anyhow::Context`.
* `task_info` and `task_infos` return `TaskInfo` (`status`, `generation`, `consecutive_failures`, `total_failures`, `last_failure`).
* The supervisor logs lifecycle transitions through `tracing` (`info` for start, stop, completion, and control requests; `warn` for scheduled restarts and stop errors; `error` for dead tasks and threshold shutdowns) and polls every run inside a `supervised_task{task, generation}` span.

Breaking changes are listed in the [changelog](https://github.com/akhercha/task-supervisor/blob/main/CHANGELOG.md).

## License

[MIT](./LICENSE)
