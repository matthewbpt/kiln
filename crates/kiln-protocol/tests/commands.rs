//! Commands clients send to `orchestration.dispatchCommand` decode and re-encode unchanged.
//!
//! `fixtures/commands.json` follows the builders in
//! `packages/client-runtime/src/operations/commands.ts`, the code the web and mobile apps send
//! commands through.

mod common;

use kiln_protocol::orchestration::Command;
use serde_json::{Value, json};

#[test]
fn client_commands_round_trip() {
    let Value::Array(commands) = common::fixture("commands.json") else {
        panic!("expected an array");
    };
    for json in &commands {
        let command: Command = common::round_trip(json);
        assert_eq!(command.command_type(), json["type"]);
    }
}

#[test]
fn an_unknown_command_type_is_rejected() {
    let command = json!({ "type": "thread.teleport", "commandId": "c1", "threadId": "thread-1" });
    assert!(serde_json::from_value::<Command>(command).is_err());
}

/// The pull request commands, shaped as `orchestrationV2.ts` defines them (`:3513-3590`).
#[test]
fn pull_request_commands_round_trip() {
    let thread = json!({"commandId": "c1", "threadId": "thread-1"});
    let with = |extra: Value| {
        let mut command = thread.clone();
        command
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        command
    };
    let commands = [
        with(
            json!({"type": "thread.pull-request.link", "host": "github.com", "repository": "acme/app",
            "number": 7, "url": "https://github.com/acme/app/pull/7", "source": "agent"}),
        ),
        with(
            json!({"type": "thread.pull-request.link", "host": "github.com", "repository": "acme/app",
            "number": 7, "url": "https://github.com/acme/app/pull/7", "source": "stack-dismissed",
            "repositoryWebUrl": "https://github.com/acme/app"}),
        ),
        with(
            json!({"type": "thread.pull-request.unlink", "host": "github.com", "repository": "acme/app", "number": 7}),
        ),
        with(
            json!({"type": "thread.pull-request-link.sync", "host": "github.com", "repository": "acme/app",
            "number": 7, "stack": null,
            "snapshot": {"state": "open", "title": "T", "headBranch": "a", "baseBranch": "main",
                "isDraft": false, "updatedAt": "2026-01-01T00:00:00Z", "syncedAt": "2026-01-01T00:00:01.000Z",
                "reviewDecision": null, "checksState": "pending", "mergeability": "unknown"}}),
        ),
        with(
            json!({"type": "thread.pull-request.watch", "host": "github.com", "repository": "acme/app",
            "number": 7, "watching": true, "until": "merged", "checksPending": true,
            "link": {"url": "https://github.com/acme/app/pull/7", "source": "agent"}}),
        ),
        with(
            json!({"type": "thread.pull-request.watch", "host": "github.com", "repository": "acme/app",
            "number": 7, "watching": true, "expectedEndedWatch": null}),
        ),
        with(
            json!({"type": "thread.pull-request.watch", "host": "github.com", "repository": "acme/app",
            "number": 7, "watching": true, "expectedEndedWatch": "2026-01-01T00:00:00.000Z"}),
        ),
        with(
            json!({"type": "thread.pull-request-watch.sync", "host": "github.com",
            "repository": "acme/app", "number": 7, "startedAt": "2026-01-01T00:00:00.000Z",
            "watch": {"startedAt": "2026-01-01T00:00:00.000Z", "headSha": "abc", "failedChecks": [],
                "passed": true, "passedChecks": ["test"], "owedChecks": [], "awaitingApproval": [],
                "approvalAnnounced": false, "remarksThrough": "2026-01-01T00:00:00.000Z",
                "remarkIds": [], "conflicting": false, "mergeQueueRemovalId": null, "wakes": 0,
                "checksAwaitedSince": null, "checksPending": false},
            "checksPendingBefore": true,
            "others": [{"host": "github.com", "repository": "acme/app", "number": 8,
                "startedAt": "2026-01-01T00:00:00.000Z", "watch": null, "includesRemarks": true}],
            "wake": {"messageId": "message:pr-watch:1", "text": "Update",
                "notification": {"source": {"kind": "monitor"}, "outcome": "completed",
                    "summary": "#7: checks passed"},
                "includesRemarks": true,
                "sections": [{"text": "a", "outcome": "completed", "summary": "#7: checks passed"},
                    {"text": "b", "outcome": "updated", "summary": "#8: closed, stopped watching"}]}}),
        ),
        with(
            json!({"type": "thread.pull-request.sync", "projectId": "p1", "snapshotSequence": 12,
            "expected": {"workspaceRoot": "/w", "branch": "b", "worktreePath": null,
                "linkedPullRequest": null, "branchPullRequest": null},
            "branchPullRequest": {"projectId": "p1", "repository": "acme/app", "number": 7,
                "url": "https://github.com/acme/app/pull/7"}}),
        ),
    ];
    for json in &commands {
        let command: Command = common::round_trip(json);
        assert_eq!(command.command_type(), json["type"]);
    }
}
