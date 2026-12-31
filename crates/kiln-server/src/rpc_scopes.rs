//! The scopes a payload needs beyond its method's, for the orchestration RPC methods
//! (`apps/server/src/auth/RpcAuthorization.ts`). Each list is checked in order, so it starts with
//! the method's own `orchestration:operate`.

use kiln_protocol::auth::AuthScope;
use kiln_protocol::orchestration::{ChatAttachment, Command};
use serde_json::Value;

use crate::orchestrator::LaunchInput;

/// `requiredScopesForProjectMutation`: scripts are commands the host runs, so saving them needs
/// `settings:write` too. An empty list clears them, which counts; `null` keeps them.
pub(crate) fn project_mutation_scopes(mutation: &Value) -> Vec<AuthScope> {
    let saves_scripts = mutation["type"] != "project.delete" && !mutation["scripts"].is_null();
    base_and(saves_scripts.then_some(AuthScope::SettingsWrite))
}

/// `isProviderSignOutPrompt`: a message that signs a provider account out at turn start. With
/// attachments the same text is an ordinary prompt.
pub(crate) fn is_sign_out_prompt(text: &str, attachments: &[ChatAttachment]) -> bool {
    // JavaScript's `trim`: unlike Rust's it takes U+FEFF and leaves U+0085.
    let text = text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
    attachments.is_empty() && text.to_lowercase() == "/logout"
}

/// What `orchestration.dispatchCommand` needs for `command`. A queued edit that omits
/// `attachments` keeps the queued ones, which a payload cannot show: the handler decides that
/// case.
pub(crate) fn command_scopes(command: &Command) -> Vec<AuthScope> {
    let signs_out = match command {
        Command::MessageDispatch(message) => {
            is_sign_out_prompt(&message.text, &message.attachments)
        }
        Command::QueuedRunEdit {
            text,
            attachments: Some(attachments),
            ..
        } => is_sign_out_prompt(text, attachments),
        Command::DelegatedTaskRequest { task, .. } => is_sign_out_prompt(task, &[]),
        _ => false,
    };
    base_and(signs_out.then_some(AuthScope::ProvidersManage))
}

/// What `orchestration.launchThread` needs for `input`.
pub(crate) fn launch_scopes(input: &LaunchInput) -> Vec<AuthScope> {
    let signs_out = input
        .initial_message
        .as_ref()
        .is_some_and(|message| is_sign_out_prompt(&message.text, &message.attachments));
    base_and(signs_out.then_some(AuthScope::ProvidersManage))
}

fn base_and(more: Option<AuthScope>) -> Vec<AuthScope> {
    std::iter::once(AuthScope::OrchestrationOperate)
        .chain(more)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &[AuthScope] = &[AuthScope::OrchestrationOperate];
    const SCRIPTS: &[AuthScope] = &[AuthScope::OrchestrationOperate, AuthScope::SettingsWrite];
    const SIGN_OUT: &[AuthScope] = &[AuthScope::OrchestrationOperate, AuthScope::ProvidersManage];

    #[test]
    fn project_scripts_need_settings_write() {
        let script = json!([{"id": "test", "name": "Test", "command": "true",
                             "icon": "test", "runOnWorktreeCreate": false}]);
        for (mutation, expected) in [
            (json!({"type": "project.create"}), BASE),
            (
                json!({"type": "project.create", "scripts": script}),
                SCRIPTS,
            ),
            (json!({"type": "project.create", "scripts": []}), SCRIPTS),
            (json!({"type": "project.update", "title": "Renamed"}), BASE),
            (
                json!({"type": "project.update", "scripts": script}),
                SCRIPTS,
            ),
            (json!({"type": "project.update", "scripts": []}), SCRIPTS),
            // The server keeps the scripts it has, as for an absent key.
            (json!({"type": "project.update", "scripts": null}), BASE),
            (json!({"type": "project.delete"}), BASE),
            (json!({"type": "project.delete", "scripts": []}), BASE),
        ] {
            assert_eq!(project_mutation_scopes(&mutation), expected, "{mutation}");
        }
    }

    fn attachment() -> Value {
        json!({"type": "image", "id": "a", "name": "a.png", "mimeType": "image/png",
               "sizeBytes": 1})
    }

    fn launch(initial_message: Value) -> Vec<AuthScope> {
        launch_scopes(
            &serde_json::from_value(json!({
                "commandId": "c", "projectId": "p", "title": "t",
                "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"}, "initialMessage": initial_message,
            }))
            .unwrap(),
        )
    }

    fn dispatch(command: Value) -> Vec<AuthScope> {
        command_scopes(&serde_json::from_value(command).unwrap())
    }

    fn message(text: &str, attachments: Value) -> Value {
        json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
               "commandId": "c", "threadId": "t", "messageId": "m", "text": text,
               "attachments": attachments, "dispatchMode": {"type": "start_immediately"}})
    }

    fn queued_edit(text: &str, attachments: Option<Value>) -> Value {
        let mut command = json!({"type": "queued-run.edit", "commandId": "c", "threadId": "t",
                                 "runId": "r", "text": text});
        if let Some(attachments) = attachments {
            command["attachments"] = attachments;
        }
        command
    }

    fn delegated(task: &str) -> Value {
        json!({"type": "delegated_task.request", "createdBy": "agent", "creationSource": "mcp",
               "commandId": "c", "parentThreadId": "t", "parentRunId": "r", "parentNodeId": "n",
               "task": task, "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
               "runtimeMode": "full-access", "interactionMode": "default"})
    }

    #[test]
    fn sign_out_prompts_need_providers_manage_on_every_route() {
        // Trimmed as JavaScript trims, which counts U+FEFF and not U+0085.
        for text in ["/logout", "/LogOut", " \n\t/logout \u{feff}\u{a0}"] {
            assert_eq!(launch(json!({"text": text})), SIGN_OUT, "{text:?}");
            assert_eq!(dispatch(message(text, json!([]))), SIGN_OUT, "{text:?}");
            assert_eq!(
                dispatch(queued_edit(text, Some(json!([])))),
                SIGN_OUT,
                "{text:?}"
            );
            assert_eq!(dispatch(delegated(text)), SIGN_OUT, "{text:?}");
        }
        for text in [
            "/logout now",
            "how do I /logout?",
            "logout",
            "/compact",
            "/logout\u{85}",
        ] {
            assert_eq!(launch(json!({"text": text})), BASE, "{text:?}");
            assert_eq!(dispatch(message(text, json!([]))), BASE, "{text:?}");
            assert_eq!(
                dispatch(queued_edit(text, Some(json!([])))),
                BASE,
                "{text:?}"
            );
            assert_eq!(dispatch(delegated(text)), BASE, "{text:?}");
        }
    }

    #[test]
    fn attachments_make_logout_an_ordinary_prompt() {
        let attachments = json!([attachment()]);
        assert_eq!(
            launch(json!({"text": "/logout", "attachments": attachments})),
            BASE
        );
        assert_eq!(dispatch(message("/logout", attachments.clone())), BASE);
        assert_eq!(dispatch(queued_edit("/logout", Some(attachments))), BASE);
    }

    #[test]
    fn what_shows_no_sign_out_needs_the_base_scope() {
        assert_eq!(launch(Value::Null), BASE);
        // Which attachments the queued message keeps is not in the payload.
        assert_eq!(dispatch(queued_edit("/logout", None)), BASE);
        assert_eq!(
            dispatch(json!({"type": "queue.resume", "commandId": "c", "threadId": "t"})),
            BASE
        );
    }
}
