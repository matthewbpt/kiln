//! Scheduled tasks as `scheduledTasks.*` carries them (`packages/contracts/src/scheduledTask.ts`).
//!
//! A task is a prompt plus a trigger: every N minutes, at a time of day, once, or on a webhook.
//! Field names follow the TypeScript schemas so a T3 client decodes ours and we decode theirs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{CommandId, ProjectId, ScheduledTaskId, ThreadId};
use crate::orchestration::{
    Actor, CreationSource, InteractionMode, ModelSelection, RuntimeMode, WorkspaceStrategy,
};
use crate::time::Timestamp;

/// `MIN_SCHEDULED_TASK_INTERVAL_MS`: what a save accepts; older sub-minute schedules still load.
pub const MIN_INTERVAL_MS: u64 = 60_000;

/// `HH:MM`, hour optionally unpadded: `ScheduledTaskFixedTimeSchedule.timeOfDay`.
pub fn parse_time_of_day(value: &str) -> Option<(u32, u32)> {
    let (hour, minute) = value.trim().split_once(':')?;
    if !(1..=2).contains(&hour.len()) || minute.len() != 2 {
        return None;
    }
    let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// `ScheduledTaskWebhookSignature`: an HMAC-SHA256 check on the raw body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookSignature {
    pub header: String,
    pub encoding: SignatureEncoding,
    pub prefix: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureEncoding {
    Hex,
    Base64,
}

/// `ScheduledTaskSchedule`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Schedule {
    #[serde(rename_all = "camelCase")]
    Interval { every_ms: u64 },
    #[serde(rename_all = "camelCase")]
    FixedTime {
        time_of_day: String,
        /// 0 is Sunday. Absent: every day.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weekdays: Option<Vec<u8>>,
    },
    #[serde(rename_all = "camelCase")]
    Once { run_at: String },
    #[serde(rename_all = "camelCase")]
    Webhook {
        signature: Option<WebhookSignature>,
        /// Always written (`null` for "run all"), as T3 stores it.
        #[serde(default)]
        max_delivery_age_minutes: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dedupe: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filters: Option<Vec<Value>>,
    },
}

/// What a save sends for a webhook's signature: the secret rides along, write-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertWebhookSignature {
    pub header: String,
    pub encoding: SignatureEncoding,
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
}

/// `ScheduledTaskUpsertSchedule`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UpsertSchedule {
    #[serde(rename_all = "camelCase")]
    Interval { every_ms: u64 },
    #[serde(rename_all = "camelCase")]
    FixedTime {
        time_of_day: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weekdays: Option<Vec<u8>>,
    },
    #[serde(rename_all = "camelCase")]
    Once { run_at: String },
    #[serde(rename_all = "camelCase")]
    Webhook {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<UpsertWebhookSignature>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_delivery_age_minutes: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dedupe: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filters: Option<Vec<Value>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Never,
    Running,
    Succeeded,
    Failed,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Never => "never",
            RunStatus::Running => "running",
            RunStatus::Succeeded => "succeeded",
            RunStatus::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<RunStatus> {
        Some(match text {
            "never" => RunStatus::Never,
            "running" => RunStatus::Running,
            "succeeded" => RunStatus::Succeeded,
            "failed" => RunStatus::Failed,
            _ => return None,
        })
    }
}

/// `ScheduledTaskThreadMode`: where runs go. One-thread modes launch their thread on the first
/// run and keep it; `fresh_session` starts each later run in a new provider session there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadMode {
    NewThread,
    Continue,
    FreshSession,
}

impl ThreadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadMode::NewThread => "new_thread",
            ThreadMode::Continue => "continue",
            ThreadMode::FreshSession => "fresh_session",
        }
    }

    pub fn parse(text: &str) -> Option<ThreadMode> {
        Some(match text {
            "new_thread" => ThreadMode::NewThread,
            "continue" => ThreadMode::Continue,
            "fresh_session" => ThreadMode::FreshSession,
            _ => return None,
        })
    }
}

/// `ScheduledTaskWebhookEndpoint`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookEndpoint {
    pub path: String,
    pub url: Option<String>,
    pub has_secret: bool,
}

/// `ScheduledTask`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledTask {
    pub id: ScheduledTaskId,
    pub title: String,
    pub prompt: String,
    pub enabled: bool,
    pub schedule: Schedule,
    pub project_id: ProjectId,
    pub thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_mode: Option<ThreadMode>,
    pub workspace_strategy: WorkspaceStrategy,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub next_run_at: Option<Timestamp>,
    pub last_run_at: Option<Timestamp>,
    pub last_run_status: RunStatus,
    pub last_run_error: Option<String>,
    pub run_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by_policy: Option<String>,
}

impl ScheduledTask {
    /// `scheduledTaskThreadMode`: servers before thread modes omit it, and their bound tasks
    /// continue the conversation.
    pub fn mode(&self) -> ThreadMode {
        self.thread_mode.unwrap_or(if self.thread_id.is_none() {
            ThreadMode::NewThread
        } else {
            ThreadMode::Continue
        })
    }
}

/// `ScheduledTaskListResult`: what `scheduledTasks.subscribe` streams.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResult {
    pub tasks: Vec<ScheduledTask>,
    /// The server's IANA zone for fixed-time schedules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

/// `ScheduledTaskUpsertInput`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<ScheduledTaskId>,
    /// Reject the save if the task no longer exists, for edits based on an earlier read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_existing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<CommandId>,
    pub title: String,
    pub prompt: String,
    pub enabled: bool,
    pub schedule: UpsertSchedule,
    pub project_id: ProjectId,
    /// Omitted or null: keep the stored thread, which a first run may have bound since the form
    /// opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    /// True with no `threadId`: the user cleared the thread, so the next run starts one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unbind_thread: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_mode: Option<ThreadMode>,
    pub workspace_strategy: WorkspaceStrategy,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_source: Option<CreationSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetEnabledInput {
    pub id: ScheduledTaskId,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdInput {
    pub id: ScheduledTaskId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationResult {
    pub task: ScheduledTask,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteResult {
    pub id: ScheduledTaskId,
}

/// `ScheduledTaskError`, the failure every `scheduledTasks.*` method answers with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledTaskError {
    #[serde(rename = "_tag")]
    pub tag: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<ScheduledTaskId>,
}

impl ScheduledTaskError {
    pub fn new(message: impl Into<String>, task_id: Option<ScheduledTaskId>) -> Self {
        ScheduledTaskError {
            tag: "ScheduledTaskError".into(),
            message: message.into(),
            task_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn time_of_day_takes_unpadded_hours_and_rejects_the_rest() {
        assert_eq!(parse_time_of_day("9:05"), Some((9, 5)));
        assert_eq!(parse_time_of_day("09:30"), Some((9, 30)));
        assert_eq!(parse_time_of_day("23:59"), Some((23, 59)));
        for bad in ["24:00", "9:5", "9:60", "0900", "", "ab:cd"] {
            assert_eq!(parse_time_of_day(bad), None, "{bad}");
        }
    }

    #[test]
    fn schedules_round_trip_in_t3s_shapes() {
        for wire in [
            json!({"type": "interval", "everyMs": 900000}),
            json!({"type": "fixed_time", "timeOfDay": "09:30", "weekdays": [1, 2, 3, 4, 5]}),
            json!({"type": "fixed_time", "timeOfDay": "09:30"}),
            json!({"type": "once", "runAt": "2030-01-01T09:00:00.000Z"}),
            json!({"type": "webhook", "signature": null, "maxDeliveryAgeMinutes": null}),
        ] {
            let schedule: Schedule = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&schedule).unwrap(), wire);
        }
    }
}
