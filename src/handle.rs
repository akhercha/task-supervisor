use std::{collections::HashMap, fmt, sync::Arc};

use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    policy::TaskPolicy,
    supervisor::{Outcome, SupervisorError},
    task::{DynTask, IntoTaskName, Reply, SupervisedTask, TaskInfo, TaskStatus},
};

/// Reason a [`SupervisorHandle`] command could not be fulfilled.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SupervisorHandleError {
    /// The supervisor has exited or is shutting down.
    #[error("supervisor is no longer running")]
    Closed,
    /// `add_task` was called with an already-registered task name.
    #[error("task '{0}' already exists")]
    TaskAlreadyExists(String),
    /// No task is registered under this name.
    #[error("task '{0}' not found")]
    TaskNotFound(String),
    /// A pending `kill_task`, `restart_task`, `replace_task`, or `remove_task`
    /// was overridden by a conflicting command while the run was stopping.
    #[error("operation on task '{0}' was superseded")]
    Superseded(String),
}

pub(crate) enum Message {
    AddTask {
        name: Arc<str>,
        task: Box<dyn DynTask>,
        policy: Option<TaskPolicy>,
        reply: Reply<()>,
    },
    ReplaceTask {
        name: Arc<str>,
        task: Box<dyn DynTask>,
        policy: Option<TaskPolicy>,
        reply: Reply<()>,
    },
    RestartTask {
        name: Box<str>,
        reply: Reply<()>,
    },
    KillTask {
        name: Box<str>,
        reply: Reply<()>,
    },
    RemoveTask {
        name: Box<str>,
        reply: Reply<()>,
    },
    TaskStatus {
        name: Box<str>,
        reply: Reply<TaskStatus>,
    },
    TaskStatuses {
        reply: oneshot::Sender<HashMap<Arc<str>, TaskStatus>>,
    },
    TaskInfo {
        name: Box<str>,
        reply: Reply<TaskInfo>,
    },
    TaskInfos {
        reply: oneshot::Sender<HashMap<Arc<str>, TaskInfo>>,
    },
    Shutdown,
}

/// Observes a supervisor's termination outcome without keeping it alive.
///
/// Obtained via [`SupervisorHandle::waiter`]. Unlike [`SupervisorHandle`],
/// holding a `SupervisorWaiter` does not prevent last-handle-drop shutdown.
#[must_use = "hold or `.wait().await` the waiter to observe supervisor exit"]
#[derive(Clone, Debug)]
pub struct SupervisorWaiter {
    outcome: watch::Receiver<Option<Outcome>>,
}

impl SupervisorWaiter {
    /// Waits for the supervisor to finish draining all tasks.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorError`] if the dead-task threshold tripped, the
    /// supervisor panicked, or the Tokio runtime aborted it.
    pub async fn wait(&self) -> Outcome {
        wait_on_outcome(self.outcome.clone()).await
    }

    /// Returns the supervisor outcome if it has already exited.
    #[must_use]
    pub fn try_outcome(&self) -> Option<Outcome> {
        self.outcome.borrow().clone()
    }
}

/// Controls a running supervisor. Cheap to clone.
///
/// Dropping the last `SupervisorHandle` triggers a graceful shutdown. Use
/// [`waiter`](Self::waiter) to await exit after all handles are dropped.
#[must_use = "dropping the last SupervisorHandle immediately shuts down the supervisor"]
#[derive(Clone)]
pub struct SupervisorHandle {
    tx: mpsc::UnboundedSender<Message>,
    outcome: watch::Receiver<Option<Outcome>>,
}

impl SupervisorHandle {
    pub(crate) fn new(
        tx: mpsc::UnboundedSender<Message>,
        outcome: watch::Receiver<Option<Outcome>>,
    ) -> Self {
        Self { tx, outcome }
    }

    /// Registers and starts a task with the supervisor's default [`TaskPolicy`].
    /// Resolves once the task is [`Running`](TaskStatus::Running).
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskAlreadyExists`] if `name` is
    /// already registered, or [`SupervisorHandleError::Closed`] if the
    /// supervisor has shut down.
    pub async fn add_task(
        &self,
        name: impl IntoTaskName,
        task: impl SupervisedTask,
    ) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::AddTask {
            name: name.into_task_name(),
            task: task.into_boxed().0,
            policy: None,
            reply,
        })
        .await?
    }

    /// Registers and starts a task with a custom [`TaskPolicy`].
    /// Resolves once the task is [`Running`](TaskStatus::Running).
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskAlreadyExists`] if `name` is
    /// already registered, or [`SupervisorHandleError::Closed`] if the
    /// supervisor has shut down.
    pub async fn add_task_with_policy(
        &self,
        name: impl IntoTaskName,
        task: impl SupervisedTask,
        policy: TaskPolicy,
    ) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::AddTask {
            name: name.into_task_name(),
            task: task.into_boxed().0,
            policy: Some(policy),
            reply,
        })
        .await?
    }

    /// Replaces an existing task's implementation, keeping its current [`TaskPolicy`],
    /// resets its failure counters, and starts a fresh run.
    ///
    /// If the task is currently running, it is cancelled first (bounded by `stop_timeout`).
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown,
    /// [`SupervisorHandleError::Superseded`] if overridden while stopping, or
    /// [`SupervisorHandleError::Closed`] if the supervisor shuts down first.
    pub async fn replace_task(
        &self,
        name: impl IntoTaskName,
        task: impl SupervisedTask,
    ) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::ReplaceTask {
            name: name.into_task_name(),
            task: task.into_boxed().0,
            policy: None,
            reply,
        })
        .await?
    }

    /// Replaces an existing task's implementation and [`TaskPolicy`], resets its
    /// failure counters, and starts a fresh run.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown,
    /// [`SupervisorHandleError::Superseded`] if overridden while stopping, or
    /// [`SupervisorHandleError::Closed`] if the supervisor shuts down first.
    pub async fn replace_task_with_policy(
        &self,
        name: impl IntoTaskName,
        task: impl SupervisedTask,
        policy: TaskPolicy,
    ) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::ReplaceTask {
            name: name.into_task_name(),
            task: task.into_boxed().0,
            policy: Some(policy),
            reply,
        })
        .await?
    }

    /// Restarts an existing task with reset consecutive failures and resolves
    /// once the new run is [`Running`](TaskStatus::Running).
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown,
    /// [`SupervisorHandleError::Superseded`] if overridden while stopping, or
    /// [`SupervisorHandleError::Closed`] if the supervisor shuts down first.
    pub async fn restart_task(&self, name: &str) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::RestartTask {
            name: Box::from(name),
            reply,
        })
        .await?
    }

    /// Stops a task and resolves once it is [`Killed`](TaskStatus::Killed)
    /// (bounded by `stop_timeout`). Idempotent on already-killed tasks.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown,
    /// [`SupervisorHandleError::Superseded`] if overridden while stopping, or
    /// [`SupervisorHandleError::Closed`] if the supervisor has shut down.
    pub async fn kill_task(&self, name: &str) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::KillTask {
            name: Box::from(name),
            reply,
        })
        .await?
    }

    /// Stops a task if active and removes its slot from the supervisor,
    /// freeing the task instance.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown,
    /// [`SupervisorHandleError::Superseded`] if overridden while stopping, or
    /// [`SupervisorHandleError::Closed`] if the supervisor has shut down.
    pub async fn remove_task(&self, name: &str) -> Result<(), SupervisorHandleError> {
        self.request(|reply| Message::RemoveTask {
            name: Box::from(name),
            reply,
        })
        .await?
    }

    /// Current status of `name`.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown, or
    /// [`SupervisorHandleError::Closed`] if the supervisor has shut down.
    pub async fn task_status(&self, name: &str) -> Result<TaskStatus, SupervisorHandleError> {
        self.request(|reply| Message::TaskStatus {
            name: Box::from(name),
            reply,
        })
        .await?
    }

    /// Current status of every registered task.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::Closed`] if the supervisor has shut down.
    pub async fn task_statuses(
        &self,
    ) -> Result<HashMap<Arc<str>, TaskStatus>, SupervisorHandleError> {
        self.request(|reply| Message::TaskStatuses { reply }).await
    }

    /// Status and failure history of `name`.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::TaskNotFound`] if `name` is unknown, or
    /// [`SupervisorHandleError::Closed`] if the supervisor has shut down.
    pub async fn task_info(&self, name: &str) -> Result<TaskInfo, SupervisorHandleError> {
        self.request(|reply| Message::TaskInfo {
            name: Box::from(name),
            reply,
        })
        .await?
    }

    /// Status and failure history of every registered task.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorHandleError::Closed`] if the supervisor has shut down.
    pub async fn task_infos(&self) -> Result<HashMap<Arc<str>, TaskInfo>, SupervisorHandleError> {
        self.request(|reply| Message::TaskInfos { reply }).await
    }

    /// Returns `true` once the supervisor has stopped accepting commands.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Returns the supervisor outcome if it has already exited.
    #[must_use]
    pub fn try_outcome(&self) -> Option<Outcome> {
        self.outcome.borrow().clone()
    }

    /// Creates a [`SupervisorWaiter`] that can await supervisor exit without
    /// preventing last-handle-drop shutdown.
    pub fn waiter(&self) -> SupervisorWaiter {
        SupervisorWaiter {
            outcome: self.outcome.clone(),
        }
    }

    /// Cancels every active task, waits for them to exit (bounded by each
    /// task's `stop_timeout`), and returns the supervisor outcome.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorError`] if the dead-task threshold tripped before
    /// shutdown, the supervisor panicked, or the Tokio runtime aborted it.
    pub async fn shutdown(&self) -> Outcome {
        let _ = self.tx.send(Message::Shutdown);
        self.wait().await
    }

    /// Waits for the supervisor to exit while keeping this handle alive.
    ///
    /// # Errors
    ///
    /// Returns [`SupervisorError`] if the dead-task threshold tripped, the
    /// supervisor panicked, or the Tokio runtime aborted it.
    pub async fn wait(&self) -> Outcome {
        wait_on_outcome(self.outcome.clone()).await
    }

    async fn request<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<T>) -> Message,
    ) -> Result<T, SupervisorHandleError> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(message(reply))
            .map_err(|_| SupervisorHandleError::Closed)?;
        response.await.map_err(|_| SupervisorHandleError::Closed)
    }
}

async fn wait_on_outcome(mut outcome: watch::Receiver<Option<Outcome>>) -> Outcome {
    loop {
        if let Some(res) = outcome.borrow_and_update().clone() {
            return res;
        }
        if outcome.changed().await.is_err() {
            return Err(SupervisorError::Aborted);
        }
    }
}

impl fmt::Debug for SupervisorHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupervisorHandle")
            .field("closed", &self.tx.is_closed())
            .field("exited", &self.outcome.borrow().is_some())
            .finish()
    }
}
