//! An environment's scheduled tasks, kept current from `scheduledTasks.subscribe`: every item is
//! the whole list (and the server's time zone), so applying one replaces the last.

use kiln_protocol::scheduled_task::{ListResult, ScheduledTask};

use crate::shell::{Applied, SyncStatus};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScheduledTasksState {
    pub status: SyncStatus,
    /// Newest created first, as the server lists them.
    pub tasks: Vec<ScheduledTask>,
    /// The server's IANA zone for fixed-time schedules; absent from older servers.
    pub time_zone: Option<String>,
    /// Whether a list has arrived since the stream opened.
    pub loaded: bool,
    pub error: Option<String>,
}

impl ScheduledTasksState {
    pub fn stream_opened(&mut self) {
        self.status = SyncStatus::Synchronizing;
        self.error = None;
    }

    pub fn stream_closed(&mut self, error: Option<String>) {
        self.status = SyncStatus::Disconnected;
        if error.is_some() {
            self.error = error;
        }
    }

    pub fn apply(&mut self, list: ListResult) -> Applied {
        self.tasks = list.tasks;
        self.time_zone = list.time_zone;
        self.loaded = true;
        self.status = SyncStatus::Live;
        Applied::Continue
    }
}
