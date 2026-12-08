# Changelog

## 0.6.0

### Fixed

* The supervisor now catches panics in future destructors (for instance when `stop_timeout` drops a hung task) and synchronous panics before `SupervisedTask::run` returns its future, instead of wedging `kill_task` or crashing.
* Consecutive failures now reset only after a run stays alive continuously for `healthy_after`. Backoff sleep no longer ages out earlier failures, so slow connection timeouts reach `TaskStatus::Dead` deterministically under default settings.
* Calling `cancel.cancel()` inside a task no longer triggers the supervisor's `stop_timeout` or causes a spurious restart.
* Passing `NaN` to `with_restart_jitter` or `with_dead_tasks_threshold` panics immediately on builder setup instead of crashing the supervisor at runtime, and `Duration::MAX` delays with jitter no longer overflow `Duration`.
* Setting `with_base_restart_delay` above `max_restart_delay` raises `max_restart_delay` (and vice versa) instead of clamping the first backoff to 30s.
* `stop_all` resolves pending `kill_task` and `remove_task` callers as each task exits instead of waiting for slower sibling tasks, and fails pending `restart_task` callers with `Closed` as soon as shutdown starts.
* Overlapping conflicting commands (`kill_task`, `restart_task`, `replace_task`, `remove_task`) on a `Stopping` task return `Err(SupervisorHandleError::Superseded)` to the overridden caller instead of `Ok(())`.
* Removing a task and adding a new one under the same name uses a monotonic slot identifier so stale backoff timers from the removed task never start the new task early.
* The supervisor formats full `Error::source` cause chains (including `anyhow::Context`) in `tracing` logs and `TaskInfo::last_failure`.
* `"started"` and `"stopped"` logs now emit at `info` level as documented, and every run executes inside a `supervised_task{task, generation}` span.
* Builder tasks start in registration order, stale backoff timers compact automatically, zero-delay restarts bypass the 1ms timer wheel, and outcome delivery no longer spawns a separate watcher task.

### Added

* `task_fn` closure adapter, `Cloned<T>` per-run clone adapter, `BoxedTask` type-erased wrapper, and `IntoTaskName` (`&str`, `String`, `&String`, `Arc<str>`, `Box<str>`, `Cow<str>`).
* `TaskPolicy` for per-task retry and timeout overrides (`with_task_policy`, `add_task_with_policy`, `replace_task_with_policy`, `with_healthy_after`).
* `PermanentError` to skip retries on fatal task errors (preserved across `anyhow::Error` and `anyhow::Context`).
* `SupervisorHandle::{replace_task, remove_task, task_info, task_infos, is_closed, try_outcome, waiter}` and `SupervisorWaiter`.
* `SupervisorBuilder::{with_event_listener, spawn_on}`, `SupervisorEvent`, `TaskInfo`, and `FailureKind`.
* `TaskStatus::Killed` variant and `TaskStatus::{is_running, is_restarting, is_stopping, is_completed, is_killed, is_dead, is_active, is_terminal}` predicates.
* `#[must_use]` on `SupervisorBuilder`, `SupervisorHandle`, `SupervisorWaiter`, and `TaskPolicy`; `#[non_exhaustive]` on public enums, variants, and structs; `#![forbid(unsafe_code)]`.

### Breaking

* `SupervisedTask::run(self, cancel)` is now `run(&mut self, cancel)`, and `Clone` is no longer a supertrait of `SupervisedTask`. Wrap tasks in `Cloned(task)` when owned fields must reset on every restart.
* `kill_task` transitions tasks to `TaskStatus::Killed` instead of `TaskStatus::Dead`, and `Killed` tasks no longer count toward `with_dead_tasks_threshold`.
* `with_restart_limit(max_restarts, healthy_after)` measures continuous run uptime (`healthy_after`) instead of a wall-clock sliding window.
* `replace_task` and `replace_task_with_policy` take `name: &str` and clear `TaskInfo` failure counters for the new task.
* `SupervisorHandleError` has a new `Superseded(String)` variant, and public enums/error structs are marked `#[non_exhaustive]`.
* MSRV bumped to Rust `1.85` (matching `tokio` and `tokio-util`); minimum `tokio` dependency updated to `1.28.2`, and `tracing` no longer enables `tracing-attributes` by default.

## 0.5.2

* `with_restart_limit(n, _)` with `n > 32` never marked the task `Dead`: the restart history was truncated to 32 entries.
* A `kill_task` still waiting when `shutdown` started returned `Err(Closed)` although the task was stopped. It now returns `Ok(())`. A pending `restart_task` still returns `Err(Closed)`: no new run starts.
* The published package no longer ships CI and tooling files.

## 0.5.1

* Restart delays get a random jitter (`with_restart_jitter`, default 10%) so tasks that failed together do not restart in lockstep. Idea from #24 by @EvolveArt.

## 0.5.0

Rewrite of the supervisor core. Event-driven (no periodic health check), cooperative cancellation, real errors from the handle.

### Fixed

* Dropping any `SupervisorHandle` clone shut the supervisor down. Now only the last one does.
* A pending backoff restart could resurrect a killed task or double-start a manually restarted one.
* Panics in `run` were detected by polling and their message lost. They are now caught and reported as failures.
* `TooManyDeadTasks` printed a fraction with a `%` sign.
* A supervisor panic was reported as `Ok(())` by `wait()`.

### Breaking

* `SupervisedTask::run(&mut self)` is now `run(self, cancel: CancellationToken)`. Use `mut self` to mutate. `Clone` is a supertrait.
* `build().run()` is now `spawn()`. The `Supervisor` type and `TaskName` alias are gone.
* Handle methods are `async` and return errors: `get_task_status` → `task_status` (`Err(TaskNotFound)` instead of `None`), `get_all_task_statuses` → `task_statuses` (keys are `Arc<str>`), `restart` → `restart_task`. `add_task` on an existing name returns `Err(TaskAlreadyExists)` instead of being ignored. `kill_task` and `restart_task` resolve once the task has stopped or restarted. `shutdown()` is `async` and returns the supervisor outcome.
* `SupervisorHandleError::{SendError, RecvError}` → `Closed`; new `TaskAlreadyExists`, `TaskNotFound`.
* `SupervisorError::TooManyDeadTasks { current_percentage, threshold }` → `{ dead, total, threshold }`; new `Panicked`, `Aborted`.
* `TaskStatus`: `Healthy` → `Running`, `Failed` → `Restarting`, `Created` removed, `Stopping` added. `is_healthy` / `is_dead` / `is_restarting` / `has_completed` removed.
* Builder: `with_max_restart_attempts(n)` and `with_task_being_stable_after(d)` → `with_restart_limit(n, window)` (at most `n` restarts in any `window`, default 5 in 60s). `with_max_backoff_exponent(n)` → `with_max_restart_delay(d)`. `with_health_check_interval` removed. `with_dead_tasks_threshold(Some(f))` → `with_dead_tasks_threshold(f)`, triggers on `>=` once a task is dead. New `with_stop_timeout(d)`.
* `anyhow` and `tracing` cargo features removed. `?` on `anyhow::Error` works without a feature; `tracing` is always on.
* Minimum tokio 1.21, tokio-util 0.7.12.
