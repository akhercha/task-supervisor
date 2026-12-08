#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    rustdoc::broken_intra_doc_links
)]

mod builder;
mod handle;
mod policy;
mod supervisor;
mod task;

pub use builder::SupervisorBuilder;
pub use handle::{SupervisorHandle, SupervisorHandleError, SupervisorWaiter};
pub use policy::TaskPolicy;
pub use supervisor::SupervisorError;
pub use task::{
    task_fn, BoxedTask, Cloned, FailureKind, FnTask, IntoTaskName, PermanentError, SupervisedTask,
    SupervisorEvent, TaskError, TaskInfo, TaskResult, TaskStatus,
};
pub use tokio_util::sync::CancellationToken;
