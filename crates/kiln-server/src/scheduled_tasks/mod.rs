//! Scheduled tasks: prompts that run on a schedule, and the `scheduledTasks.*` RPCs over them.
//! See `fa800c2:docs/reference/scheduled-tasks.md`.

mod rpc;
mod service;

pub(crate) use rpc::register;
pub use service::{
    RunOutcome, ScheduleZone, ScheduledTaskService, SchedulerOptions, Trigger, WEBHOOK_ROUTE_PREFIX,
};
