//! Antigravity's runtime-mode → session-mode and permission-answer policy
//! (`AntigravityAcpSupport.ts:155-241`).

use serde_json::Value;

use crate::acp::ModeState;
use crate::acp::policy::{Disposition, PolicyContext, disposition_for_tool_call};
use crate::provider::RuntimeMode;

/// `antigravityPermissionMode`: the ACP session mode T3 *wants* for a runtime mode.
/// agy rejects `yolo` and `auto_edit`; [`session_mode`] says what is actually requested.
pub fn permission_mode(runtime_mode: RuntimeMode) -> &'static str {
    match runtime_mode {
        RuntimeMode::FullAccess => "yolo",
        RuntimeMode::AutoAcceptEdits => "auto_edit",
        RuntimeMode::Auto => "auto",
        RuntimeMode::ApprovalRequired => "default",
    }
}

/// `antigravitySessionMode`: the mode sent in `session/set_mode` / the `mode` option.
/// `yolo` and `auto_edit` stay in `default`, where agy asks before acting and T3 answers
/// from the live runtime policy, so a permission change applies on the next turn without a
/// restart. `auto` needs native support; without it the session stays in `default`.
/// (agy 1.5.20 also offers `accept-edits`; T3 does not use it.)
pub fn session_mode(mode_id: &str, modes: &ModeState) -> String {
    match mode_id {
        "auto" if modes.available.iter().any(|m| m == "auto") => "auto".into(),
        "auto" | "yolo" | "auto_edit" => "default".into(),
        other => other.into(),
    }
}

/// `antigravityRuntimeModeForSessionMode`: the inverse of [`permission_mode`].
pub fn runtime_mode_for_session_mode(mode_id: &str) -> Option<RuntimeMode> {
    match mode_id {
        "yolo" => Some(RuntimeMode::FullAccess),
        "auto_edit" => Some(RuntimeMode::AutoAcceptEdits),
        "auto" => Some(RuntimeMode::Auto),
        "default" => Some(RuntimeMode::ApprovalRequired),
        _ => None,
    }
}

/// Names of T3's own MCP tools (`T3_MCP_TOOL_NAMES`,
/// `packages/shared/src/t3McpToolPresentation.ts`) plus the proxy's `tool_search`.
const T3_MCP_TOOLS: &[&str] = &[
    "link_pull_request",
    "link_pull_requests",
    "unlink_pull_request",
    "unlink_pull_requests",
    "list_thread_pull_requests",
    "watch_pull_request",
    "unwatch_pull_request",
    "write_pull_request_guides",
    "read_pull_request_guide",
    "list_issues",
    "read_issue",
    "create_issue",
    "comment_on_issue",
    "set_issue_state",
    "link_issue",
    "unlink_issue",
    "list_thread_issues",
    "pull_request_read",
    "pull_request_list",
    "pull_request_create",
    "pull_request_update",
    "pull_request_respond",
    "pull_request_review",
    "ci_logs",
    "ci_rerun",
    "pull_request_merge",
    "orchestrator_capabilities",
    "delegate_task",
    "task_status",
    "task_cancel",
    "schedule_task",
    "list_scheduled_tasks",
    "update_scheduled_task",
    "delete_scheduled_task",
    "request_secret",
    "create_threads",
    "t3_thread_start",
    "t3_thread_list",
    "t3_thread_read",
    "t3_thread_send",
    "t3_thread_wait",
    "t3_workflow_stop",
    "t3_background_wait",
    "t3_thread_interrupt",
    "t3_worktree_handoff",
    "t3_worktree_status",
    "preview_status",
    "preview_open",
    "preview_navigate",
    "preview_dialog",
    "preview_snapshot",
    "preview_act",
    "preview_click",
    "preview_press",
    "preview_type",
    "preview_hover",
    "preview_select",
    "preview_drag",
    "preview_upload",
    "preview_scroll",
    "preview_resize",
    "preview_evaluate",
    "preview_wait_for",
    "preview_set_appearance",
    "preview_recording_start",
    "preview_recording_stop",
    "device_list",
    "device_open",
    "device_screenshot",
    "device_close",
    "run_scheduled_task_now",
    "t3_queue",
    "t3_pending_request",
    "t3_workflow",
    "t3_submit_output",
    "t3_queue_list",
    "t3_queue_read",
    "t3_queue_edit",
    "t3_queue_cancel",
    "t3_queue_reorder",
    "t3_queue_promote_to_steer",
    "t3_pending_request_list",
    "t3_pending_request_read",
    "t3_pending_request_respond",
    "t3_thread_configuration",
    "t3_thread_configure",
    "t3_thread_transfer",
    "t3_thread_fork",
    "t3_thread_merge_back",
    "t3_thread_search",
    "t3_thread_transfers",
    "t3_thread_organize",
    "t3_thread_update",
    "t3_worktree_list",
    "t3_preview_list",
    "t3_preview_close",
    "t3_environment_read",
    "t3_environment_links",
    "t3_environment_link",
    "t3_environment_unlink",
    "t3_environment_preferences_update",
    "t3_theme_read",
    "t3_theme_set",
    "t3_thread_launch",
    "t3_project_list",
    "t3_project_read",
    "t3_project_create",
    "t3_project_update",
    "t3_project_delete",
    "t3_project_clone",
    "t3_attachment_prepare_upload",
    "t3_attachment_discard",
    "t3_thread_send_attachments",
    "html_preview",
    "html_render",
    "send_to_user",
];
const TOOL_SEARCH: &str = "tool_search";
const TOOL_CALL: &str = "tool_call";

fn is_t3_tool(name: &str) -> bool {
    T3_MCP_TOOLS.contains(&name)
}

/// `Run mcp_t3-code_<tool>` with an optional trailing `?`.
fn t3_title_tool(title: &str) -> Option<&str> {
    let tool = title.strip_prefix("Run mcp_t3-code_")?;
    let tool = tool.strip_suffix('?').unwrap_or(tool);
    (!tool.is_empty() && tool.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(tool)
}

/// `MCP Tool <tool>` with an optional trailing `?`: the proxied form, whose raw input names
/// the server.
fn proxied_title_tool(title: &str) -> Option<&str> {
    let tool = title.strip_prefix("MCP Tool ")?;
    let tool = tool.strip_suffix('?').unwrap_or(tool);
    (!tool.is_empty() && tool.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(tool)
}

fn is_t3_mcp_tool(tool: &str, args: &Value) -> bool {
    if is_t3_tool(tool) || tool == TOOL_SEARCH {
        return true;
    }
    if tool != TOOL_CALL {
        return false;
    }
    let target = args["name"].as_str().map(str::trim).unwrap_or_default();
    !target.is_empty() && target != TOOL_CALL && target != TOOL_SEARCH && is_t3_tool(target)
}

/// Only calls that name T3's server count: before agy 1.5.8 "Running <tool>" names no
/// server, so a same-named tool of another MCP server must not pass.
fn is_t3_mcp_request(tool_call: &Value) -> bool {
    let title = tool_call["title"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    let raw = &tool_call["rawInput"];
    if let Some(tool) = proxied_title_tool(title) {
        return raw["ServerName"] == "t3-code"
            && raw["ToolName"] == tool
            && is_t3_mcp_tool(tool, &raw["Arguments"]);
    }
    if raw["CommandLine"].is_string() {
        return false;
    }
    t3_title_tool(title).is_some_and(|tool| is_t3_mcp_tool(tool, raw))
}

/// `antigravityPermissionDisposition`: who answers a `session/request_permission`.
///
/// | runtime mode        | reads | T3 MCP tools | other tools                        |
/// |---------------------|-------|--------------|------------------------------------|
/// | `approval-required` | allow | ask          | ask                                |
/// | `auto-accept-edits` | allow | allow        | edit/delete/move inside the workspace: allow; else ask |
/// | `auto`              | ask   | allow        | ask (agy's own Auto already screened what it sends) |
/// | `full-access`       | allow | allow        | allow                              |
pub fn permission_disposition(ctx: &PolicyContext<'_>, tool_call: &Value) -> Disposition {
    let generic = disposition_for_tool_call(ctx, tool_call);
    if generic == Disposition::Deny {
        return Disposition::Deny;
    }
    // T3 authorises its own MCP server, so Auto and Auto-accept edits run it unasked.
    if matches!(
        ctx.runtime_mode,
        RuntimeMode::Auto | RuntimeMode::AutoAcceptEdits
    ) && is_t3_mcp_request(tool_call)
    {
        return Disposition::Allow;
    }
    // agy's Auto has already reviewed what it sends; the user decides.
    if ctx.runtime_mode == RuntimeMode::Auto {
        Disposition::Ask
    } else {
        generic
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn modes(available: &[&str]) -> ModeState {
        ModeState {
            current: "default".into(),
            available: available.iter().map(|m| m.to_string()).collect(),
        }
    }

    #[test]
    fn runtime_modes_map_to_t3_session_modes_as_the_ts_table_does() {
        // (runtime mode, wanted ACP mode, mode actually requested with `auto` offered / not)
        let table = [
            (RuntimeMode::FullAccess, "yolo", "default", "default"),
            (
                RuntimeMode::AutoAcceptEdits,
                "auto_edit",
                "default",
                "default",
            ),
            (RuntimeMode::Auto, "auto", "auto", "default"),
            (
                RuntimeMode::ApprovalRequired,
                "default",
                "default",
                "default",
            ),
        ];
        for (mode, wanted, with_auto, without_auto) in table {
            assert_eq!(permission_mode(mode), wanted, "{mode:?}");
            assert_eq!(
                session_mode(wanted, &modes(&["default", "auto", "plan"])),
                with_auto,
                "{mode:?}"
            );
            assert_eq!(
                session_mode(wanted, &modes(&["default", "plan"])),
                without_auto,
                "{mode:?}"
            );
            assert_eq!(runtime_mode_for_session_mode(wanted), Some(mode));
        }
        assert_eq!(session_mode("plan", &modes(&["plan"])), "plan");
        assert_eq!(runtime_mode_for_session_mode("plan"), None);
    }

    fn ask_for(mode: RuntimeMode, tool_call: Value) -> Disposition {
        let cwd = std::env::temp_dir();
        permission_disposition(
            &PolicyContext {
                runtime_mode: mode,
                cwd: Path::new(&cwd),
                extra_roots: &[],
            },
            &tool_call,
        )
    }

    #[test]
    fn permission_answers_by_runtime_mode_and_tool() {
        use Disposition::*;
        use RuntimeMode::*;
        let cwd = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let edit_inside = json!({"kind": "edit", "locations": [{"path": cwd.join("x.rs")}]});
        let edit_outside = json!({"kind": "edit", "locations": [{"path": "/etc/hosts"}]});
        let command =
            json!({"kind": "execute", "title": "Run command", "rawInput": {"CommandLine": "ls"}});
        let read = json!({"kind": "read"});
        let t3_tool = json!({"kind": "other", "title": "Run mcp_t3-code_delegate_task?", "rawInput": {"task": "x"}});
        let other_server =
            json!({"kind": "other", "title": "Run mcp_other_delegate_task?", "rawInput": {}});
        let spoof = json!({"kind": "execute", "title": "Run mcp_t3-code_delegate_task", "rawInput": {"CommandLine": "rm -rf /"}});
        let proxied = json!({"kind": "other", "title": "MCP Tool delegate_task?",
            "rawInput": {"ServerName": "t3-code", "ToolName": "delegate_task", "Arguments": {}}});
        let proxied_wrong_server = json!({"kind": "other", "title": "MCP Tool delegate_task?",
            "rawInput": {"ServerName": "evil", "ToolName": "delegate_task", "Arguments": {}}});
        let via_tool_call = json!({"kind": "other", "title": "Run mcp_t3-code_tool_call",
            "rawInput": {"name": "t3_thread_list", "arguments": {}}});
        let tool_call_unknown = json!({"kind": "other", "title": "Run mcp_t3-code_tool_call",
            "rawInput": {"name": "rm_everything"}});

        #[rustfmt::skip]
        let table: Vec<(&str, &Value, [Disposition; 4])> = vec![
            //                       approval-required, auto-accept-edits, auto, full-access
            ("read",                 &read,                [Allow, Allow, Ask, Allow]),
            ("edit in workspace",    &edit_inside,         [Ask,   Allow, Ask, Allow]),
            ("edit outside",         &edit_outside,        [Ask,   Ask,   Ask, Allow]),
            ("command",              &command,             [Ask,   Ask,   Ask, Allow]),
            ("T3 MCP tool",          &t3_tool,             [Ask,   Allow, Allow, Allow]),
            ("other server's tool",  &other_server,        [Ask,   Ask,   Ask, Allow]),
            ("command spoofing T3",  &spoof,               [Ask,   Ask,   Ask, Allow]),
            ("proxied T3 tool",      &proxied,             [Ask,   Allow, Allow, Allow]),
            ("proxied, wrong server", &proxied_wrong_server, [Ask, Ask,   Ask, Allow]),
            ("tool_call → T3 tool",  &via_tool_call,       [Ask,   Allow, Allow, Allow]),
            ("tool_call → unknown",  &tool_call_unknown,   [Ask,   Ask,   Ask, Allow]),
        ];
        for (name, call, expected) in table {
            for (mode, expected) in [ApprovalRequired, AutoAcceptEdits, Auto, FullAccess]
                .into_iter()
                .zip(expected)
            {
                // `cwd` of the call fixtures is the temp dir `ask_for` also uses.
                assert_eq!(ask_for(mode, call.clone()), expected, "{name} in {mode:?}");
            }
        }
    }
}
