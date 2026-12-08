use std::{fmt, sync::Arc, time::Duration};

use crate::{
    policy::TaskPolicy,
    supervisor::{EventHook, GlobalConfig, Supervisor},
    task::{DynTask, IntoTaskName, SupervisedTask, SupervisorEvent},
    SupervisorHandle,
};

pub(crate) struct BuilderEntry {
    pub(crate) name: Arc<str>,
    pub(crate) task: Box<dyn DynTask>,
    pub(crate) policy: Option<TaskPolicy>,
}

/// Configures and spawns a supervisor.
///
/// Policy methods on the builder configure the default [`TaskPolicy`] inherited
/// by tasks registered with [`with_task`](Self::with_task) or
/// [`SupervisorHandle::add_task`]. Use [`with_task_policy`](Self::with_task_policy)
/// or [`SupervisorHandle::add_task_with_policy`] to override policy per task.
#[must_use = "builders do nothing unless .spawn() or .spawn_on() is called"]
pub struct SupervisorBuilder {
    entries: Vec<BuilderEntry>,
    default_policy: TaskPolicy,
    dead_tasks_threshold: Option<f64>,
    on_event: Option<EventHook>,
}

impl SupervisorBuilder {
    /// Creates an empty builder with [`TaskPolicy::default`] and no dead-task threshold.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            default_policy: TaskPolicy::new(),
            dead_tasks_threshold: None,
            on_event: None,
        }
    }

    /// Registers a task using the builder's default [`TaskPolicy`].
    ///
    /// Tasks start in registration order. A duplicate name replaces the earlier
    /// task in place.
    pub fn with_task(self, name: impl IntoTaskName, task: impl SupervisedTask) -> Self {
        self.insert_entry(name.into_task_name(), task.into_boxed().0, None)
    }

    /// Registers a task with its own [`TaskPolicy`].
    pub fn with_task_policy(
        self,
        name: impl IntoTaskName,
        task: impl SupervisedTask,
        policy: TaskPolicy,
    ) -> Self {
        self.insert_entry(name.into_task_name(), task.into_boxed().0, Some(policy))
    }

    /// Sets the default retry limit and `healthy_after` uptime threshold.
    /// See [`TaskPolicy::with_restart_limit`].
    pub fn with_restart_limit(mut self, max_restarts: u32, healthy_after: Duration) -> Self {
        self.default_policy = self
            .default_policy
            .with_restart_limit(max_restarts, healthy_after);
        self
    }

    /// Removes the default retry limit. See [`TaskPolicy::with_unlimited_restarts`].
    pub fn with_unlimited_restarts(mut self) -> Self {
        self.default_policy = self.default_policy.with_unlimited_restarts();
        self
    }

    /// Sets the default continuous uptime required to reset consecutive failures.
    pub fn with_healthy_after(mut self, healthy_after: Duration) -> Self {
        self.default_policy = self.default_policy.with_healthy_after(healthy_after);
        self
    }

    /// Sets the default initial restart delay. Raises `max_restart_delay` if smaller.
    pub fn with_base_restart_delay(mut self, delay: Duration) -> Self {
        self.default_policy = self.default_policy.with_base_restart_delay(delay);
        self
    }

    /// Sets the default restart delay cap. Lowers `base_restart_delay` if larger.
    pub fn with_max_restart_delay(mut self, delay: Duration) -> Self {
        self.default_policy = self.default_policy.with_max_restart_delay(delay);
        self
    }

    /// Sets the default restart jitter fraction (`0.0..=1.0`).
    ///
    /// # Panics
    ///
    /// Panics if `fraction` is `NaN`.
    pub fn with_restart_jitter(mut self, fraction: f64) -> Self {
        self.default_policy = self.default_policy.with_restart_jitter(fraction);
        self
    }

    /// Sets the default cancellation grace period.
    pub fn with_stop_timeout(mut self, timeout: Duration) -> Self {
        self.default_policy = self.default_policy.with_stop_timeout(timeout);
        self
    }

    /// Shuts the supervisor down with [`SupervisorError::TooManyDeadTasks`](crate::SupervisorError::TooManyDeadTasks)
    /// once at least one task is [`Dead`](crate::TaskStatus::Dead) and
    /// `dead / total >= fraction` (`0.0..=1.0`).
    ///
    /// Tasks stopped via [`SupervisorHandle::kill_task`] are [`Killed`](crate::TaskStatus::Killed)
    /// and do not count as dead.
    ///
    /// # Panics
    ///
    /// Panics if `fraction` is `NaN`.
    pub fn with_dead_tasks_threshold(mut self, fraction: f64) -> Self {
        assert!(!fraction.is_nan(), "dead_tasks_threshold cannot be NaN");
        self.dead_tasks_threshold = Some(fraction.clamp(0.0, 1.0));
        self
    }

    /// Registers a synchronous observer invoked on every [`SupervisorEvent`].
    ///
    /// Keep `listener` fast and non-blocking (for example incrementing atomic
    /// or Prometheus counters); it runs inline on the supervisor loop.
    pub fn with_event_listener(
        mut self,
        listener: impl Fn(&SupervisorEvent) + Send + Sync + 'static,
    ) -> Self {
        self.on_event = Some(Arc::new(listener));
        self
    }

    /// Spawns the supervisor and all registered tasks on the current Tokio runtime.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime.
    pub fn spawn(self) -> SupervisorHandle {
        self.spawn_inner(None)
    }

    /// Spawns the supervisor and all registered tasks on `runtime`.
    pub fn spawn_on(self, runtime: &tokio::runtime::Handle) -> SupervisorHandle {
        self.spawn_inner(Some(runtime))
    }

    fn insert_entry(
        mut self,
        name: Arc<str>,
        task: Box<dyn DynTask>,
        policy: Option<TaskPolicy>,
    ) -> Self {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.name == name) {
            existing.task = task;
            existing.policy = policy;
        } else {
            self.entries.push(BuilderEntry { name, task, policy });
        }
        self
    }

    fn spawn_inner(self, runtime: Option<&tokio::runtime::Handle>) -> SupervisorHandle {
        let config = GlobalConfig {
            default_policy: self.default_policy,
            dead_tasks_threshold: self.dead_tasks_threshold,
            on_event: self.on_event,
        };
        Supervisor::spawn(self.entries, config, runtime)
    }
}

impl Default for SupervisorBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for SupervisorBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tasks: Vec<&str> = self.entries.iter().map(|e| &*e.name).collect();
        f.debug_struct("SupervisorBuilder")
            .field("tasks", &tasks)
            .field("default_policy", &self.default_policy)
            .field("dead_tasks_threshold", &self.dead_tasks_threshold)
            .field("has_event_listener", &self.on_event.is_some())
            .finish()
    }
}
