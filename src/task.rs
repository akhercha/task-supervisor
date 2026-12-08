use std::{
    borrow::Cow,
    fmt,
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    pin::{pin, Pin},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Poll,
    time::Duration,
};

use tokio::{
    sync::{oneshot, Notify},
    task::JoinSet,
    time::{timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span};

use crate::{handle::SupervisorHandleError, policy::TaskPolicy};

/// Name convertible into a shared task identifier (`&str`, `String`, `&String`, `Arc<str>`, `Box<str>`, `Cow<str>`).
pub trait IntoTaskName: private::Sealed {
    #[doc(hidden)]
    fn into_task_name(self) -> Arc<str>;
}

mod private {
    pub trait Sealed {}
}

impl private::Sealed for &str {}
impl IntoTaskName for &str {
    fn into_task_name(self) -> Arc<str> {
        Arc::from(self)
    }
}

impl private::Sealed for &String {}
impl IntoTaskName for &String {
    fn into_task_name(self) -> Arc<str> {
        Arc::from(self.as_str())
    }
}

impl private::Sealed for String {}
impl IntoTaskName for String {
    fn into_task_name(self) -> Arc<str> {
        Arc::from(self)
    }
}

impl private::Sealed for Box<str> {}
impl IntoTaskName for Box<str> {
    fn into_task_name(self) -> Arc<str> {
        Arc::from(self)
    }
}

impl private::Sealed for Cow<'_, str> {}
impl IntoTaskName for Cow<'_, str> {
    fn into_task_name(self) -> Arc<str> {
        Arc::from(self)
    }
}

impl private::Sealed for Arc<str> {}
impl IntoTaskName for Arc<str> {
    fn into_task_name(self) -> Arc<str> {
        self
    }
}

impl private::Sealed for &Arc<str> {}
impl IntoTaskName for &Arc<str> {
    fn into_task_name(self) -> Arc<str> {
        Arc::clone(self)
    }
}

/// Boxed error returned by [`SupervisedTask::run`].
///
/// Any `std::error::Error + Send + Sync + 'static` converts into it via `?`,
/// including `anyhow::Error`.
pub type TaskError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Outcome of one execution of a [`SupervisedTask`].
pub type TaskResult = Result<(), TaskError>;

// Hidden source node so `is_permanent` still detects `PermanentError` after
// conversion through `anyhow::Error` (whose `StdError::source` delegates directly
// to the root error's `source()`).
#[derive(Debug)]
struct PermanentMarker(TaskError);

impl fmt::Display for PermanentMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for PermanentMarker {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Marks a [`TaskError`] as fatal so the supervisor skips retries and moves
/// the task straight to [`TaskStatus::Dead`].
#[derive(Debug)]
pub struct PermanentError(PermanentMarker);

impl PermanentError {
    /// Wraps `err` as a non-retryable error. Converts into [`TaskError`] via `?` or `.into()`.
    #[must_use]
    pub fn new(err: impl Into<TaskError>) -> Self {
        Self(PermanentMarker(err.into()))
    }

    /// Wraps `err` directly into a boxed [`TaskError`].
    #[must_use]
    pub fn boxed(err: impl Into<TaskError>) -> TaskError {
        Box::new(Self::new(err))
    }

    /// Unwraps the inner error.
    #[must_use]
    pub fn into_inner(self) -> TaskError {
        self.0 .0
    }
}

impl fmt::Display for PermanentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0 .0, f)
    }
}

impl std::error::Error for PermanentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// A unit of work managed by the supervisor.
///
/// The same task instance is reused across restarts via `&mut self`, so tasks
/// may own single-consumer handles such as `mpsc::Receiver` or `TcpListener`.
/// Wrap the task in [`Cloned`] when owned state should reset from a fresh clone
/// on every run, or use [`task_fn`] for closures.
///
/// | `run` outcome | Supervisor reaction |
/// | --- | --- |
/// | `Ok(())` | [`Completed`](TaskStatus::Completed); not restarted |
/// | `Err(PermanentError::new(_).into())` | [`Dead`](TaskStatus::Dead) immediately; not restarted |
/// | Other `Err(_)` or panic | Restarted with backoff, [`Dead`](TaskStatus::Dead) once the retry limit is reached |
///
/// # Example
///
/// ```rust
/// use tokio::sync::mpsc;
/// use task_supervisor::{CancellationToken, SupervisedTask, TaskResult};
///
/// struct Worker {
///     rx: mpsc::Receiver<u64>,
///     processed: u64,
/// }
///
/// impl SupervisedTask for Worker {
///     async fn run(&mut self, cancel: CancellationToken) -> TaskResult {
///         while let Some(item) = cancel.run_until_cancelled(self.rx.recv()).await {
///             let Some(_item) = item else { break };
///             self.processed += 1;
///         }
///         Ok(())
///     }
/// }
/// ```
pub trait SupervisedTask: Send + 'static {
    /// Executes one run until completion, failure, or cancellation.
    fn run(&mut self, cancel: CancellationToken) -> impl Future<Output = TaskResult> + Send;

    #[doc(hidden)]
    fn into_boxed(self) -> BoxedTask
    where
        Self: Sized,
    {
        BoxedTask(Box::new(self))
    }
}

/// Adapter that clones its inner prototype before every run so owned fields
/// reset on restart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cloned<T>(pub T);

impl<T: SupervisedTask + Clone> SupervisedTask for Cloned<T> {
    async fn run(&mut self, cancel: CancellationToken) -> TaskResult {
        let mut fresh = self.0.clone();
        fresh.run(cancel).await
    }
}

/// [`SupervisedTask`] adapter built from a closure via [`task_fn`].
pub struct FnTask<F>(F);

impl<F> fmt::Debug for FnTask<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnTask").finish_non_exhaustive()
    }
}

impl<F, Fut> SupervisedTask for FnTask<F>
where
    F: FnMut(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = TaskResult> + Send,
{
    fn run(&mut self, cancel: CancellationToken) -> impl Future<Output = TaskResult> + Send {
        (self.0)(cancel)
    }
}

/// Wraps a `FnMut(CancellationToken) -> Future<Output = TaskResult>` closure into a [`SupervisedTask`].
#[must_use]
pub fn task_fn<F, Fut>(f: F) -> FnTask<F>
where
    F: FnMut(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = TaskResult> + Send,
{
    FnTask(f)
}

/// Type-erased [`SupervisedTask`] for storing heterogeneous tasks in collections.
pub struct BoxedTask(pub(crate) Box<dyn DynTask>);

impl BoxedTask {
    /// Erases the concrete type of `task`.
    #[must_use]
    pub fn new(task: impl SupervisedTask) -> Self {
        task.into_boxed()
    }
}

impl fmt::Debug for BoxedTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxedTask").finish_non_exhaustive()
    }
}

impl SupervisedTask for BoxedTask {
    fn run(&mut self, cancel: CancellationToken) -> impl Future<Output = TaskResult> + Send {
        self.0.run_boxed(cancel)
    }

    fn into_boxed(self) -> BoxedTask {
        self
    }
}

// Reused across runs of a `Slot` to isolate supervisor-initiated stops from task
// self-cancellation without paying `CancellationToken::child_token()`'s 2 heap
// allocations and parent-mutex lock on every run.
pub(crate) struct StopSignal {
    stopped: AtomicBool,
    notify: Notify,
}

impl StopSignal {
    pub(crate) fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    pub(crate) fn reset(&self) {
        self.stopped.store(false, Ordering::Relaxed);
    }

    pub(crate) fn trigger(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn waited(&self) {
        let notified = self.notify.notified();
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

pub(crate) trait DynTask: Send + 'static {
    fn spawn_run(
        self: Box<Self>,
        name: Arc<str>,
        cancel: CancellationToken,
        stop_signal: Arc<StopSignal>,
        grace: Duration,
        span: Span,
        runs: &mut JoinSet<RunExit>,
    );

    fn run_boxed(
        &mut self,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = TaskResult> + Send + '_>>;
}

impl<T: SupervisedTask> DynTask for T {
    fn spawn_run(
        mut self: Box<Self>,
        name: Arc<str>,
        cancel: CancellationToken,
        stop_signal: Arc<StopSignal>,
        grace: Duration,
        span: Span,
        runs: &mut JoinSet<RunExit>,
    ) {
        runs.spawn(
            async move {
                let outcome = {
                    let task = &mut *self;
                    let attempt = async {
                        let fut = task.run(cancel);
                        tokio::pin!(fut);
                        let early = tokio::select! {
                            biased;
                            res = &mut fut => Some(res),
                            () = stop_signal.waited() => None,
                        };
                        match early {
                            Some(res) => classify_result(res),
                            None => match timeout(grace, &mut fut).await {
                                Ok(res) => classify_result(res),
                                Err(_) => RunOutcome::TimedOut,
                            },
                        }
                    };
                    let mut attempt = pin!(Some(attempt));
                    poll_fn(|cx| {
                        let polled = catch_unwind(AssertUnwindSafe(|| {
                            attempt
                                .as_mut()
                                .as_pin_mut()
                                .expect("polled after completion")
                                .poll(cx)
                        }));
                        match polled {
                            Ok(Poll::Pending) => Poll::Pending,
                            Ok(Poll::Ready(out)) => {
                                if let Err(payload) =
                                    catch_unwind(AssertUnwindSafe(|| attempt.set(None)))
                                {
                                    return Poll::Ready(RunOutcome::Panicked(Arc::from(
                                        panic_message(&*payload),
                                    )));
                                }
                                Poll::Ready(out)
                            }
                            Err(payload) => {
                                let _ = catch_unwind(AssertUnwindSafe(|| attempt.set(None)));
                                Poll::Ready(RunOutcome::Panicked(Arc::from(panic_message(
                                    &*payload,
                                ))))
                            }
                        }
                    })
                    .await
                };
                RunExit {
                    name,
                    task: self,
                    outcome,
                }
            }
            .instrument(span),
        );
    }

    fn run_boxed(
        &mut self,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = TaskResult> + Send + '_>> {
        Box::pin(SupervisedTask::run(self, cancel))
    }
}

fn classify_result(result: TaskResult) -> RunOutcome {
    match result {
        Ok(()) => RunOutcome::Completed,
        Err(err) => {
            let permanent = is_permanent(&*err);
            let formatted: Arc<str> = Arc::from(ErrorChain(&*err).to_string());
            if permanent {
                RunOutcome::Permanent(formatted)
            } else {
                RunOutcome::Error(formatted)
            }
        }
    }
}

fn is_permanent(mut err: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if err.is::<PermanentError>() || err.is::<PermanentMarker>() {
            return true;
        }
        let Some(source) = err.source() else {
            return false;
        };
        err = source;
    }
}

/// Lifecycle state of a supervised task.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    /// `run` is executing.
    Running,
    /// `run` failed; waiting for the backoff timer before starting the next run.
    Restarting,
    /// Cancellation was requested; waiting up to `stop_timeout` for `run` to exit.
    Stopping,
    /// `run` returned `Ok(())`. Terminal unless restarted manually.
    Completed,
    /// Stopped explicitly via [`SupervisorHandle::kill_task`](crate::SupervisorHandle::kill_task). Excluded from
    /// `dead_tasks_threshold`; terminal unless restarted manually.
    Killed,
    /// Retry limit reached or failed with [`PermanentError`]. Counts toward
    /// `dead_tasks_threshold`; terminal unless restarted manually.
    Dead,
}

impl TaskStatus {
    /// Returns `true` if the status is [`Running`](Self::Running).
    #[must_use]
    pub const fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    /// Returns `true` if the status is [`Restarting`](Self::Restarting).
    #[must_use]
    pub const fn is_restarting(self) -> bool {
        matches!(self, Self::Restarting)
    }

    /// Returns `true` if the status is [`Stopping`](Self::Stopping).
    #[must_use]
    pub const fn is_stopping(self) -> bool {
        matches!(self, Self::Stopping)
    }

    /// Returns `true` if the status is [`Completed`](Self::Completed).
    #[must_use]
    pub const fn is_completed(self) -> bool {
        matches!(self, Self::Completed)
    }

    /// Returns `true` if the status is [`Killed`](Self::Killed).
    #[must_use]
    pub const fn is_killed(self) -> bool {
        matches!(self, Self::Killed)
    }

    /// Returns `true` if the status is [`Dead`](Self::Dead).
    #[must_use]
    pub const fn is_dead(self) -> bool {
        matches!(self, Self::Dead)
    }

    /// Returns `true` for [`Running`](Self::Running), [`Restarting`](Self::Restarting), or [`Stopping`](Self::Stopping).
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Restarting | Self::Stopping)
    }

    /// Returns `true` for [`Completed`](Self::Completed), [`Killed`](Self::Killed), or [`Dead`](Self::Dead).
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Killed | Self::Dead)
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "running",
            Self::Restarting => "restarting",
            Self::Stopping => "stopping",
            Self::Completed => "completed",
            Self::Killed => "killed",
            Self::Dead => "dead",
        })
    }
}

/// Cause of an abnormal task exit.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    /// `run` returned `Err(_)` (formatted with its full source chain).
    Error(Arc<str>),
    /// `run` (or its future destructor) panicked.
    Panicked(Arc<str>),
    /// `run` did not exit within `stop_timeout` after cancellation.
    StopTimedOut,
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error(err) => f.write_str(err),
            Self::Panicked(msg) => write!(f, "panicked: {msg}"),
            Self::StopTimedOut => f.write_str("did not stop within stop_timeout"),
        }
    }
}

/// Point-in-time state and failure counters of a supervised task.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    /// Current lifecycle state.
    pub status: TaskStatus,
    /// Number of runs started for this slot (`1` during its initial run).
    pub generation: u64,
    /// Failures since the last healthy run or manual restart.
    pub consecutive_failures: u32,
    /// Cumulative failures across all runs of this slot.
    pub total_failures: u64,
    /// Most recent abnormal exit, if any.
    pub last_failure: Option<FailureKind>,
}

/// Lifecycle transition delivered to [`SupervisorBuilder::with_event_listener`](crate::SupervisorBuilder::with_event_listener).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    /// A task run started.
    #[non_exhaustive]
    TaskStarted {
        /// Task name.
        task: Arc<str>,
        /// 1-based run counter for this task.
        generation: u64,
    },
    /// A task run returned `Ok(())`.
    #[non_exhaustive]
    TaskCompleted {
        /// Task name.
        task: Arc<str>,
    },
    /// A task run failed and was scheduled to restart after `delay`.
    #[non_exhaustive]
    TaskFailed {
        /// Task name.
        task: Arc<str>,
        /// Cause of failure.
        failure: FailureKind,
        /// Backoff delay before the next run.
        delay: Duration,
    },
    /// A task permanently failed (retry limit reached or [`PermanentError`]).
    #[non_exhaustive]
    TaskDead {
        /// Task name.
        task: Arc<str>,
        /// Final failure cause.
        failure: FailureKind,
    },
    /// A task stopped via [`SupervisorHandle::kill_task`](crate::SupervisorHandle::kill_task).
    #[non_exhaustive]
    TaskKilled {
        /// Task name.
        task: Arc<str>,
        /// `true` if the run had to be dropped at `stop_timeout`.
        timed_out: bool,
    },
    /// A task slot was deleted via [`SupervisorHandle::remove_task`](crate::SupervisorHandle::remove_task).
    #[non_exhaustive]
    TaskRemoved {
        /// Task name.
        task: Arc<str>,
    },
}

pub(crate) enum RunOutcome {
    Completed,
    Permanent(Arc<str>),
    Error(Arc<str>),
    Panicked(Arc<str>),
    TimedOut,
}

pub(crate) struct RunExit {
    pub(crate) name: Arc<str>,
    pub(crate) task: Box<dyn DynTask>,
    pub(crate) outcome: RunOutcome,
}

pub(crate) type Reply<T> = oneshot::Sender<Result<T, SupervisorHandleError>>;

pub(crate) enum StopAction {
    Kill,
    Restart,
    Replace {
        task: Box<dyn DynTask>,
        policy: Option<TaskPolicy>,
    },
    Remove,
}

impl StopAction {
    pub(crate) fn can_coalesce_with(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Kill, Self::Kill)
                | (Self::Restart, Self::Restart)
                | (Self::Remove, Self::Remove)
        )
    }

    pub(crate) const fn label(&self) -> &'static str {
        match self {
            Self::Kill => "kill requested",
            Self::Restart => "restart requested",
            Self::Replace { .. } => "replace requested",
            Self::Remove => "remove requested",
        }
    }
}

pub(crate) struct PendingStop {
    pub(crate) action: StopAction,
    pub(crate) waiters: Vec<Reply<()>>,
}

impl PendingStop {
    pub(crate) fn supersede(self, name: &str) {
        for waiter in self.waiters {
            let _ = waiter.send(Err(SupervisorHandleError::Superseded(name.to_owned())));
        }
    }
}

pub(crate) struct Slot {
    pub(crate) id: u64,
    pub(crate) name: Arc<str>,
    pub(crate) status: TaskStatus,
    pub(crate) policy: TaskPolicy,
    pub(crate) task: Option<Box<dyn DynTask>>,
    pub(crate) cancel: Option<CancellationToken>,
    pub(crate) stop_signal: Arc<StopSignal>,
    pub(crate) generation: u64,
    pub(crate) last_started_at: Option<Instant>,
    pub(crate) consecutive_failures: u32,
    pub(crate) total_failures: u64,
    pub(crate) last_failure: Option<FailureKind>,
    pub(crate) pending_stop: Option<PendingStop>,
}

impl Slot {
    pub(crate) fn new(id: u64, name: Arc<str>, task: Box<dyn DynTask>, policy: TaskPolicy) -> Self {
        Self {
            id,
            name,
            status: TaskStatus::Killed,
            policy,
            task: Some(task),
            cancel: None,
            stop_signal: Arc::new(StopSignal::new()),
            generation: 0,
            last_started_at: None,
            consecutive_failures: 0,
            total_failures: 0,
            last_failure: None,
            pending_stop: None,
        }
    }

    pub(crate) fn info(&self) -> TaskInfo {
        TaskInfo {
            status: self.status,
            generation: self.generation,
            consecutive_failures: self.consecutive_failures,
            total_failures: self.total_failures,
            last_failure: self.last_failure.clone(),
        }
    }

    pub(crate) fn cancel_active(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        self.stop_signal.trigger();
        self.status = TaskStatus::Stopping;
    }
}

struct ErrorChain<'a>(&'a (dyn std::error::Error + 'static));

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut cur = self.0.source();
        while let Some(cause) = cur {
            if !cause.is::<PermanentMarker>() {
                write!(f, ": {cause}")?;
            }
            cur = cause.source();
        }
        Ok(())
    }
}

pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}
