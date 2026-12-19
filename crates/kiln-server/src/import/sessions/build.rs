//! A parsed session as a settled thread (ticket IMP2 in fa800c2:docs/DONE.md; its spec's "The
//! thread"). Follows T3's `AgentSessionImporter.ts` and `orchestration-v2/importedHistory.ts`:
//! run-less messages and turn items, one idle provider thread holding the session's native id,
//! the thread set active and settled at the last activity.

use chrono::{DateTime, SecondsFormat, Utc};
use kiln_protocol::import::{ImportNote, NoteKind};
use kiln_protocol::orchestration::{InteractionMode, RuntimeMode, ThreadProjection};
use serde_json::{Value, json};

use super::parse::{ParsedSession, Provider, Role};
use super::place::Placement;

/// What an earlier import of the same session left, kept when the thread is updated.
pub struct Existing {
    /// The thread as stored, as JSON.
    pub thread: Value,
}

pub struct BuildInput<'a> {
    pub instance_id: &'a str,
    pub provider: Provider,
    pub parsed: &'a ParsedSession,
    pub title: String,
    pub last_active: DateTime<Utc>,
    pub placement: &'a Placement,
    /// The model the transcript names, else the instance's default.
    pub model: String,
    pub existing: Option<&'a Existing>,
}

pub fn thread_id(instance_id: &str, session_id: &str) -> String {
    format!("import:{instance_id}:{session_id}")
}

pub fn driver_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claudeAgent",
        Provider::Codex => "codex",
    }
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn build(input: &BuildInput) -> Result<(ThreadProjection, Vec<ImportNote>), String> {
    let parsed = input.parsed;
    let id = thread_id(input.instance_id, &parsed.session_id);
    let driver = driver_name(input.provider);
    let created = iso(parsed.created_at.min(input.last_active));
    let updated = iso(input.last_active);
    let provider_thread_id = kiln_protocol::ids::provider_thread(
        &kiln_protocol::ids::ProviderDriverKind::new(driver),
        Some(&kiln_protocol::ids::ProviderInstanceId::new(
            input.instance_id,
        )),
        &parsed.session_id,
    );

    let mut thread = json!({
        "createdBy": "system",
        "creationSource": "server",
        "id": id,
        "projectId": "pending",
        "title": input.title,
        "providerInstanceId": input.instance_id,
        "modelSelection": {"instanceId": input.instance_id, "model": input.model},
        "runtimeMode": serde_json::to_value(RuntimeMode::default()).unwrap_or_default(),
        "interactionMode": serde_json::to_value(InteractionMode::default()).unwrap_or_default(),
        "branch": input.placement.branch,
        "worktreePath": input.placement.worktree_path,
        "pullRequests": [],
        "activeProviderThreadId": provider_thread_id,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": id},
        "forkedFrom": null,
        "createdAt": created,
        "updatedAt": updated,
        "archivedAt": null,
        "settledOverride": "settled",
        "settledAt": updated,
        "snoozedUntil": null,
        "snoozedAt": null,
        "lastVisitedAt": null,
        "deletedAt": null,
    });
    // An update keeps what the user may have changed since: the title, whether it is settled,
    // and whether it is archived.
    if let Some(existing) = input.existing {
        for key in [
            "title",
            "settledOverride",
            "settledAt",
            "unsettledAt",
            "archivedAt",
        ] {
            if let Some(value) = existing.thread.get(key) {
                thread[key] = value.clone();
            }
        }
    }

    let mut messages = Vec::new();
    let mut items = Vec::new();
    let mut notes = Vec::new();
    if parsed.omitted > 0 {
        let at = &created;
        let many = parsed.omitted != 1;
        items.push(json!({
            "id": format!("import:history-truncated:{id}"),
            "threadId": id, "runId": null, "nodeId": null, "providerThreadId": null,
            "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
            "ordinal": 0, "status": "completed", "title": null,
            "startedAt": at, "completedAt": at, "updatedAt": at,
            "type": "system_notice",
            "message": format!(
                "{} earlier {} not imported. This thread keeps the first user message and the most recent history. The original session transcript is unchanged.",
                parsed.omitted,
                if many { "messages were" } else { "message was" },
            ),
        }));
        notes.push(ImportNote {
            kind: NoteKind::HistoryTruncated,
            detail: format!(
                "\"{}\": {} earlier message(s) were left out",
                input.title, parsed.omitted
            ),
        });
    }
    for message in &parsed.messages {
        let slot = format!("{:06}", message.index);
        let message_id = format!("{id}:{slot}");
        let at = iso(message.created_at);
        let (role, created_by) = match message.role {
            Role::User => ("user", "user"),
            Role::Assistant => ("assistant", "agent"),
        };
        messages.push(json!({
            "createdBy": created_by, "creationSource": "server", "id": message_id,
            "threadId": id, "runId": null, "nodeId": null, "role": role,
            "text": message.text, "attachments": [], "streaming": false,
            "createdAt": at, "updatedAt": at,
        }));
        let mut item = json!({
            "id": format!("import:turn-item:{id}:{slot}"),
            "threadId": id, "runId": null, "nodeId": null, "providerThreadId": null,
            "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
            "ordinal": message.index + 1, "status": "completed", "title": null,
            "startedAt": at, "completedAt": at, "updatedAt": at,
            "messageId": message_id, "text": message.text,
        });
        if message.role == Role::User {
            item["type"] = json!("user_message");
            item["createdBy"] = json!("user");
            item["creationSource"] = json!("server");
            item["inputIntent"] = json!("turn_start");
            item["attachments"] = json!([]);
        } else {
            item["type"] = json!("assistant_message");
            item["streaming"] = json!(false);
        }
        items.push(item);
    }

    let provider_thread = json!({
        "id": provider_thread_id,
        "driver": driver,
        "providerInstanceId": input.instance_id,
        "providerSessionId": null,
        "appThreadId": id,
        "ownerNodeId": null,
        "nativeThreadRef": {"driver": driver, "nativeId": parsed.session_id, "strength": "strong"},
        "nativeConversationHeadRef": null,
        "status": "idle",
        "firstRunOrdinal": null,
        "lastRunOrdinal": null,
        "handoffIds": [],
        "forkedFrom": null,
        "pendingBackgroundTasks": [],
        "createdAt": created,
        "updatedAt": updated,
    });
    let projection = json!({
        "thread": thread,
        "runs": [], "attempts": [], "nodes": [], "subagents": [], "providerSessions": [],
        "providerThreads": [provider_thread],
        "providerTurns": [], "runtimeRequests": [],
        "messages": messages,
        "plans": [],
        "turnItems": items,
        "checkpointScopes": [], "checkpoints": [], "contextHandoffs": [], "contextTransfers": [],
        "visibleTurnItems": [],
        "updatedAt": updated,
    });
    serde_json::from_value(projection)
        .map(|p| (p, notes))
        .map_err(|e| format!("the session does not make a thread: {e}"))
}

#[cfg(test)]
mod tests {
    use super::super::parse::{FileFacts, parse};
    use super::*;
    use kiln_protocol::orchestration::{MessageRole, ProviderThreadStatus, SettledOverride};

    fn session(count: usize) -> ParsedSession {
        let mut lines = vec![json!({"type": "user", "timestamp": "2026-12-01T09:00:00Z",
            "sessionId": "sess-1", "cwd": "/work/app", "message": {"role": "user", "content": "Fix it"}})];
        for i in 0..count {
            lines.push(
                json!({"type": "assistant", "timestamp": "2026-12-01T09:01:00Z",
                "sessionId": "sess-1", "message": {"role": "assistant", "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": format!("reply {i}")}]}}),
            );
        }
        let text = lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        parse(
            Provider::Claude,
            &text,
            &FileFacts {
                fallback_session_id: "x",
                last_active: "2026-12-01T10:00:00Z".parse().unwrap(),
            },
        )
        .unwrap()
    }

    fn build_with(
        parsed: &ParsedSession,
        existing: Option<&Existing>,
    ) -> (ThreadProjection, Vec<ImportNote>) {
        let placement = Placement {
            project_root: "/work/app".into(),
            worktree_path: Some("/wt/feature".into()),
            branch: Some("feature".into()),
        };
        build(&BuildInput {
            instance_id: "claudeAgent",
            provider: Provider::Claude,
            parsed,
            title: parsed.title(None),
            last_active: "2026-12-01T10:00:00Z".parse().unwrap(),
            placement: &placement,
            model: "claude-opus-5-5".into(),
            existing,
        })
        .unwrap()
    }

    #[test]
    fn a_session_is_a_settled_run_less_thread_holding_the_native_session() {
        let parsed = session(2);
        let (projection, notes) = build_with(&parsed, None);
        let thread = &projection.thread;
        assert_eq!(thread.id.as_str(), "import:claudeAgent:sess-1");
        assert_eq!(thread.title, "Fix it");
        assert_eq!(thread.worktree_path.as_deref(), Some("/wt/feature"));
        assert_eq!(thread.branch.as_deref(), Some("feature"));
        assert_eq!(
            thread.settled_override,
            Some(Some(SettledOverride::Settled))
        );
        assert!(projection.runs.is_empty());
        assert_eq!(projection.messages.len(), 3);
        assert!(projection.messages.iter().all(|m| m.run_id.is_none()));
        assert_eq!(projection.messages[0].role, MessageRole::User);
        assert_eq!(projection.turn_items.len(), 3);
        let provider_thread = &projection.provider_threads[0];
        assert_eq!(provider_thread.status, ProviderThreadStatus::Idle);
        assert_eq!(
            provider_thread
                .native_thread_ref
                .as_ref()
                .unwrap()
                .native_id
                .as_deref(),
            Some("sess-1")
        );
        assert_eq!(
            thread.active_provider_thread_id.as_ref(),
            Some(&provider_thread.id)
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn a_cut_down_conversation_says_so_in_the_thread_and_the_notes() {
        let parsed = session(300);
        let (projection, notes) = build_with(&parsed, None);
        assert_eq!(projection.messages.len(), 200);
        let notice = projection
            .turn_items
            .iter()
            .find(|i| i.known().is_some_and(|k| k.ordinal == 0))
            .expect("a notice at the top");
        let text = serde_json::to_string(notice).unwrap();
        assert!(
            text.contains("101 earlier messages were not imported"),
            "{text}"
        );
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].kind, NoteKind::HistoryTruncated);
    }

    #[test]
    fn an_update_keeps_the_title_settled_and_archived_state() {
        let parsed = session(1);
        let existing = Existing {
            thread: json!({"title": "My own name", "settledOverride": "active", "settledAt": null,
                           "archivedAt": "2026-12-02T00:00:00.000Z"}),
        };
        let (projection, _) = build_with(&parsed, Some(&existing));
        assert_eq!(projection.thread.title, "My own name");
        assert_eq!(
            projection.thread.settled_override,
            Some(Some(SettledOverride::Active))
        );
        assert!(projection.thread.archived_at.is_some());
    }
}
