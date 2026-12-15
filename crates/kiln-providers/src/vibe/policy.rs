//! Vibe's runtime-mode to approval-policy mapping and its permission answers.
//!
//! Vibe enforces its own approval policies (ask, accept-edits, smart-approve,
//! auto-approve; the ids the live vibe-acp 3.2.3 reports as ACP session modes). Kiln
//! requests the policy its runtime mode needs and falls back to the agent's default when
//! the mode is not offered — at session open the reported list can omit smart-approve
//! (it appears once the account's first mode switch returns), so Auto may keep the
//! agent's default there. Whatever still asks is answered by [permission_disposition],
//! which keeps the generic ACP table (reads allowed, workspace edits auto-accepted in
//! auto-accept-edits, everything the runtime mode allows allowed).

use serde_json::Value;

use crate::acp::ModeState;
use crate::acp::policy::{Disposition, PolicyContext, disposition_for_tool_call};
use crate::provider::RuntimeMode;

/// The ACP session mode (Vibe's approval policy) a runtime mode wants.
pub fn approval_policy(runtime_mode: RuntimeMode) -> &'static str {
    match runtime_mode {
        RuntimeMode::ApprovalRequired => "ask",
        RuntimeMode::AutoAcceptEdits => "accept-edits",
        RuntimeMode::Auto => "smart-approve",
        RuntimeMode::FullAccess => "auto-approve",
    }
}

/// The mode requested in session/set_mode and the mode option: the wanted policy when the
/// agent offers it, else None (keep the agent's default; the client answers permissions
/// itself, as the generic table decides).
pub fn session_mode_for(runtime_mode: RuntimeMode, modes: &ModeState) -> Option<String> {
    let wanted = approval_policy(runtime_mode);
    modes
        .available
        .iter()
        .any(|m| m == wanted)
        .then(|| wanted.to_owned())
}

/// The inverse of [approval_policy]: the runtime mode a reported session mode stands for.
pub fn runtime_mode_for_session_mode(mode_id: &str) -> Option<RuntimeMode> {
    match mode_id {
        "ask" => Some(RuntimeMode::ApprovalRequired),
        "accept-edits" => Some(RuntimeMode::AutoAcceptEdits),
        "smart-approve" => Some(RuntimeMode::Auto),
        "auto-approve" => Some(RuntimeMode::FullAccess),
        _ => None,
    }
}

/// Who answers a session/request_permission: the generic ACP table. Vibe has already
/// screened what it sends with its own approval policy (vibe-acp sends only ordinary
/// permission requests), so no flavour overrides are added. In particular the T3 MCP
/// tools of the thread's server are answered exactly as the table decides.
pub fn permission_disposition(ctx: &PolicyContext<'_>, tool_call: &Value) -> Disposition {
    disposition_for_tool_call(ctx, tool_call)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn modes(available: &[&str]) -> ModeState {
        ModeState {
            current: "ask".into(),
            available: available.iter().map(|m| m.to_string()).collect(),
        }
    }

    #[test]
    fn runtime_modes_map_to_vibes_approval_policies_when_offered() {
        let all = modes(&["ask", "accept-edits", "smart-approve", "auto-approve"]);
        let table = [
            (RuntimeMode::ApprovalRequired, "ask"),
            (RuntimeMode::AutoAcceptEdits, "accept-edits"),
            (RuntimeMode::Auto, "smart-approve"),
            (RuntimeMode::FullAccess, "auto-approve"),
        ];
        for (mode, policy) in table {
            assert_eq!(approval_policy(mode), policy, "{mode:?}");
            assert_eq!(
                session_mode_for(mode, &all),
                Some(policy.to_owned()),
                "{mode:?}"
            );
            assert_eq!(
                runtime_mode_for_session_mode(policy),
                Some(mode),
                "{mode:?}"
            );
        }
        assert_eq!(runtime_mode_for_session_mode("plan"), None);
    }

    #[test]
    fn an_unoffered_policy_keeps_the_agent_default() {
        assert_eq!(
            session_mode_for(RuntimeMode::FullAccess, &modes(&["ask"])),
            None
        );
        assert_eq!(session_mode_for(RuntimeMode::Auto, &modes(&[])), None);
    }

    #[test]
    fn permission_answers_follow_the_generic_table() {
        let cwd = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let read = json!({"kind": "read"});
        let edit_inside = json!({"kind": "edit", "locations": [{"path": cwd.join("x.rs")}]});
        let command =
            json!({"kind": "execute", "title": "Run command", "rawInput": {"CommandLine": "ls"}});
        let ask = |mode: RuntimeMode, call: &Value| {
            permission_disposition(
                &PolicyContext {
                    runtime_mode: mode,
                    cwd: Path::new(&cwd),
                    extra_roots: &[],
                },
                call,
            )
        };
        use Disposition::*;
        use RuntimeMode::*;
        assert_eq!(ask(ApprovalRequired, &read), Allow);
        assert_eq!(ask(ApprovalRequired, &edit_inside), Ask);
        assert_eq!(ask(ApprovalRequired, &command), Ask);
        assert_eq!(ask(AutoAcceptEdits, &edit_inside), Allow);
        assert_eq!(ask(AutoAcceptEdits, &command), Ask);
        assert_eq!(ask(FullAccess, &command), Allow);
    }
}
