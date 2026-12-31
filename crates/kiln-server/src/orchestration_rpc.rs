//! The orchestration RPC methods: commands, launches, the shell and thread streams, projections,
//! diffs and project mutations. See `docs/reference/rpc-catalogue.md`.

use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{
    Actor, Command, DispatchCommandResult, RunStatus, SubscribeShellInput, SubscribeThreadInput,
};
use kiln_protocol::rpc::StreamItem;
use kiln_store::{AggregateKind, CommandReceipt, StoreError};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::orchestrator::{DispatchError, Orchestrator, shell_stream, thread_stream};
use crate::rpc::{Registry, RpcError};
use crate::rpc_scopes::{
    command_scopes, is_sign_out_prompt, launch_scopes, project_mutation_scopes,
};

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    register_project_flows(registry, orchestrator);
    let o = orchestrator.clone();
    registry.register_unary(
        "orchestration.dispatchCommand",
        AuthScope::OrchestrationOperate,
        move |ctx, mut command: Command| {
            let o = o.clone();
            async move {
                // Server-only: a client cannot mark a secret card saved (T3 does not decode it).
                if let Command::SecretRequestRecord { .. } = command {
                    return Err(RpcError::defect("unknown variant `secret_request.record`"));
                }
                // Nor a link card linked without the link being made.
                if let Command::LinkRequestRecord { .. } = command {
                    return Err(RpcError::defect("unknown variant `link_request.record`"));
                }
                // Nor record a watch's reads or wake its agent: only the watch reactor does.
                if let Command::ThreadPullRequestWatchSync { .. } = command {
                    return Err(RpcError::defect(
                        "unknown variant `thread.pull-request-watch.sync`",
                    ));
                }
                ctx.require_scopes(&command_scopes(&command))?;
                if !ctx.session.has_scope(AuthScope::ProvidersManage) {
                    keep_queued_attachments(&o, &mut command).await?;
                }
                let wire = serde_json::to_value(&command).unwrap_or(Value::Null);
                let command_type = command.command_type();
                match o.dispatch(command).await {
                    Ok(done) => Ok(DispatchCommandResult {
                        sequence: done.sequence,
                    }),
                    Err(error) => Err(RpcError::Fail(json!({
                        "_tag": "OrchestrationV2DispatchCommandError",
                        "commandId": wire["commandId"],
                        "commandType": command_type,
                        "message": error.to_string(),
                    }))),
                }
            }
        },
    );

    let o = orchestrator.clone();
    registry.register_projection_stream(
        "orchestration.subscribeShell",
        AuthScope::OrchestrationRead,
        move |_, input: SubscribeShellInput| shell_stream(o.clone(), input),
        StreamItem::Shell,
    );

    let o = orchestrator.clone();
    registry.register_projection_stream(
        "orchestration.subscribeThread",
        AuthScope::OrchestrationRead,
        move |_, input: SubscribeThreadInput| thread_stream(o.clone(), input),
        StreamItem::Thread,
    );

    let o = orchestrator.clone();
    registry.register_unary(
        "orchestration.launchThread",
        AuthScope::OrchestrationOperate,
        move |ctx, input: crate::orchestrator::LaunchInput| {
            let o = o.clone();
            async move {
                ctx.require_scopes(&launch_scopes(&input))?;
                let mut launched = o.launch(input, Actor::User).await.map_err(|error| {
                    RpcError::Fail(json!({
                        "_tag": "OrchestrationV2ThreadLaunchError",
                        "commandId": error.command_id,
                        "projectId": error.project_id,
                        "message": error.message,
                    }))
                })?;
                launched.projection = crate::wire::projection(launched.projection);
                Ok(launched)
            }
        },
    );

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ThreadInput {
        thread_id: ThreadId,
    }
    let o = orchestrator.clone();
    registry.register_unary(
        "orchestration.getThreadProjection",
        AuthScope::OrchestrationRead,
        move |_, input: ThreadInput| {
            let o = o.clone();
            async move {
                match o.projection(&input.thread_id).await {
                    Ok(Some(projection)) => Ok(crate::wire::projection(projection)),
                    Ok(None) => Err(projection_error(&input.thread_id, "was not found")),
                    Err(error) => Err(projection_error(&input.thread_id, &error.to_string())),
                }
            }
        },
    );

    let o = orchestrator.clone();
    registry.register_unary(
        "orchestration.getArchivedShellSnapshot",
        AuthScope::OrchestrationRead,
        move |_, _: Value| {
            let o = o.clone();
            async move {
                let mut snapshot = o
                    .blocking(|store| store.shell_snapshot())
                    .await
                    .map_err(RpcError::defect)?;
                crate::repository_identity::enrich(&mut snapshot.projects).await;
                Ok(json!({
                    "schemaVersion": snapshot.schema_version,
                    "snapshotSequence": snapshot.snapshot_sequence,
                    "projects": snapshot.projects,
                    "threads": snapshot.archived_threads,
                }))
            }
        },
    );

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct TurnItemInput {
        thread_id: ThreadId,
        item_id: String,
    }
    let o = orchestrator.clone();
    registry.register_unary(
        "orchestration.getTurnItem",
        AuthScope::OrchestrationRead,
        move |_, input: TurnItemInput| {
            let o = o.clone();
            async move {
                let projection = o
                    .projection(&input.thread_id)
                    .await
                    .map_err(RpcError::defect)?;
                let item = projection.and_then(|p| {
                    p.turn_items
                        .iter()
                        .find(|item| item.known().is_some_and(|k| k.id.as_str() == input.item_id))
                        .cloned()
                });
                match item {
                    Some(item) => Ok(json!({"item": crate::wire::turn_item(item)})),
                    None => Err(projection_error(&input.thread_id, "has no such item")),
                }
            }
        },
    );

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DiffInput {
        thread_id: ThreadId,
        #[serde(default)]
        from_turn_count: u64,
        to_turn_count: u64,
        #[serde(default)]
        ignore_whitespace: Option<bool>,
    }
    for method in [
        "orchestration.getTurnDiff",
        "orchestration.getFullThreadDiff",
    ] {
        let o = orchestrator.clone();
        let full = method.ends_with("getFullThreadDiff");
        registry.register_unary(
            method,
            AuthScope::OrchestrationRead,
            move |_, input: DiffInput| {
                let o = o.clone();
                async move {
                    let from = if full { 0 } else { input.from_turn_count };
                    // T3 ignores whitespace unless told not to.
                    let ignore_whitespace = input.ignore_whitespace.unwrap_or(true);
                    let diff = o
                        .turn_diff(
                            &input.thread_id,
                            from,
                            input.to_turn_count,
                            ignore_whitespace,
                        )
                        .await
                        .map_err(|error| {
                            RpcError::Fail(json!({
                                "_tag": if full {
                                    "OrchestrationGetFullThreadDiffError"
                                } else {
                                    "OrchestrationGetTurnDiffError"
                                },
                                "message": if full {
                                    "Failed to load full thread diff"
                                } else {
                                    "Failed to load turn diff"
                                },
                                "cause": {"name": error.name, "message": error.message},
                            }))
                        })?;
                    Ok(json!({
                        "threadId": input.thread_id,
                        "fromTurnCount": from,
                        "toTurnCount": input.to_turn_count,
                        "diff": diff,
                    }))
                }
            },
        );
    }

    let o = orchestrator.clone();
    registry.register_unary(
        "projects.mutate",
        AuthScope::OrchestrationOperate,
        move |ctx, mutation: Value| {
            let o = o.clone();
            async move {
                ctx.require_scopes(&project_mutation_scopes(&mutation))?;
                o.mutate_project(mutation).await.map_err(|error| {
                    RpcError::Fail(json!({
                        "_tag": "ProjectMutationError",
                        "commandId": error.command_id,
                        "message": error.message,
                    }))
                })
            }
        },
    );
}

/// `withQueuedAttachmentsOnSignOutText`, for a caller without `providers:manage`: a queued edit
/// that omits `attachments` keeps the queued ones, so `/logout` signs out only when the queued
/// message has none. The edit goes on with the files read here, so an edit racing this one cannot
/// strip them afterwards.
async fn keep_queued_attachments(
    orchestrator: &Orchestrator,
    command: &mut Command,
) -> Result<(), RpcError> {
    let Command::QueuedRunEdit {
        command_id,
        thread_id,
        run_id,
        text,
        attachments: attachments @ None,
        ..
    } = command
    else {
        return Ok(());
    };
    if !is_sign_out_prompt(text, &[]) {
        return Ok(());
    }
    // A retry of an accepted edit replays its receipt, even after its run left the queue.
    let receipt = CommandReceipt {
        command_id: command_id.clone(),
        aggregate_kind: AggregateKind::Thread,
        aggregate_id: thread_id.to_string(),
        command_type: "queued-run.edit".into(),
    };
    // A lookup that fails says nothing about a receipt, so the edit is still checked.
    let accepted_or_refused = orchestrator
        .blocking(move |store| {
            Ok(matches!(
                store.replay_command(&receipt),
                Ok(Some(_))
                    | Err(StoreError::CommandPreviouslyRejected { .. }
                        | StoreError::CommandIdConflict { .. })
            ))
        })
        .await
        .unwrap_or(false);
    if accepted_or_refused {
        return Ok(());
    }
    let projection = orchestrator
        .projection(thread_id)
        .await
        .map_err(RpcError::defect)?;
    let kept = projection.as_ref().and_then(|projection| {
        let run = projection
            .runs
            .iter()
            .find(|run| run.id == *run_id && run.status == RunStatus::Queued)?;
        kiln_domain::run_message(projection, run).map(|message| message.attachments.clone())
    });
    match kept {
        Some(kept) if !kept.is_empty() => {
            *attachments = Some(kept);
            Ok(())
        }
        _ => Err(RpcError::missing_scope(AuthScope::ProvidersManage)),
    }
}

/// The three managed-folder methods mobile's project flows call.
fn register_project_flows(registry: &mut Registry, orchestrator: &Orchestrator) {
    let failed = |message: String| {
        RpcError::Fail(json!({"_tag": "OrchestrationDispatchCommandError", "message": message}))
    };
    let o = orchestrator.clone();
    registry.register_unary(
        "projects.ensureScratch",
        AuthScope::OrchestrationOperate,
        move |_, _: Value| {
            let o = o.clone();
            async move {
                let project_id = o.ensure_scratch_project().await.map_err(failed)?;
                Ok(json!({"projectId": project_id}))
            }
        },
    );
    #[derive(Deserialize)]
    struct NewProject {
        name: String,
    }
    let o = orchestrator.clone();
    registry.register_unary(
        "projects.createNew",
        AuthScope::OrchestrationOperate,
        move |_, input: NewProject| {
            let o = o.clone();
            async move {
                let created = o
                    .create_named_project(input.name.trim())
                    .await
                    .map_err(failed)?;
                let mut result = json!({
                    "projectId": created.project_id,
                    "workspaceRoot": created.workspace_root.display().to_string(),
                });
                if let Some(commit_error) = created.commit_error {
                    result["commitError"] = json!(commit_error);
                }
                Ok(result)
            }
        },
    );
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FromThread {
        thread_id: ThreadId,
    }
    let o = orchestrator.clone();
    registry.register_unary(
        "projects.createFromThread",
        AuthScope::OrchestrationOperate,
        move |_, input: FromThread| {
            let o = o.clone();
            async move {
                let project_id = o
                    .promote_scratch_thread(&input.thread_id)
                    .await
                    .map_err(failed)?;
                Ok(json!({"projectId": project_id}))
            }
        },
    );
}

fn projection_error(thread_id: &ThreadId, message: &str) -> RpcError {
    RpcError::Fail(json!({
        "_tag": "OrchestrationV2GetThreadProjectionError",
        "threadId": thread_id,
        "message": format!("Thread {thread_id} {message}"),
    }))
}

impl From<DispatchError> for RpcError {
    fn from(error: DispatchError) -> Self {
        RpcError::defect(error)
    }
}
