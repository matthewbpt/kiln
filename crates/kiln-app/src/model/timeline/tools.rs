//! What a tool call is called, as T3's work log says it: the action a call counts as
//! (`toolGroupAction`), a group's one-line summary (`summarizeToolGroup`, `summarizeT3ToolCalls`),
//! one call's line (`workEntryDisplayLabel`, `liveWorkEntryLabel`) and the table of T3's own MCP
//! tools (`t3McpToolPresentation.ts`).

use serde_json::Value;

use crate::model::types::{ToolCallKind, ToolStatus};

/// What one tool call is, as far as its label goes.
pub struct ToolEntry<'a> {
    pub call: &'a ToolCallKind,
    pub status: ToolStatus,
}

/// The kind of step a call counts as in a summary (T3's `ToolGroupAction`, plus its T3 tools'
/// summary actions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Command,
    Edit,
    Read,
    CodeSearch,
    Search,
    Other,
    /// One of T3's own MCP tools, by its summary action (`delegate`, `thread-read`, …).
    T3(&'static str),
}

// ---- T3's MCP tools --------------------------------------------------------------------------

/// `[action, running, completed, detail]`, and the summary action (`T3_MCP_TOOLS`).
type T3Tool = (&'static str, [&'static str; 4], &'static str);

const T3_TOOLS: &[T3Tool] = &[
    (
        "link_pull_request",
        ["Link", "Linking", "Linked", "a pull request"],
        "link-pr",
    ),
    (
        "link_pull_requests",
        ["Link", "Linking", "Linked", "pull requests"],
        "link-pr",
    ),
    (
        "unlink_pull_request",
        ["Unlink", "Unlinking", "Unlinked", "a pull request"],
        "unlink-pr",
    ),
    (
        "unlink_pull_requests",
        ["Unlink", "Unlinking", "Unlinked", "pull requests by state"],
        "unlink-pr",
    ),
    (
        "list_thread_pull_requests",
        ["Check", "Checking", "Checked", "linked pull requests"],
        "list-prs",
    ),
    (
        "watch_pull_request",
        ["Watch", "Watching", "Watching", "a pull request"],
        "watch-pr",
    ),
    (
        "unwatch_pull_request",
        [
            "Stop watching",
            "Unwatching",
            "Stopped watching",
            "a pull request",
        ],
        "unwatch-pr",
    ),
    (
        "write_pull_request_guides",
        ["Write", "Writing", "Started writing", "review guides"],
        "write-pr-guides",
    ),
    (
        "read_pull_request_guide",
        ["Read", "Reading", "Read", "a review guide"],
        "read-pr-guide",
    ),
    (
        "list_issues",
        ["List", "Listing", "Listed", "issues"],
        "list-issues",
    ),
    (
        "read_issue",
        ["Read", "Reading", "Read", "an issue"],
        "read-issue",
    ),
    (
        "create_issue",
        ["File", "Filing", "Filed", "an issue"],
        "create-issue",
    ),
    (
        "comment_on_issue",
        ["Comment on", "Commenting on", "Commented on", "an issue"],
        "comment-issue",
    ),
    (
        "set_issue_state",
        ["Change", "Changing", "Changed", "an issue's state"],
        "set-issue-state",
    ),
    (
        "link_issue",
        ["Link", "Linking", "Linked", "an issue"],
        "link-issue",
    ),
    (
        "unlink_issue",
        ["Unlink", "Unlinking", "Unlinked", "an issue"],
        "unlink-issue",
    ),
    (
        "list_thread_issues",
        ["Check", "Checking", "Checked", "linked issues"],
        "list-thread-issues",
    ),
    (
        "pull_request_read",
        ["Read", "Reading", "Read", "a pull request"],
        "read-pr",
    ),
    (
        "pull_request_list",
        ["List", "Listing", "Listed", "pull requests"],
        "list-repo-prs",
    ),
    (
        "pull_request_create",
        ["Open", "Opening", "Opened", "a pull request"],
        "create-pr",
    ),
    (
        "pull_request_update",
        ["Update", "Updating", "Updated", "a pull request"],
        "update-pr",
    ),
    (
        "pull_request_respond",
        ["Respond", "Responding", "Responded", "on a pull request"],
        "respond-pr",
    ),
    (
        "pull_request_review",
        ["Review", "Reviewing", "Reviewed", "a pull request"],
        "review-pr",
    ),
    ("ci_logs", ["Read", "Reading", "Read", "CI logs"], "ci-logs"),
    (
        "ci_rerun",
        ["Re-run", "Re-running", "Re-ran", "CI"],
        "ci-rerun",
    ),
    (
        "pull_request_merge",
        ["Merge", "Merging", "Merged", "a pull request"],
        "merge-pr",
    ),
    (
        "orchestrator_capabilities",
        ["Get", "Getting", "Got", "orchestration capabilities"],
        "capabilities",
    ),
    (
        "delegate_task",
        ["Delegate", "Delegating", "Delegated", "a child task"],
        "delegate",
    ),
    (
        "task_status",
        ["Get", "Getting", "Got", "delegated task status"],
        "task-status",
    ),
    (
        "task_cancel",
        [
            "Cancel",
            "Canceling",
            "Requested cancellation of",
            "a delegated task",
        ],
        "task-cancel",
    ),
    (
        "schedule_task",
        ["Schedule", "Scheduling", "Scheduled", "a task"],
        "schedule-create",
    ),
    (
        "list_scheduled_tasks",
        ["List", "Listing", "Listed", "scheduled tasks"],
        "schedule-list",
    ),
    (
        "update_scheduled_task",
        ["Update", "Updating", "Updated", "a scheduled task"],
        "schedule-update",
    ),
    (
        "delete_scheduled_task",
        [
            "Delete",
            "Deleting",
            "Requested deletion of",
            "a scheduled task",
        ],
        "schedule-delete",
    ),
    (
        "request_secret",
        ["Ask for", "Asking for", "Asked for", "a secret"],
        "secret-request",
    ),
    (
        "create_threads",
        ["Create", "Creating", "Created", "threads"],
        "thread-create",
    ),
    (
        "t3_thread_start",
        ["Start", "Starting", "Started", "a thread"],
        "thread-create",
    ),
    (
        "t3_thread_list",
        ["List", "Listing", "Listed", "threads"],
        "thread-list",
    ),
    (
        "t3_thread_read",
        ["Read", "Reading", "Read", "a thread"],
        "thread-read",
    ),
    (
        "t3_thread_send",
        ["Send", "Sending", "Sent", "to a thread"],
        "thread-send",
    ),
    (
        "t3_thread_wait",
        ["Wait", "Waiting", "Waited", "for a thread"],
        "thread-wait",
    ),
    (
        "t3_workflow_stop",
        ["Stop", "Stopping", "Requested a stop for", "a workflow"],
        "workflow-stop",
    ),
    (
        "t3_background_wait",
        ["Update", "Updating", "Updated", "background waits"],
        "background-wait",
    ),
    (
        "t3_thread_interrupt",
        [
            "Interrupt",
            "Interrupting",
            "Requested an interrupt of",
            "a thread",
        ],
        "thread-interrupt",
    ),
    (
        "t3_worktree_handoff",
        [
            "Hand off",
            "Handing off",
            "Handed off",
            "thread to a git worktree",
        ],
        "worktree-handoff",
    ),
    (
        "t3_worktree_status",
        ["Get", "Getting", "Got", "thread worktree status"],
        "worktree-status",
    ),
    (
        "preview_status",
        ["Get", "Getting", "Got", "preview browser status"],
        "browser",
    ),
    (
        "preview_open",
        ["Open", "Opening", "Opened", "a page in the preview browser"],
        "browser",
    ),
    (
        "preview_navigate",
        ["Navigate", "Navigating", "Navigated", "the preview browser"],
        "browser",
    ),
    (
        "preview_dialog",
        [
            "Respond",
            "Responding",
            "Responded",
            "to a preview browser dialog",
        ],
        "browser",
    ),
    (
        "preview_snapshot",
        [
            "Take a snapshot of",
            "Taking a snapshot of",
            "Took a snapshot of",
            "the preview page",
        ],
        "browser",
    ),
    (
        "preview_act",
        ["Use", "Using", "Used", "the preview browser"],
        "browser",
    ),
    (
        "preview_click",
        ["Click", "Clicking", "Clicked", "in the preview browser"],
        "browser",
    ),
    (
        "preview_press",
        [
            "Press",
            "Pressing",
            "Pressed",
            "a key in the preview browser",
        ],
        "browser",
    ),
    (
        "preview_type",
        ["Type", "Typing", "Typed", "in the preview browser"],
        "browser",
    ),
    (
        "preview_hover",
        ["Hover", "Hovering", "Hovered", "in the preview browser"],
        "browser",
    ),
    (
        "preview_select",
        [
            "Choose",
            "Choosing",
            "Chose",
            "an option in the preview browser",
        ],
        "browser",
    ),
    (
        "preview_drag",
        ["Drag", "Dragging", "Dragged", "in the preview browser"],
        "browser",
    ),
    (
        "preview_upload",
        [
            "Upload",
            "Uploading",
            "Uploaded",
            "files to the preview browser",
        ],
        "browser",
    ),
    (
        "preview_scroll",
        ["Scroll", "Scrolling", "Scrolled", "the preview browser"],
        "browser",
    ),
    (
        "preview_resize",
        ["Resize", "Resizing", "Resized", "the preview browser"],
        "browser",
    ),
    (
        "preview_evaluate",
        [
            "Evaluate",
            "Evaluating",
            "Evaluated",
            "script in the preview browser",
        ],
        "browser",
    ),
    (
        "preview_wait_for",
        ["Wait", "Waiting", "Waited", "for the preview page"],
        "browser",
    ),
    (
        "preview_set_appearance",
        ["Set", "Setting", "Set", "preview browser appearance"],
        "browser",
    ),
    (
        "preview_recording_start",
        [
            "Start",
            "Starting",
            "Started",
            "recording the preview browser",
        ],
        "browser",
    ),
    (
        "preview_recording_stop",
        [
            "Stop",
            "Stopping",
            "Stopped",
            "recording the preview browser",
        ],
        "browser",
    ),
    (
        "device_list",
        ["List", "Listing", "Listed", "simulators and emulators"],
        "device",
    ),
    (
        "device_open",
        ["Open", "Opening", "Opened", "a device in the Device panel"],
        "device",
    ),
    (
        "device_screenshot",
        [
            "Take a screenshot of",
            "Taking a screenshot of",
            "Took a screenshot of",
            "the device",
        ],
        "device",
    ),
    (
        "device_close",
        ["Close", "Closing", "Closed", "a device"],
        "device",
    ),
    (
        "run_scheduled_task_now",
        ["Run", "Running", "Requested a run of", "a scheduled task"],
        "schedule-run",
    ),
    (
        "t3_queue",
        ["Manage", "Managing", "Managed", "queued messages"],
        "queue-edit",
    ),
    (
        "t3_pending_request",
        ["Handle", "Handling", "Handled", "pending questions"],
        "question-respond",
    ),
    (
        "t3_workflow",
        ["Use", "Using", "Used", "workflow runs"],
        "thread-send",
    ),
    (
        "t3_submit_output",
        ["Submit", "Submitting", "Submitted", "the result"],
        "thread-send",
    ),
    (
        "t3_queue_list",
        ["List", "Listing", "Listed", "queued messages"],
        "queue-list",
    ),
    (
        "t3_queue_read",
        ["Read", "Reading", "Read", "a queued message"],
        "queue-read",
    ),
    (
        "t3_queue_edit",
        ["Edit", "Editing", "Edited", "a queued message"],
        "queue-edit",
    ),
    (
        "t3_queue_cancel",
        [
            "Cancel",
            "Canceling",
            "Requested cancellation of",
            "a queued run",
        ],
        "queue-cancel",
    ),
    (
        "t3_queue_reorder",
        ["Reorder", "Reordering", "Reordered", "a queued run"],
        "queue-reorder",
    ),
    (
        "t3_queue_promote_to_steer",
        [
            "Steer with",
            "Steering with",
            "Requested steering with",
            "a queued message",
        ],
        "queue-steer",
    ),
    (
        "t3_pending_request_list",
        ["List", "Listing", "Listed", "pending questions"],
        "question-list",
    ),
    (
        "t3_pending_request_read",
        ["Read", "Reading", "Read", "pending questions"],
        "question-read",
    ),
    (
        "t3_pending_request_respond",
        ["Answer", "Answering", "Answered", "pending questions"],
        "question-respond",
    ),
    (
        "t3_thread_configuration",
        ["Read", "Reading", "Read", "thread configuration"],
        "thread-configuration",
    ),
    (
        "t3_thread_configure",
        ["Use", "Using", "Used", "thread model settings"],
        "thread-configure",
    ),
    (
        "t3_thread_transfer",
        ["Use", "Using", "Used", "thread transfers"],
        "thread-fork",
    ),
    (
        "t3_thread_fork",
        ["Fork", "Forking", "Requested a fork of", "this thread"],
        "thread-fork",
    ),
    (
        "t3_thread_merge_back",
        ["Merge", "Merging", "Requested a merge of", "thread context"],
        "thread-merge",
    ),
    (
        "t3_thread_search",
        ["Search", "Searching", "Searched", "thread content"],
        "thread-search",
    ),
    (
        "t3_thread_transfers",
        ["Read", "Reading", "Read", "thread transfers"],
        "thread-transfers",
    ),
    (
        "t3_thread_organize",
        ["Organize", "Organizing", "Organized", "a thread"],
        "thread-organize",
    ),
    (
        "t3_thread_update",
        ["Update", "Updating", "Updated", "thread metadata"],
        "thread-update",
    ),
    (
        "t3_worktree_list",
        ["List", "Listing", "Listed", "workspace branches"],
        "worktree-list",
    ),
    (
        "t3_preview_list",
        ["List", "Listing", "Listed", "preview tabs"],
        "browser",
    ),
    (
        "t3_preview_close",
        ["Close", "Closing", "Closed", "a preview tab"],
        "browser",
    ),
    (
        "t3_environment_read",
        ["Read", "Reading", "Read", "environment preferences"],
        "environment-read",
    ),
    (
        "t3_environment_links",
        ["List", "Listing", "Listed", "linked environments"],
        "environment-links",
    ),
    (
        "t3_environment_link",
        [
            "Ask to link",
            "Asking to link",
            "Asked to link",
            "an environment",
        ],
        "environment-link",
    ),
    (
        "t3_environment_unlink",
        ["Forget", "Forgetting", "Forgot", "a linked environment"],
        "environment-unlink",
    ),
    (
        "t3_environment_preferences_update",
        ["Update", "Updating", "Updated", "environment preferences"],
        "environment-update",
    ),
    (
        "t3_theme_read",
        ["Read", "Reading", "Read", "themes"],
        "theme-read",
    ),
    (
        "t3_theme_set",
        ["Set", "Setting", "Set", "the theme"],
        "theme-set",
    ),
    (
        "t3_thread_launch",
        ["Launch", "Launching", "Launched", "a project thread"],
        "thread-create",
    ),
    (
        "t3_project_list",
        ["List", "Listing", "Listed", "projects"],
        "project-list",
    ),
    (
        "t3_project_read",
        ["Read", "Reading", "Read", "a project"],
        "project-read",
    ),
    (
        "t3_project_create",
        ["Register", "Registering", "Registered", "a project"],
        "project-create",
    ),
    (
        "t3_project_update",
        ["Update", "Updating", "Updated", "a project"],
        "project-update",
    ),
    (
        "t3_project_delete",
        ["Delete", "Deleting", "Deleted", "a project"],
        "project-delete",
    ),
    (
        "t3_project_clone",
        ["Clone", "Cloning", "Cloned", "a repository"],
        "project-clone",
    ),
    (
        "t3_attachment_prepare_upload",
        ["Prepare", "Preparing", "Prepared", "an attachment upload"],
        "attachment-prepare",
    ),
    (
        "t3_attachment_discard",
        ["Discard", "Discarding", "Discarded", "a pending attachment"],
        "attachment-discard",
    ),
    (
        "t3_thread_send_attachments",
        ["Send", "Sending", "Sent", "attachments"],
        "attachment-send",
    ),
    (
        "html_preview",
        ["Preview", "Previewing", "Previewed", "an HTML page"],
        "html-preview",
    ),
    (
        "html_render",
        ["Render", "Rendering", "Rendered", "an HTML page"],
        "html-render",
    ),
    (
        "send_to_user",
        ["Send", "Sending", "Sent", "a message"],
        "send-to-user",
    ),
];

/// Codex registers "t3-code-direct" for T3 tools kept out of Code Mode.
const T3_SERVER_ALIASES: &[&str] = &[
    "t3-code",
    "t3_code",
    "t3code",
    "t3-code-direct",
    "t3_code_direct",
];

fn t3_tool_by_id(id: &str) -> Option<&'static T3Tool> {
    T3_TOOLS.iter().find(|(name, ..)| *name == id)
}

/// The T3 tool a provider's tool name means (`parseT3McpToolName`): `mcp__t3-code__delegate_task`,
/// `t3-code.delegate_task`, `t3_code__delegate_task`, or the bare name.
fn t3_tool_id(tool_name: &str) -> Option<&'static str> {
    let label = tool_name.trim();
    let candidate = if let Some(rest) = strip_prefix_ci(label, "mcp__") {
        let (server, tool) = rest.split_once("__")?;
        if !T3_SERVER_ALIASES.contains(&server.to_ascii_lowercase().as_str()) {
            return None;
        }
        tool
    } else if let Some(tool) = T3_SERVER_ALIASES.iter().find_map(|alias| {
        let rest = strip_prefix_ci(label, alias)?;
        ["__", ".", ":", "/"]
            .iter()
            .find_map(|sep| rest.strip_prefix(sep))
    }) {
        tool
    } else {
        label
    };
    t3_tool_by_id(candidate).map(|(id, ..)| *id)
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// The T3 tool a call is, resolving tools that take an `action` to the tool the action replaced
/// (`resolveT3McpToolDefinition`).
fn t3_tool(tool_name: &str, input: &Value) -> Option<&'static T3Tool> {
    let id = t3_tool_id(tool_name)?;
    let action = input.get("action").and_then(Value::as_str);
    let by_action = action.and_then(|action| {
        let replaced = match id {
            "preview_act" => format!("preview_{action}"),
            "t3_queue" => format!("t3_queue_{action}"),
            "t3_pending_request" => format!("t3_pending_request_{action}"),
            "t3_thread_transfer" => match action {
                "fork" => "t3_thread_fork".to_owned(),
                "merge_back" => "t3_thread_merge_back".to_owned(),
                "status" => "t3_thread_transfers".to_owned(),
                _ => return None,
            },
            _ => return None,
        };
        t3_tool_by_id(&replaced)
    });
    by_action.or_else(|| t3_tool_by_id(id))
}

/// The summary action of a T3 tool call (`resolveT3McpSummaryAction`).
fn t3_summary_action(tool_name: &str, input: &Value) -> Option<&'static str> {
    let (_, _, action) = t3_tool(tool_name, input)?;
    let fields = input.as_object();
    Some(match t3_tool_id(tool_name) {
        Some("t3_thread_configure") if fields.is_some() => {
            if input.get("modelSelection").is_none() {
                "thread-configuration"
            } else {
                "thread-configure"
            }
        }
        Some("schedule_task") if fields.is_some() => {
            if input.get("scheduledTaskId").is_none() {
                "schedule-create"
            } else {
                "schedule-update"
            }
        }
        _ => action,
    })
}

/// Whether the call is T3's `delegate_task`.
pub fn is_delegate(call: &ToolCallKind) -> bool {
    matches!(call, ToolCallKind::Dynamic { tool_name, input, .. }
        if t3_summary_action(tool_name, input) == Some("delegate"))
}

/// The task id a `delegate_task` call reported, if it did.
pub fn delegated_task_id(call: &ToolCallKind) -> Option<String> {
    let ToolCallKind::Dynamic { output, .. } = call else {
        return None;
    };
    let result = read_result(output.as_ref()?, 0);
    if result.failed {
        return None;
    }
    text_field(result.data.as_ref()?, "taskId")
}

/// The thread a `t3_thread_read` call reads.
pub fn thread_read_target(call: &ToolCallKind) -> Option<String> {
    let ToolCallKind::Dynamic {
        tool_name, input, ..
    } = call
    else {
        return None;
    };
    if t3_summary_action(tool_name, input) != Some("thread-read") {
        return None;
    }
    text_field(input, "threadId")
}

// ---- MCP results -----------------------------------------------------------------------------

struct ToolResult {
    data: Option<Value>,
    failed: bool,
}

/// What an MCP tool returned, through its content blocks and JSON-in-text (`readResult`).
fn read_result(value: &Value, depth: u32) -> ToolResult {
    if depth > 4 {
        return ToolResult {
            data: None,
            failed: false,
        };
    }
    match value {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) => read_result(&parsed, depth + 1),
            Err(_) => ToolResult {
                data: None,
                failed: false,
            },
        },
        Value::Array(blocks) => {
            let mut data = None;
            let mut failed = false;
            for block in blocks {
                let text = block
                    .get("text")
                    .or_else(|| block.get("content").and_then(|c| c.get("text")));
                let Some(text) = text else { continue };
                let text = text.get("text").unwrap_or(text);
                let result = read_result(text, depth + 1);
                data = data.or(result.data);
                failed |= result.failed;
            }
            ToolResult { data, failed }
        }
        Value::Object(record) => {
            let failed = record.get("isError") == Some(&Value::Bool(true))
                || record.get("is_error") == Some(&Value::Bool(true))
                || record
                    .get("_tag")
                    .and_then(Value::as_str)
                    .is_some_and(|tag| tag.ends_with("Error") || tag.ends_with("Failure"))
                || record.get("error").is_some_and(|e| !e.is_null());
            match record
                .get("structuredContent")
                .or_else(|| record.get("content"))
            {
                Some(content) => {
                    let result = read_result(content, depth + 1);
                    ToolResult {
                        data: result.data,
                        failed: failed || result.failed,
                    }
                }
                None => ToolResult {
                    data: Some(value.clone()),
                    failed,
                },
            }
        }
        _ => ToolResult {
            data: None,
            failed: false,
        },
    }
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

/// A call's outcome as a summary counts it: a T3 tool can complete yet report an error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Completed,
    Failed,
    Unfinished,
}

fn outcome(entry: &ToolEntry<'_>) -> Outcome {
    if let ToolCallKind::Dynamic {
        output: Some(output),
        ..
    } = entry.call
        && read_result(output, 0).failed
    {
        return Outcome::Failed;
    }
    match entry.status {
        ToolStatus::Completed => Outcome::Completed,
        ToolStatus::Failed => Outcome::Failed,
        ToolStatus::Running => Outcome::Unfinished,
    }
}

/// Whether a call failed, a T3 tool's error result included.
pub fn failed(entry: &ToolEntry<'_>) -> bool {
    outcome(entry) == Outcome::Failed
}

// ---- actions ---------------------------------------------------------------------------------

/// `toolNameToken`: a bare tool name, folded (`Read_File` → `readfile`); names with a namespace
/// are not native tools.
fn tool_name_token(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.contains("__") || name.contains(['.', '/']) {
        return None;
    }
    Some(
        name.chars()
            .filter(|c| !matches!(c, '_' | ' ' | '-'))
            .flat_map(char::to_lowercase)
            .collect(),
    )
}

/// The step a call counts as (`toolGroupAction` with `classifyToolActivity`).
pub fn action(call: &ToolCallKind) -> Action {
    match call {
        ToolCallKind::Command { .. } => Action::Command,
        ToolCallKind::FileChange { .. } => Action::Edit,
        ToolCallKind::FileSearch { .. } => Action::CodeSearch,
        ToolCallKind::WebSearch { .. } => Action::Search,
        ToolCallKind::Dynamic {
            tool_name, input, ..
        } => {
            if let Some(action) = t3_summary_action(tool_name, input) {
                return Action::T3(action);
            }
            match tool_name_token(tool_name).as_deref() {
                Some("find" | "grep" | "glob" | "rg" | "ls") => Action::CodeSearch,
                Some("terminal" | "bash" | "shell") => Action::Command,
                Some("read" | "readfile") => Action::Read,
                _ => Action::Other,
            }
        }
        ToolCallKind::Other => Action::Other,
    }
}

const PATH_KEYS: &[&str] = &[
    "path",
    "filePath",
    "file_path",
    "relativePath",
    "filename",
    "fileName",
    "newPath",
    "oldPath",
];

/// The file paths a tool's input names (`collectToolFilePaths`), at most eight.
fn collect_paths(value: &Value, paths: &mut Vec<String>, depth: u32) {
    if depth > 4 || paths.len() >= 8 {
        return;
    }
    match value {
        Value::Array(entries) => {
            for entry in entries {
                collect_paths(entry, paths, depth + 1);
            }
        }
        Value::Object(record) => {
            for key in PATH_KEYS {
                let Some(path) = record.get(*key).and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if !path.is_empty() && !paths.iter().any(|p| p == path) && paths.len() < 8 {
                    paths.push(path.to_owned());
                }
            }
            for nested in [
                "locations",
                "item",
                "input",
                "result",
                "rawInput",
                "data",
                "changes",
            ] {
                if let Some(value) = record.get(nested) {
                    collect_paths(value, paths, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// The files a read or an edit touched.
fn files(call: &ToolCallKind) -> Vec<String> {
    match call {
        ToolCallKind::FileChange { path } => vec![path.clone()],
        ToolCallKind::Dynamic { input, .. } => {
            let mut paths = Vec::new();
            collect_paths(input, &mut paths, 0);
            paths
        }
        _ => Vec::new(),
    }
}

/// `path` relative to the workspace when it is inside it (`formatWorkspaceRelativePath`).
fn workspace_relative(path: &str, root: Option<&str>) -> String {
    let path = path.trim();
    if let Some(root) = root.map(|r| r.trim_end_matches('/'))
        && !root.is_empty()
        && let Some(rest) = path.strip_prefix(root)
        && let Some(rest) = rest.strip_prefix('/')
        && !rest.is_empty()
    {
        return rest.to_owned();
    }
    path.to_owned()
}

// ---- summaries -------------------------------------------------------------------------------

fn plural(count: usize, one: &str, other: &str) -> String {
    let template = if count == 1 { one } else { other };
    template.replace("{n}", &count.to_string())
}

/// The clause for `count` steps of a non-T3 action (`toolGroupActionLabel`).
fn action_label(action: Action, count: usize) -> String {
    let (one, other) = match action {
        Action::Read => ("Read {n} file", "Read {n} files"),
        Action::Edit => ("Changed {n} file", "Changed {n} files"),
        Action::Command => ("Ran {n} command", "Ran {n} commands"),
        Action::Search => ("Searched the web {n} time", "Searched the web {n} times"),
        Action::CodeSearch => ("Searched code {n} time", "Searched code {n} times"),
        Action::Other | Action::T3(_) => ("Used {n} tool", "Used {n} tools"),
    };
    plural(count, one, other)
}

/// How a T3 summary counts calls.
#[derive(Clone, Copy)]
enum Count {
    /// Every call.
    Calls,
    /// Distinct values of a field (in the result, else the input); calls without one count apiece.
    Entities(&'static str),
    /// Distinct threads, a call without one counting once.
    Threads,
    /// Distinct projects.
    Projects,
}

/// `(done one, done other, tried one, tried other, count)` per T3 summary action
/// (`summarizeT3ToolCalls`).
fn t3_summary(
    action: &str,
) -> (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Count,
) {
    use Count::*;
    match action {
        "delegate" => (
            "Delegated {n} task",
            "Delegated {n} tasks",
            "Tried to delegate {n} task",
            "Tried to delegate {n} tasks",
            Entities("taskId"),
        ),
        "thread-interrupt" => (
            "Requested interrupts for {n} thread",
            "Requested interrupts for {n} threads",
            "Tried to interrupt {n} thread",
            "Tried to interrupt {n} threads",
            Threads,
        ),
        "workflow-stop" => (
            "Requested stops for {n} workflow",
            "Requested stops for {n} workflows",
            "Tried to stop {n} workflow",
            "Tried to stop {n} workflows",
            Entities("subagentId"),
        ),
        "task-cancel" => (
            "Requested cancellation of {n} task",
            "Requested cancellation of {n} tasks",
            "Tried to cancel {n} task",
            "Tried to cancel {n} tasks",
            Entities("taskId"),
        ),
        "schedule-create" => (
            "Scheduled {n} task",
            "Scheduled {n} tasks",
            "Tried to schedule {n} task",
            "Tried to schedule {n} tasks",
            Entities("scheduledTaskId"),
        ),
        "schedule-update" => (
            "Updated {n} scheduled task",
            "Updated {n} scheduled tasks",
            "Tried to update {n} scheduled task",
            "Tried to update {n} scheduled tasks",
            Entities("scheduledTaskId"),
        ),
        "schedule-delete" => (
            "Requested deletion of {n} scheduled task",
            "Requested deletion of {n} scheduled tasks",
            "Tried to delete {n} scheduled task",
            "Tried to delete {n} scheduled tasks",
            Entities("scheduledTaskId"),
        ),
        "schedule-run" => (
            "Requested {n} scheduled task run",
            "Requested {n} scheduled task runs",
            "Tried to request {n} scheduled task run",
            "Tried to request {n} scheduled task runs",
            Calls,
        ),
        "thread-fork" => (
            "Requested {n} thread fork",
            "Requested {n} thread forks",
            "Tried to request {n} thread fork",
            "Tried to request {n} thread forks",
            Calls,
        ),
        "thread-merge" => (
            "Requested {n} context merge",
            "Requested {n} context merges",
            "Tried to request {n} context merge",
            "Tried to request {n} context merges",
            Calls,
        ),
        "thread-update" => (
            "Updated {n} thread",
            "Updated {n} threads",
            "Tried to update {n} thread",
            "Tried to update {n} threads",
            Threads,
        ),
        "queue-read" => (
            "Read {n} queued message",
            "Read {n} queued messages",
            "Tried to read {n} queued message",
            "Tried to read {n} queued messages",
            Entities("queuedRunId"),
        ),
        "queue-edit" => (
            "Edited {n} queued message",
            "Edited {n} queued messages",
            "Tried to edit {n} queued message",
            "Tried to edit {n} queued messages",
            Entities("queuedRunId"),
        ),
        "queue-cancel" => (
            "Requested cancellation of {n} queued run",
            "Requested cancellation of {n} queued runs",
            "Tried to cancel {n} queued run",
            "Tried to cancel {n} queued runs",
            Entities("queuedRunId"),
        ),
        "queue-reorder" => (
            "Reordered {n} queued run",
            "Reordered {n} queued runs",
            "Tried to reorder {n} queued run",
            "Tried to reorder {n} queued runs",
            Entities("queuedRunId"),
        ),
        "queue-steer" => (
            "Requested steering with {n} queued message",
            "Requested steering with {n} queued messages",
            "Tried to steer with {n} queued message",
            "Tried to steer with {n} queued messages",
            Entities("queuedRunId"),
        ),
        "question-read" => (
            "Read {n} pending question request",
            "Read {n} pending question requests",
            "Tried to read {n} pending question request",
            "Tried to read {n} pending question requests",
            Entities("requestId"),
        ),
        "question-respond" => (
            "Answered {n} pending question request",
            "Answered {n} pending question requests",
            "Tried to answer {n} pending question request",
            "Tried to answer {n} pending question requests",
            Entities("requestId"),
        ),
        "secret-request" => (
            "Asked for {n} secret",
            "Asked for {n} secrets",
            "Tried to ask for {n} secret",
            "Tried to ask for {n} secrets",
            Calls,
        ),
        "worktree-handoff" => (
            "Handed off to {n} worktree",
            "Handed off to {n} worktrees",
            "Tried to hand off to {n} worktree",
            "Tried to hand off to {n} worktrees",
            Entities("worktreePath"),
        ),
        "project-read" => (
            "Read {n} project",
            "Read {n} projects",
            "Tried to read {n} project",
            "Tried to read {n} projects",
            Projects,
        ),
        "project-create" => (
            "Registered {n} project",
            "Registered {n} projects",
            "Tried to register {n} project",
            "Tried to register {n} projects",
            Projects,
        ),
        "project-update" => (
            "Updated {n} project",
            "Updated {n} projects",
            "Tried to update {n} project",
            "Tried to update {n} projects",
            Projects,
        ),
        "project-delete" => (
            "Deleted {n} project",
            "Deleted {n} projects",
            "Tried to delete {n} project",
            "Tried to delete {n} projects",
            Projects,
        ),
        "project-clone" => (
            "Cloned {n} repository",
            "Cloned {n} repositories",
            "Tried to clone {n} repository",
            "Tried to clone {n} repositories",
            Entities("cwd"),
        ),
        "environment-link" => (
            "Asked to link {n} environment",
            "Asked to link {n} environments",
            "Tried to ask to link {n} environment",
            "Tried to ask to link {n} environments",
            Calls,
        ),
        "environment-unlink" => (
            "Forgot {n} linked environment",
            "Forgot {n} linked environments",
            "Tried to forget {n} linked environment",
            "Tried to forget {n} linked environments",
            Entities("environmentId"),
        ),
        "attachment-prepare" => (
            "Prepared {n} attachment upload",
            "Prepared {n} attachment uploads",
            "Tried to prepare {n} attachment upload",
            "Tried to prepare {n} attachment uploads",
            Entities("attachmentId"),
        ),
        "attachment-discard" => (
            "Discarded {n} pending attachment",
            "Discarded {n} pending attachments",
            "Tried to discard {n} pending attachment",
            "Tried to discard {n} pending attachments",
            Entities("attachmentId"),
        ),
        "attachment-send" => (
            "Sent {n} attachment",
            "Sent {n} attachments",
            "Tried to send {n} attachment",
            "Tried to send {n} attachments",
            Calls,
        ),
        "watch-pr" => (
            "Watching {n} pull request",
            "Watching {n} pull requests",
            "Tried to watch {n} pull request",
            "Tried to watch {n} pull requests",
            Calls,
        ),
        "unwatch-pr" => (
            "Stopped watching {n} pull request",
            "Stopped watching {n} pull requests",
            "Tried to stop watching {n} pull request",
            "Tried to stop watching {n} pull requests",
            Calls,
        ),
        "read-pr-guide" => (
            "Read {n} review guide",
            "Read {n} review guides",
            "Tried to read {n} review guide",
            "Tried to read {n} review guides",
            Calls,
        ),
        "list-issues" => (
            "Listed issues {n} time",
            "Listed issues {n} times",
            "Tried to list issues {n} time",
            "Tried to list issues {n} times",
            Calls,
        ),
        "read-issue" => (
            "Read {n} issue",
            "Read {n} issues",
            "Tried to read {n} issue",
            "Tried to read {n} issues",
            Calls,
        ),
        "create-issue" => (
            "Filed {n} issue",
            "Filed {n} issues",
            "Tried to file {n} issue",
            "Tried to file {n} issues",
            Calls,
        ),
        "comment-issue" => (
            "Commented on {n} issue",
            "Commented on {n} issues",
            "Tried to comment on {n} issue",
            "Tried to comment on {n} issues",
            Calls,
        ),
        "set-issue-state" => (
            "Changed the state of {n} issue",
            "Changed the state of {n} issues",
            "Tried to change the state of {n} issue",
            "Tried to change the state of {n} issues",
            Calls,
        ),
        "link-issue" => (
            "Linked {n} issue",
            "Linked {n} issues",
            "Tried to link {n} issue",
            "Tried to link {n} issues",
            Calls,
        ),
        "unlink-issue" => (
            "Unlinked {n} issue",
            "Unlinked {n} issues",
            "Tried to unlink {n} issue",
            "Tried to unlink {n} issues",
            Calls,
        ),
        "list-thread-issues" => (
            "Checked linked issues",
            "Checked linked issues",
            "Tried to check linked issues",
            "Tried to check linked issues",
            Calls,
        ),
        "html-preview" => (
            "Previewed {n} HTML page",
            "Previewed {n} HTML pages",
            "Tried to preview {n} HTML page",
            "Tried to preview {n} HTML pages",
            Calls,
        ),
        "html-render" => (
            "Rendered {n} HTML page",
            "Rendered {n} HTML pages",
            "Tried to render {n} HTML page",
            "Tried to render {n} HTML pages",
            Calls,
        ),
        "send-to-user" | "thread-send" => (
            "Sent {n} message",
            "Sent {n} messages",
            "Tried to send {n} message",
            "Tried to send {n} messages",
            Calls,
        ),
        "thread-list" => (
            "Listed threads {n} time",
            "Listed threads {n} times",
            "Tried to list threads {n} time",
            "Tried to list threads {n} times",
            Calls,
        ),
        "task-status" => (
            "Checked task status {n} time",
            "Checked task status {n} times",
            "Tried to check task status {n} time",
            "Tried to check task status {n} times",
            Calls,
        ),
        "background-wait" => (
            "Updated background waits {n} time",
            "Updated background waits {n} times",
            "Tried to update background waits {n} time",
            "Tried to update background waits {n} times",
            Calls,
        ),
        "schedule-list" => (
            "Listed scheduled tasks {n} time",
            "Listed scheduled tasks {n} times",
            "Tried to list scheduled tasks {n} time",
            "Tried to list scheduled tasks {n} times",
            Calls,
        ),
        "thread-configuration" => (
            "Checked thread configuration {n} time",
            "Checked thread configuration {n} times",
            "Tried to check thread configuration {n} time",
            "Tried to check thread configuration {n} times",
            Calls,
        ),
        "thread-configure" => (
            "Set thread model {n} time",
            "Set thread model {n} times",
            "Tried to set thread model {n} time",
            "Tried to set thread model {n} times",
            Calls,
        ),
        "thread-search" => (
            "Searched threads {n} time",
            "Searched threads {n} times",
            "Tried to search threads {n} time",
            "Tried to search threads {n} times",
            Calls,
        ),
        "thread-transfers" => (
            "Checked thread transfers {n} time",
            "Checked thread transfers {n} times",
            "Tried to check thread transfers {n} time",
            "Tried to check thread transfers {n} times",
            Calls,
        ),
        "thread-organize" => (
            "Organized threads {n} time",
            "Organized threads {n} times",
            "Tried to organize threads {n} time",
            "Tried to organize threads {n} times",
            Calls,
        ),
        "queue-list" => (
            "Listed queued messages {n} time",
            "Listed queued messages {n} times",
            "Tried to list queued messages {n} time",
            "Tried to list queued messages {n} times",
            Calls,
        ),
        "question-list" => (
            "Listed pending questions {n} time",
            "Listed pending questions {n} times",
            "Tried to list pending questions {n} time",
            "Tried to list pending questions {n} times",
            Calls,
        ),
        "worktree-list" => (
            "Listed workspace branches {n} time",
            "Listed workspace branches {n} times",
            "Tried to list workspace branches {n} time",
            "Tried to list workspace branches {n} times",
            Calls,
        ),
        "worktree-status" => (
            "Checked worktree status {n} time",
            "Checked worktree status {n} times",
            "Tried to check worktree status {n} time",
            "Tried to check worktree status {n} times",
            Calls,
        ),
        "project-list" => (
            "Listed projects {n} time",
            "Listed projects {n} times",
            "Tried to list projects {n} time",
            "Tried to list projects {n} times",
            Calls,
        ),
        "environment-read" => (
            "Checked environment preferences {n} time",
            "Checked environment preferences {n} times",
            "Tried to check environment preferences {n} time",
            "Tried to check environment preferences {n} times",
            Calls,
        ),
        "environment-update" => (
            "Updated environment preferences {n} time",
            "Updated environment preferences {n} times",
            "Tried to update environment preferences {n} time",
            "Tried to update environment preferences {n} times",
            Calls,
        ),
        "theme-read" => (
            "Checked themes {n} time",
            "Checked themes {n} times",
            "Tried to check themes {n} time",
            "Tried to check themes {n} times",
            Calls,
        ),
        "theme-set" => (
            "Set the theme {n} time",
            "Set the theme {n} times",
            "Tried to set the theme {n} time",
            "Tried to set the theme {n} times",
            Calls,
        ),
        "environment-links" => (
            "Listed linked environments {n} time",
            "Listed linked environments {n} times",
            "Tried to list linked environments {n} time",
            "Tried to list linked environments {n} times",
            Calls,
        ),
        "browser" => (
            "Used browser {n} time",
            "Used browser {n} times",
            "Tried to use browser {n} time",
            "Tried to use browser {n} times",
            Calls,
        ),
        "device" => (
            "Used device controls {n} time",
            "Used device controls {n} times",
            "Tried to use device controls {n} time",
            "Tried to use device controls {n} times",
            Calls,
        ),
        "capabilities" => (
            "Checked orchestration capabilities {n} time",
            "Checked orchestration capabilities {n} times",
            "Tried to check orchestration capabilities {n} time",
            "Tried to check orchestration capabilities {n} times",
            Calls,
        ),
        "thread-read" => (
            "Read {n} thread",
            "Read {n} threads",
            "Tried to read {n} thread",
            "Tried to read {n} threads",
            Threads,
        ),
        "thread-wait" => (
            "Waited on {n} thread",
            "Waited on {n} threads",
            "Tried to wait on {n} thread",
            "Tried to wait on {n} threads",
            Threads,
        ),
        "thread-create" => (
            "Created {n} thread",
            "Created {n} threads",
            "Requested thread creation {n} time",
            "Requested thread creation {n} times",
            Calls,
        ),
        "link-pr" => (
            "Linked pull requests",
            "Linked pull requests",
            "Tried to link pull requests",
            "Tried to link pull requests",
            Calls,
        ),
        "unlink-pr" => (
            "Unlinked pull requests",
            "Unlinked pull requests",
            "Tried to unlink pull requests",
            "Tried to unlink pull requests",
            Calls,
        ),
        "list-prs" => (
            "Checked linked pull requests",
            "Checked linked pull requests",
            "Tried to check linked pull requests",
            "Tried to check linked pull requests",
            Calls,
        ),
        "write-pr-guides" => (
            "Started writing review guides",
            "Started writing review guides",
            "Tried to start writing review guides",
            "Tried to start writing review guides",
            Calls,
        ),
        "read-pr" => (
            "Read {n} pull request",
            "Read {n} pull requests",
            "Tried to read {n} pull request",
            "Tried to read {n} pull requests",
            Calls,
        ),
        "list-repo-prs" => (
            "Listed pull requests {n} time",
            "Listed pull requests {n} times",
            "Tried to list pull requests {n} time",
            "Tried to list pull requests {n} times",
            Calls,
        ),
        "create-pr" => (
            "Opened {n} pull request",
            "Opened {n} pull requests",
            "Tried to open {n} pull request",
            "Tried to open {n} pull requests",
            Calls,
        ),
        "update-pr" => (
            "Updated {n} pull request",
            "Updated {n} pull requests",
            "Tried to update {n} pull request",
            "Tried to update {n} pull requests",
            Calls,
        ),
        "respond-pr" => (
            "Responded on pull requests {n} time",
            "Responded on pull requests {n} times",
            "Tried to respond on pull requests {n} time",
            "Tried to respond on pull requests {n} times",
            Calls,
        ),
        "merge-pr" => (
            "Merged {n} pull request",
            "Merged {n} pull requests",
            "Tried to merge {n} pull request",
            "Tried to merge {n} pull requests",
            Calls,
        ),
        "ci-logs" => (
            "Read CI logs {n} time",
            "Read CI logs {n} times",
            "Tried to read CI logs {n} time",
            "Tried to read CI logs {n} times",
            Calls,
        ),
        "ci-rerun" => (
            "Re-ran CI {n} time",
            "Re-ran CI {n} times",
            "Tried to re-run CI {n} time",
            "Tried to re-run CI {n} times",
            Calls,
        ),
        "review-pr" => (
            "Reviewed {n} pull request",
            "Reviewed {n} pull requests",
            "Tried to review {n} pull request",
            "Tried to review {n} pull requests",
            Calls,
        ),
        _ => (
            "Used {n} tool",
            "Used {n} tools",
            "Tried to use {n} tool",
            "Tried to use {n} tools",
            Calls,
        ),
    }
}

/// The clause for a group of calls to T3 tools with one summary action.
fn t3_label(action: &str, entries: &[&ToolEntry<'_>]) -> String {
    let (done_one, done_other, tried_one, tried_other, count) = t3_summary(action);
    let completed: Vec<&&ToolEntry<'_>> = entries
        .iter()
        .filter(|e| outcome(e) == Outcome::Completed)
        .collect();
    let done = !completed.is_empty();
    let selected: Vec<&ToolEntry<'_>> = if done {
        completed.into_iter().copied().collect()
    } else {
        entries.to_vec()
    };
    let field = |entry: &ToolEntry<'_>, keys: &[&str]| -> Option<String> {
        let ToolCallKind::Dynamic { input, output, .. } = entry.call else {
            return None;
        };
        let output = output
            .as_ref()
            .and_then(|o| read_result(o, 0).data)
            .unwrap_or(Value::Null);
        keys.iter()
            .find_map(|key| text_field(&output, key))
            .or_else(|| text_field(input, keys[keys.len() - 1]))
    };
    let distinct = |ids: Vec<Option<String>>, missing_apiece: bool| -> usize {
        let mut seen: Vec<Option<String>> = Vec::new();
        let mut missing = 0;
        for id in ids {
            if id.is_none() && missing_apiece {
                missing += 1;
            } else if !seen.contains(&id) {
                seen.push(id);
            }
        }
        seen.len() + missing
    };
    let n = match count {
        Count::Calls => selected.len(),
        Count::Entities(key) => distinct(selected.iter().map(|e| field(e, &[key])).collect(), true),
        Count::Threads => distinct(
            selected.iter().map(|e| field(e, &["threadId"])).collect(),
            action == "thread-update" || action == "thread-interrupt",
        ),
        Count::Projects => distinct(
            selected
                .iter()
                .map(|e| field(e, &["id", "projectId"]))
                .collect(),
            true,
        ),
    };
    if done {
        plural(n, done_one, done_other)
    } else {
        plural(n, tried_one, tried_other)
    }
}

/// How early a clause goes in a summary: changes first, routine reads next, anything else last
/// (`summaryActionPriority`).
fn priority(action: Action) -> u8 {
    match action {
        Action::Command | Action::Edit => 0,
        Action::T3(
            "delegate" | "task-cancel" | "thread-create" | "thread-send" | "thread-interrupt"
            | "workflow-stop" | "background-wait" | "schedule-create" | "schedule-update"
            | "schedule-delete" | "schedule-run" | "thread-configure" | "thread-fork"
            | "thread-merge" | "thread-organize" | "thread-update" | "queue-edit" | "queue-cancel"
            | "queue-reorder" | "queue-steer" | "question-respond" | "worktree-handoff"
            | "project-create" | "project-update" | "project-delete" | "project-clone"
            | "environment-update" | "theme-set" | "attachment-prepare" | "attachment-discard"
            | "attachment-send",
        ) => 0,
        Action::Other => 2,
        _ => 1,
    }
}

/// "a", "a and b", "a, b, and c" (`joinClauses`).
fn join_clauses(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// A group's one-line summary: "Ran 5 commands and changed 1 file" (`summarizeToolGroup`).
pub fn summarize(entries: &[ToolEntry<'_>]) -> String {
    // Clauses in order of first appearance, keyed by action.
    let mut groups: Vec<(Action, Vec<&ToolEntry<'_>>)> = Vec::new();
    for entry in entries {
        let action = action(entry.call);
        match groups.iter_mut().find(|(a, _)| *a == action) {
            Some((_, members)) => members.push(entry),
            None => groups.push((action, vec![entry])),
        }
    }
    let mut summaries: Vec<(usize, u8, usize, String)> = groups
        .iter()
        .enumerate()
        .map(|(index, (action, members))| {
            let label = match action {
                Action::T3(t3) => t3_label(t3, members),
                Action::Edit | Action::Read => {
                    // Distinct files, plus calls that named none.
                    let mut seen: Vec<String> = Vec::new();
                    let mut without = 0;
                    for member in members {
                        let files = files(member.call);
                        if files.is_empty() {
                            without += 1;
                        }
                        for file in files {
                            if !seen.contains(&file) {
                                seen.push(file);
                            }
                        }
                    }
                    action_label(*action, seen.len() + without)
                }
                _ => action_label(*action, members.len()),
            };
            (index, priority(*action), members.len(), label)
        })
        .collect();
    summaries.sort_by_key(|(index, priority, ..)| (*priority, *index));
    let mut selected: Vec<_> = summaries.into_iter().take(2).collect();
    selected.sort_by_key(|(index, ..)| *index);
    let shown: usize = selected.iter().map(|(_, _, count, _)| count).sum();
    let mut labels: Vec<String> = selected.into_iter().map(|(.., label)| label).collect();
    let remaining = entries.len().saturating_sub(shown);
    if remaining > 0 {
        labels.push(plural(
            remaining,
            "Performed {n} other action",
            "Performed {n} other actions",
        ));
    }
    let labels: Vec<String> = labels
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            if index == 0 {
                label
            } else {
                lower_first(&label)
            }
        })
        .collect();
    join_clauses(&labels)
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

// ---- one call's line -------------------------------------------------------------------------

/// A T3 tool's sentence for its status: "Delegated a child task", "Reading a thread".
fn t3_sentence(tool: &T3Tool, status: Outcome) -> String {
    let (_, [action, running, completed, detail], _) = tool;
    match status {
        Outcome::Unfinished => format!("{running} {detail}"),
        Outcome::Completed => format!("{completed} {detail}"),
        Outcome::Failed => format!("Failed to {} {detail}", action.to_lowercase()),
    }
}

/// The text a shell command shows: without a `bash -lc '…'` wrapper (`commandDisplayText`).
pub fn command_display(command: &str) -> String {
    let trimmed = command.trim();
    for shell in ["/bin/zsh", "/bin/bash", "/bin/sh", "zsh", "bash", "sh"] {
        for flag in [" -lc ", " -c "] {
            let Some(rest) = trimmed
                .strip_prefix(shell)
                .and_then(|rest| rest.strip_prefix(flag))
            else {
                continue;
            };
            let rest = rest.trim();
            for quote in ['\'', '"'] {
                if let Some(inner) = rest
                    .strip_prefix(quote)
                    .and_then(|inner| inner.strip_suffix(quote))
                    && !inner.contains(quote)
                {
                    return inner.to_owned();
                }
            }
        }
    }
    trimmed.to_owned()
}

/// The program a command runs, for "Running cargo" (`commandProgramName`, simplified: the first
/// word that is not an environment assignment, without its directory).
fn command_program(command: &str) -> Option<String> {
    let command = command_display(command);
    let word = command
        .split_whitespace()
        .find(|word| !(word.contains('=') && !word.starts_with('=')))?;
    let program = word.rsplit('/').next().unwrap_or(word);
    let program = program.trim_matches(|c| c == '\'' || c == '"');
    (!program.is_empty()).then(|| program.to_owned())
}

/// The line one call shows in an open group or on its own (`workEntryDisplayLabel`).
/// `thread_title` names a thread by id, for `Read thread "…"`.
pub fn entry_label(
    entry: &ToolEntry<'_>,
    root: Option<&str>,
    thread_title: &dyn Fn(&str) -> Option<String>,
) -> String {
    let status = outcome(entry);
    if let ToolCallKind::Dynamic {
        tool_name, input, ..
    } = entry.call
        && let Some(tool) = t3_tool(tool_name, input)
    {
        if let Some(title) = thread_read_target(entry.call).and_then(|id| thread_title(&id)) {
            return match status {
                Outcome::Unfinished => format!("Reading thread “{title}”"),
                Outcome::Completed => format!("Read thread “{title}”"),
                Outcome::Failed => format!("Failed to read thread “{title}”"),
            };
        }
        return t3_sentence(tool, status);
    }
    match entry.call {
        ToolCallKind::Command { command } if !command.trim().is_empty() => command_display(command),
        ToolCallKind::Command { .. } => "Ran command".to_owned(),
        ToolCallKind::FileChange { path } => workspace_relative(path, root),
        ToolCallKind::FileSearch { pattern } if !pattern.trim().is_empty() => {
            format!("Searched {}", pattern.trim())
        }
        ToolCallKind::WebSearch { query } if !query.trim().is_empty() => query.trim().to_owned(),
        ToolCallKind::WebSearch { .. } => "Web search".to_owned(),
        ToolCallKind::Dynamic {
            tool_name, input, ..
        } => {
            match action(entry.call) {
                Action::Read => {
                    let paths = files(entry.call);
                    return match paths.split_first() {
                        Some((first, [])) => format!("Read {}", workspace_relative(first, root)),
                        Some((first, rest)) => format!(
                            "Read {} +{} more",
                            workspace_relative(first, root),
                            rest.len()
                        ),
                        None => "Read file".to_owned(),
                    };
                }
                Action::CodeSearch => {
                    if let Some(label) = search_label(input) {
                        return label;
                    }
                }
                _ => {}
            }
            if let Some(skill) = skill_name(tool_name, input) {
                return format!("Skill {skill}");
            }
            if let Some(path) = files(entry.call).first() {
                return format!("{tool_name} {}", workspace_relative(path, root));
            }
            tool_name.clone()
        }
        _ => "Tool".to_owned(),
    }
}

/// Whether a call loads a skill, through the provider's own skill tool.
pub fn is_skill(call: &ToolCallKind) -> bool {
    matches!(call, ToolCallKind::Dynamic { tool_name, .. } if is_skill_tool(tool_name))
}

fn is_skill_tool(tool_name: &str) -> bool {
    tool_name_token(tool_name).as_deref() == Some("skill")
}

/// The skill a call to a provider's own skill tool loads: Claude names it `skill`, others `name`.
/// T3 shows only the tool's name here.
fn skill_name(tool_name: &str, input: &Value) -> Option<String> {
    if !is_skill_tool(tool_name) {
        return None;
    }
    text_field(input, "skill").or_else(|| text_field(input, "name"))
}

/// "Searched foo in src" (`formatSearchToolLabel`).
fn search_label(input: &Value) -> Option<String> {
    let first = |keys: &[&str]| keys.iter().find_map(|key| text_field(input, key));
    let query = first(&["pattern", "query", "searchTerm", "regex", "grep", "needle"]);
    let glob = first(&[
        "glob",
        "globPattern",
        "glob_pattern",
        "include",
        "filePattern",
        "file_pattern",
    ]);
    let target = first(&[
        "path",
        "target_directory",
        "targetDirectory",
        "directory",
        "cwd",
        "root",
    ])
    .and_then(|path| {
        path.split(['/', '\\'])
            .rfind(|part| !part.is_empty() && *part != ".")
            .map(str::to_owned)
    });
    Some(match (query, glob, target) {
        (Some(query), _, Some(target)) => format!("Searched {query} in {target}"),
        (None, Some(glob), Some(target)) => format!("Searched files {glob} in {target}"),
        (None, Some(glob), None) => format!("Searched files {glob}"),
        (Some(query), _, None) => format!("Searched {query}"),
        (None, None, Some(target)) => format!("Searched in {target}"),
        (None, None, None) => return None,
    })
}

/// The line a running group shows for its latest call (`liveWorkEntryLabel`): "Running cargo".
pub fn live_label(
    entry: &ToolEntry<'_>,
    root: Option<&str>,
    thread_title: &dyn Fn(&str) -> Option<String>,
) -> String {
    if let ToolCallKind::Command { command } = entry.call {
        let program = command_program(command).unwrap_or_else(|| "command".to_owned());
        return format!("Running {program}");
    }
    entry_label(entry, root, thread_title)
}

/// The label a lone call shows when it is not in a group (`singleToolCallLabel`): an edit says
/// "Changed 1 file"; the rest show their own line.
pub fn single_label(
    entry: &ToolEntry<'_>,
    root: Option<&str>,
    thread_title: &dyn Fn(&str) -> Option<String>,
) -> String {
    if action(entry.call) == Action::Edit {
        return summarize(std::slice::from_ref(entry));
    }
    entry_label(entry, root, thread_title)
}
