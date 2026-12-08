use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    future::{poll_fn, Future},
    ops::ControlFlow,
    panic::{catch_unwind, AssertUnwindSafe},
    pin::pin,
    sync::Arc,
    task::Poll,
    time::Duration,
};

use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::{sleep_until, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, info_span, warn};

use crate::{
    builder::BuilderEntry,
    handle::{Message, SupervisorHandle, SupervisorHandleError},
    policy::TaskPolicy,
    task::{
        panic_message, DynTask, FailureKind, Reply, RunExit, RunOutcome, Slot, StopTarget,
        SupervisorEvent, TaskStatus,
    },
};

/// Abnormal exit reason of the supervisor itself.
///
/// Returned by [`SupervisorHandle::wait`], [`SupervisorWaiter::wait`](crate::SupervisorWaiter::wait),
/// and [`SupervisorHandle::shutdown`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum SupervisorError {
    /// The threshold configured via
    /// [`with_dead_tasks_threshold`](crate::SupervisorBuilder::with_dead_tasks_threshold)
    /// was reached; all remaining tasks were stopped gracefully.
    #[non_exhaustive]
    #[error(
        "too many dead tasks: {dead}/{total} ({:.0}%) >= threshold {:.0}%",
        percent(*.dead, *.total),
        .threshold * 100.0
    )]
    TooManyDeadTasks {
        /// Tasks in [`TaskStatus::Dead`] when the threshold tripped.
        dead: usize,
        /// Registered tasks at that moment.
        total: usize,
        /// Configured threshold fraction in `0.0..=1.0`.
        threshold: f64,
    },
    /// The supervisor event loop panicked (indicates a bug in this crate or an
    /// event listener panic).
    #[error("supervisor panicked: {0}")]
    Panicked(String),
    /// The Tokio runtime shut down before the supervisor finished exiting.
    #[error("supervisor aborted by runtime shutdown")]
    Aborted,
}

#[allow(clippy::cast_precision_loss)]
fn percent(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

pub(crate) type Outcome = Result<(), SupervisorError>;
pub(crate) type EventHook = Arc<dyn Fn(&SupervisorEvent) + Send + Sync>;

pub(crate) struct GlobalConfig {
    pub(crate) default_policy: TaskPolicy,
    pub(crate) dead_tasks_threshold: Option<f64>,
    pub(crate) on_event: Option<EventHook>,
}

struct Timer {
    deadline: Instant,
    name: Arc<str>,
    generation: u64,
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
            && self.generation == other.generation
            && self.name == other.name
    }
}

impl Eq for Timer {}

impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timer {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.generation.cmp(&self.generation))
            .then_with(|| other.name.cmp(&self.name))
    }
}

pub(crate) struct Supervisor {
    tasks: HashMap<Arc<str>, Slot>,
    config: GlobalConfig,
    runs: JoinSet<RunExit>,
    timers: BinaryHeap<Timer>,
}

impl Supervisor {
    pub(crate) fn spawn(
        initial: Vec<BuilderEntry>,
        config: GlobalConfig,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> SupervisorHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        let (outcome_tx, outcome_rx) = watch::channel(None);

        let supervisor = Self {
            tasks: HashMap::with_capacity(initial.len()),
            config,
            runs: JoinSet::new(),
            timers: BinaryHeap::new(),
        };

        let driver = async move {
            let fut = supervisor.supervise(initial, rx);
            let mut fut = pin!(fut);
            let outcome =
                poll_fn(
                    |cx| match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
                        Ok(poll) => poll,
                        Err(payload) => {
                            Poll::Ready(Err(SupervisorError::Panicked(panic_message(&*payload))))
                        }
                    },
                )
                .await;
            let _ = outcome_tx.send(Some(outcome));
        };

        match runtime {
            Some(rt) => {
                rt.spawn(driver);
            }
            None => {
                tokio::spawn(driver);
            }
        }

        SupervisorHandle::new(tx, outcome_rx)
    }

    async fn supervise(
        mut self,
        initial: Vec<BuilderEntry>,
        mut rx: mpsc::UnboundedReceiver<Message>,
    ) -> Outcome {
        let default_policy = self.config.default_policy;
        for entry in initial {
            let policy = entry.policy.unwrap_or(default_policy);
            let slot = self
                .tasks
                .entry(Arc::clone(&entry.name))
                .or_insert_with(|| Slot::new(entry.name, entry.task, policy));
            start_run(slot, &self.config, &mut self.runs);
        }

        let outcome = loop {
            let deadline = self.timers.peek().map(|t| t.deadline);
            let next_timer = async move {
                match deadline {
                    Some(d) => sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };

            let flow = tokio::select! {
                Some(exit) = self.runs.join_next(), if !self.runs.is_empty() => match exit {
                    Ok(run_exit) => self.on_run_exit(run_exit),
                    Err(_) => ControlFlow::Continue(()),
                },
                () = next_timer => {
                    self.drain_expired_timers();
                    ControlFlow::Continue(())
                },
                message = rx.recv() => if let Some(msg) = message {
                    self.on_message(msg)
                } else {
                    info!("all handles dropped, shutting down");
                    ControlFlow::Break(Ok(()))
                },
            };

            if let ControlFlow::Break(outcome) = flow {
                break outcome;
            }
        };

        drop(rx);
        self.stop_all().await;
        outcome
    }

    fn on_message(&mut self, message: Message) -> ControlFlow<Outcome> {
        match message {
            Message::AddTask {
                name,
                task,
                policy,
                reply,
            } => self.handle_add(name, task, policy, reply),
            Message::ReplaceTask {
                name,
                task,
                policy,
                reply,
            } => self.handle_replace(&name, task, policy, reply),
            Message::RestartTask { name, reply } => self.handle_restart(name, reply),
            Message::KillTask { name, reply } => self.handle_kill(name, reply),
            Message::RemoveTask { name, reply } => return self.handle_remove(name, reply),
            Message::TaskStatus { name, reply } => {
                let res = self
                    .tasks
                    .get(&*name)
                    .map(|s| s.status)
                    .ok_or_else(|| SupervisorHandleError::TaskNotFound(name.into_string()));
                let _ = reply.send(res);
            }
            Message::TaskStatuses { reply } => {
                let map = self
                    .tasks
                    .iter()
                    .map(|(k, s)| (Arc::clone(k), s.status))
                    .collect();
                let _ = reply.send(map);
            }
            Message::TaskInfo { name, reply } => {
                let res = self
                    .tasks
                    .get(&*name)
                    .map(Slot::info)
                    .ok_or_else(|| SupervisorHandleError::TaskNotFound(name.into_string()));
                let _ = reply.send(res);
            }
            Message::TaskInfos { reply } => {
                let map = self
                    .tasks
                    .iter()
                    .map(|(k, s)| (Arc::clone(k), s.info()))
                    .collect();
                let _ = reply.send(map);
            }
            Message::Shutdown => {
                info!("shutdown requested");
                return ControlFlow::Break(Ok(()));
            }
        }
        ControlFlow::Continue(())
    }

    fn handle_add(
        &mut self,
        name: Arc<str>,
        task: Box<dyn DynTask>,
        policy: Option<TaskPolicy>,
        reply: Reply<()>,
    ) {
        let result = if self.tasks.contains_key(&*name) {
            Err(SupervisorHandleError::TaskAlreadyExists(name.to_string()))
        } else {
            let policy = policy.unwrap_or(self.config.default_policy);
            let slot = self
                .tasks
                .entry(Arc::clone(&name))
                .or_insert_with(|| Slot::new(name, task, policy));
            start_run(slot, &self.config, &mut self.runs);
            Ok(())
        };
        let _ = reply.send(result);
    }

    fn handle_replace(
        &mut self,
        name: &str,
        task: Box<dyn DynTask>,
        policy: Option<TaskPolicy>,
        reply: Reply<()>,
    ) {
        let Some(slot) = self.tasks.get_mut(name) else {
            let _ = reply.send(Err(SupervisorHandleError::TaskNotFound(name.to_owned())));
            return;
        };
        info!(task = %name, "replace requested");
        slot.consecutive_failures = 0;
        match slot.status {
            TaskStatus::Running => {
                slot.cancel_active();
                slot.stop_target = Some(StopTarget::Restart {
                    replacement: Some(task),
                    policy,
                    waiters: vec![reply],
                });
            }
            TaskStatus::Stopping => {
                if let Some(prev) = slot.stop_target.take() {
                    prev.supersede(name);
                }
                slot.stop_target = Some(StopTarget::Restart {
                    replacement: Some(task),
                    policy,
                    waiters: vec![reply],
                });
            }
            TaskStatus::Restarting
            | TaskStatus::Completed
            | TaskStatus::Killed
            | TaskStatus::Dead => {
                if let Some(new_policy) = policy {
                    slot.policy = new_policy;
                }
                slot.task = Some(task);
                start_run(slot, &self.config, &mut self.runs);
                let _ = reply.send(Ok(()));
                self.maybe_compact_timers();
            }
        }
    }

    fn handle_restart(&mut self, name: Box<str>, reply: Reply<()>) {
        let Some(slot) = self.tasks.get_mut(&*name) else {
            let _ = reply.send(Err(SupervisorHandleError::TaskNotFound(name.into_string())));
            return;
        };
        info!(task = %name, "restart requested");
        slot.consecutive_failures = 0;
        match slot.status {
            TaskStatus::Running => {
                slot.cancel_active();
                slot.stop_target = Some(StopTarget::Restart {
                    replacement: None,
                    policy: None,
                    waiters: vec![reply],
                });
            }
            TaskStatus::Stopping => {
                if let Some(StopTarget::Restart {
                    replacement: None,
                    policy: None,
                    waiters,
                }) = &mut slot.stop_target
                {
                    waiters.push(reply);
                } else {
                    if let Some(prev) = slot.stop_target.take() {
                        prev.supersede(&name);
                    }
                    slot.stop_target = Some(StopTarget::Restart {
                        replacement: None,
                        policy: None,
                        waiters: vec![reply],
                    });
                }
            }
            TaskStatus::Restarting
            | TaskStatus::Completed
            | TaskStatus::Killed
            | TaskStatus::Dead => {
                start_run(slot, &self.config, &mut self.runs);
                let _ = reply.send(Ok(()));
                self.maybe_compact_timers();
            }
        }
    }

    fn handle_kill(&mut self, name: Box<str>, reply: Reply<()>) {
        let Some(slot) = self.tasks.get_mut(&*name) else {
            let _ = reply.send(Err(SupervisorHandleError::TaskNotFound(name.into_string())));
            return;
        };
        info!(task = %name, "kill requested");
        match slot.status {
            TaskStatus::Running => {
                slot.cancel_active();
                slot.stop_target = Some(StopTarget::Kill {
                    waiters: vec![reply],
                });
            }
            TaskStatus::Stopping => {
                if let Some(StopTarget::Kill { waiters }) = &mut slot.stop_target {
                    waiters.push(reply);
                } else {
                    if let Some(prev) = slot.stop_target.take() {
                        prev.supersede(&name);
                    }
                    slot.stop_target = Some(StopTarget::Kill {
                        waiters: vec![reply],
                    });
                }
            }
            TaskStatus::Restarting | TaskStatus::Completed | TaskStatus::Dead => {
                slot.status = TaskStatus::Killed;
                let slot_name = &slot.name;
                emit(&self.config, || SupervisorEvent::TaskKilled {
                    task: Arc::clone(slot_name),
                    timed_out: false,
                });
                let _ = reply.send(Ok(()));
                self.maybe_compact_timers();
            }
            TaskStatus::Killed => {
                let _ = reply.send(Ok(()));
            }
        }
    }

    fn handle_remove(&mut self, name: Box<str>, reply: Reply<()>) -> ControlFlow<Outcome> {
        let Some(slot) = self.tasks.get_mut(&*name) else {
            let _ = reply.send(Err(SupervisorHandleError::TaskNotFound(name.into_string())));
            return ControlFlow::Continue(());
        };
        info!(task = %name, "remove requested");
        match slot.status {
            TaskStatus::Running => {
                slot.cancel_active();
                slot.stop_target = Some(StopTarget::Remove {
                    waiters: vec![reply],
                });
                ControlFlow::Continue(())
            }
            TaskStatus::Stopping => {
                if let Some(StopTarget::Remove { waiters }) = &mut slot.stop_target {
                    waiters.push(reply);
                } else {
                    if let Some(prev) = slot.stop_target.take() {
                        prev.supersede(&name);
                    }
                    slot.stop_target = Some(StopTarget::Remove {
                        waiters: vec![reply],
                    });
                }
                ControlFlow::Continue(())
            }
            TaskStatus::Restarting
            | TaskStatus::Completed
            | TaskStatus::Killed
            | TaskStatus::Dead => {
                let removed = self.tasks.remove(&*name).expect("slot existed");
                emit(&self.config, || SupervisorEvent::TaskRemoved {
                    task: Arc::clone(&removed.name),
                });
                let _ = reply.send(Ok(()));
                self.maybe_compact_timers();
                self.check_threshold()
            }
        }
    }

    fn on_run_exit(&mut self, exit: RunExit) -> ControlFlow<Outcome> {
        let RunExit {
            name,
            task,
            outcome,
        } = exit;
        let Some(slot) = self.tasks.get_mut(&*name) else {
            return ControlFlow::Continue(());
        };
        slot.cancel = None;

        if slot.status == TaskStatus::Stopping {
            return self.finish_stopped_run(&name, task, &outcome, true);
        }

        slot.task = Some(task);

        let (failure, permanent) = match outcome {
            RunOutcome::Completed => {
                info!(task = %name, "completed");
                slot.status = TaskStatus::Completed;
                slot.consecutive_failures = 0;
                let slot_name = &slot.name;
                emit(&self.config, || SupervisorEvent::TaskCompleted {
                    task: Arc::clone(slot_name),
                });
                return ControlFlow::Continue(());
            }
            RunOutcome::Permanent(msg) => (FailureKind::Error(msg), true),
            RunOutcome::Error(msg) => (FailureKind::Error(msg), false),
            RunOutcome::Panicked(msg) => (FailureKind::Panicked(msg), false),
            RunOutcome::TimedOut => (FailureKind::StopTimedOut, false),
        };

        self.schedule_retry_or_die(&name, failure, permanent)
    }

    fn finish_stopped_run(
        &mut self,
        name: &str,
        task: Box<dyn DynTask>,
        outcome: &RunOutcome,
        allow_restart: bool,
    ) -> ControlFlow<Outcome> {
        log_stopped_outcome(name, outcome);
        let timed_out = matches!(outcome, RunOutcome::TimedOut);
        let Some(slot) = self.tasks.get_mut(name) else {
            return ControlFlow::Continue(());
        };
        if timed_out {
            slot.total_failures += 1;
            slot.last_failure = Some(FailureKind::StopTimedOut);
        }
        match slot.stop_target.take() {
            Some(StopTarget::Kill { waiters }) => {
                slot.task = Some(task);
                slot.status = TaskStatus::Killed;
                let slot_name = &slot.name;
                emit(&self.config, || SupervisorEvent::TaskKilled {
                    task: Arc::clone(slot_name),
                    timed_out,
                });
                for waiter in waiters {
                    let _ = waiter.send(Ok(()));
                }
            }
            Some(StopTarget::Restart {
                replacement,
                policy,
                waiters,
            }) if allow_restart => {
                if let Some(new_policy) = policy {
                    slot.policy = new_policy;
                }
                slot.task = Some(replacement.unwrap_or(task));
                slot.consecutive_failures = 0;
                start_run(slot, &self.config, &mut self.runs);
                for waiter in waiters {
                    let _ = waiter.send(Ok(()));
                }
            }
            Some(StopTarget::Remove { waiters }) => {
                drop(task);
                let removed = self.tasks.remove(name).expect("slot existed");
                emit(&self.config, || SupervisorEvent::TaskRemoved {
                    task: Arc::clone(&removed.name),
                });
                for waiter in waiters {
                    let _ = waiter.send(Ok(()));
                }
                if allow_restart {
                    return self.check_threshold();
                }
            }
            Some(StopTarget::Restart { .. }) | None => {
                slot.task = Some(task);
                slot.status = TaskStatus::Killed;
            }
        }
        ControlFlow::Continue(())
    }

    fn schedule_retry_or_die(
        &mut self,
        name: &str,
        failure: FailureKind,
        permanent: bool,
    ) -> ControlFlow<Outcome> {
        let Some(slot) = self.tasks.get_mut(name) else {
            return ControlFlow::Continue(());
        };
        let now = Instant::now();
        let uptime = slot
            .last_started_at
            .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
        if !slot.policy.healthy_after.is_zero() && uptime >= slot.policy.healthy_after {
            slot.consecutive_failures = 0;
        }

        slot.total_failures += 1;

        if permanent {
            error!(task = %name, error = %failure, "failed with permanent error; task is dead");
            slot.status = TaskStatus::Dead;
            let slot_name = &slot.name;
            emit(&self.config, || SupervisorEvent::TaskDead {
                task: Arc::clone(slot_name),
                failure: failure.clone(),
            });
            slot.last_failure = Some(failure);
            return self.check_threshold();
        }

        let streak = slot.consecutive_failures;
        if slot.policy.max_restarts.is_some_and(|max| streak >= max) {
            error!(
                task = %name,
                error = %failure,
                consecutive_failures = streak,
                "failed; restart limit reached, task is dead"
            );
            slot.status = TaskStatus::Dead;
            let slot_name = &slot.name;
            emit(&self.config, || SupervisorEvent::TaskDead {
                task: Arc::clone(slot_name),
                failure: failure.clone(),
            });
            slot.last_failure = Some(failure);
            return self.check_threshold();
        }

        let delay = slot.policy.backoff_delay(streak);
        slot.consecutive_failures = streak.saturating_add(1);
        warn!(
            task = %name,
            error = %failure,
            consecutive_failures = slot.consecutive_failures,
            delay = ?delay,
            "failed; restart scheduled"
        );
        let slot_name = &slot.name;
        emit(&self.config, || SupervisorEvent::TaskFailed {
            task: Arc::clone(slot_name),
            failure: failure.clone(),
            delay,
        });
        slot.last_failure = Some(failure);

        if delay.is_zero() {
            start_run(slot, &self.config, &mut self.runs);
        } else {
            slot.status = TaskStatus::Restarting;
            self.timers.push(Timer {
                deadline: now.checked_add(delay).unwrap_or_else(|| far_future(now)),
                name: Arc::clone(&slot.name),
                generation: slot.generation,
            });
        }
        ControlFlow::Continue(())
    }

    fn drain_expired_timers(&mut self) {
        let now = Instant::now();
        while self.timers.peek().is_some_and(|t| t.deadline <= now) {
            let Some(timer) = self.timers.pop() else {
                break;
            };
            let Some(slot) = self.tasks.get_mut(&timer.name) else {
                continue;
            };
            if slot.status == TaskStatus::Restarting && slot.generation == timer.generation {
                start_run(slot, &self.config, &mut self.runs);
            }
        }
    }

    fn maybe_compact_timers(&mut self) {
        if self.timers.len() <= self.tasks.len().saturating_mul(2).saturating_add(16) {
            return;
        }
        let tasks = &self.tasks;
        let alive: Vec<Timer> = self
            .timers
            .drain()
            .filter(|t| {
                tasks.get(&t.name).is_some_and(|s| {
                    s.status == TaskStatus::Restarting && s.generation == t.generation
                })
            })
            .collect();
        self.timers.extend(alive);
    }

    fn check_threshold(&self) -> ControlFlow<Outcome> {
        let Some(threshold) = self.config.dead_tasks_threshold else {
            return ControlFlow::Continue(());
        };
        let total = self.tasks.len();
        if total == 0 {
            return ControlFlow::Continue(());
        }
        let dead = self
            .tasks
            .values()
            .filter(|s| s.status == TaskStatus::Dead)
            .count();
        #[allow(clippy::cast_precision_loss)]
        if dead == 0 || (dead as f64 / total as f64) < threshold {
            return ControlFlow::Continue(());
        }
        let err = SupervisorError::TooManyDeadTasks {
            dead,
            total,
            threshold,
        };
        error!(dead, total, threshold, "{err}");
        ControlFlow::Break(Err(err))
    }

    async fn stop_all(&mut self) {
        self.timers.clear();
        for slot in self.tasks.values_mut() {
            match slot.status {
                TaskStatus::Running => {
                    slot.cancel_active();
                    slot.stop_target = None;
                }
                TaskStatus::Stopping => {
                    if matches!(slot.stop_target, Some(StopTarget::Restart { .. })) {
                        slot.stop_target = None;
                    }
                }
                TaskStatus::Restarting => {
                    slot.status = TaskStatus::Killed;
                }
                TaskStatus::Completed | TaskStatus::Killed | TaskStatus::Dead => {}
            }
        }

        while let Some(exit) = self.runs.join_next().await {
            let Ok(RunExit {
                name,
                task,
                outcome,
            }) = exit
            else {
                continue;
            };
            if let Some(slot) = self.tasks.get_mut(&*name) {
                slot.cancel = None;
            }
            let _ = self.finish_stopped_run(&name, task, &outcome, false);
        }

        info!("all tasks stopped");
    }
}

fn log_stopped_outcome(name: &str, outcome: &RunOutcome) {
    match outcome {
        RunOutcome::Completed => info!(task = %name, "stopped"),
        RunOutcome::Permanent(err) | RunOutcome::Error(err) => {
            warn!(task = %name, error = %err, "stopped with error");
        }
        RunOutcome::Panicked(msg) => {
            warn!(task = %name, panic = %msg, "panicked while stopping");
        }
        RunOutcome::TimedOut => {
            warn!(task = %name, "did not stop within stop_timeout");
        }
    }
}

fn start_run(slot: &mut Slot, config: &GlobalConfig, runs: &mut JoinSet<RunExit>) {
    let task = slot
        .task
        .take()
        .expect("inactive slot must hold its task instance");
    let cancel = CancellationToken::new();
    slot.stop_signal.reset();
    let generation = slot.generation + 1;
    let span = info_span!("supervised_task", task = %slot.name, generation);

    task.spawn_run(
        Arc::clone(&slot.name),
        cancel.clone(),
        Arc::clone(&slot.stop_signal),
        slot.policy.stop_timeout,
        span,
        runs,
    );

    slot.status = TaskStatus::Running;
    slot.cancel = Some(cancel);
    slot.generation = generation;
    slot.last_started_at = Some(Instant::now());
    slot.stop_target = None;
    info!(task = %slot.name, generation, "started");
    let slot_name = &slot.name;
    emit(config, || SupervisorEvent::TaskStarted {
        task: Arc::clone(slot_name),
        generation,
    });
}

#[inline]
fn emit(config: &GlobalConfig, make: impl FnOnce() -> SupervisorEvent) {
    if let Some(listener) = &config.on_event {
        listener(&make());
    }
}

fn far_future(now: Instant) -> Instant {
    let mut step = Duration::from_secs(30 * 365 * 24 * 3600);
    while step > Duration::from_secs(1) {
        if let Some(deadline) = now.checked_add(step) {
            return deadline;
        }
        step /= 2;
    }
    now
}
