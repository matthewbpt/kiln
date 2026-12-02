//! The `issues.*` methods: `list`, `detail`, `comments`, `create`, `comment`, `setState` and
//! `linkedThreads`. T3 also serves `templates`, `candidates`, `update`, `react` and the
//! `issueTrackers.*` family; this server declares none of those capabilities (the environment
//! does not advertise `issues`), so a T3 client does not ask.

use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ProjectId;
use kiln_protocol::issue::IssueListState;
use kiln_protocol::orchestration::{SettledOverride, ThreadIssueKey};
use serde::Deserialize;
use serde_json::{Value, json};

use super::service::{IssueError, IssueRef, IssueService, ListInput};
use crate::orchestrator::Orchestrator;
use crate::pull_requests::NewIssue;
use crate::rpc::{Registry, RpcError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reference {
    project_id: ProjectId,
    tracker: String,
    host: Option<String>,
    scope: String,
    key: String,
}

impl Reference {
    fn into_ref(self) -> IssueRef {
        IssueRef {
            project_id: self.project_id,
            tracker: self.tracker,
            host: self.host,
            scope: self.scope,
            key: self.key,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DetailInput {
    #[serde(flatten)]
    reference: Reference,
    refresh: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentsInput {
    #[serde(flatten)]
    reference: Reference,
    cursor: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentInput {
    #[serde(flatten)]
    reference: Reference,
    body: String,
    #[allow(dead_code)]
    audience: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetStateInput {
    #[serde(flatten)]
    reference: Reference,
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateInput {
    project_id: ProjectId,
    tracker: String,
    host: Option<String>,
    scope: String,
    title: String,
    body: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignees: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListInputWire {
    state: IssueListState,
    project_id: Option<ProjectId>,
    #[serde(default)]
    exclude_project_ids: Vec<ProjectId>,
    host: Option<String>,
    limit: Option<usize>,
    query: Option<String>,
}

fn fail(error: IssueError) -> RpcError {
    RpcError::Fail(error.to_json())
}

pub(crate) fn register(
    registry: &mut Registry,
    orchestrator: &Orchestrator,
    issues: &IssueService,
) {
    let s = issues.clone();
    registry.register_unary(
        "issues.list",
        AuthScope::OrchestrationRead,
        move |_, input: ListInputWire| {
            let s = s.clone();
            async move {
                let result = s
                    .list(&ListInput {
                        state: input.state,
                        project_id: input.project_id,
                        exclude_project_ids: input.exclude_project_ids,
                        host: input.host,
                        limit: input.limit,
                        query: input.query,
                    })
                    .await
                    .map_err(fail)?;
                Ok(json!({
                    "viewers": {},
                    "trackers": result.trackers,
                    "entries": result.entries,
                    "errors": result.errors,
                    "nextCursors": {},
                    "scopes": result.scopes.iter().map(|scope| json!({
                        "projectId": scope.project_id, "tracker": "github",
                        "host": scope.host, "scope": scope.scope,
                    })).collect::<Vec<_>>(),
                }))
            }
        },
    );

    let s = issues.clone();
    registry.register_unary(
        "issues.detail",
        AuthScope::OrchestrationRead,
        move |_, input: DetailInput| {
            let s = s.clone();
            async move {
                let detail = s
                    .detail(&input.reference.into_ref(), input.refresh.unwrap_or(false))
                    .await
                    .map_err(fail)?;
                Ok(detail)
            }
        },
    );

    let s = issues.clone();
    registry.register_unary(
        "issues.comments",
        AuthScope::OrchestrationRead,
        move |_, input: CommentsInput| {
            let s = s.clone();
            async move {
                let (comments, next) = s
                    .comments(&input.reference.into_ref(), &input.cursor)
                    .await
                    .map_err(fail)?;
                Ok(json!({"comments": comments, "nextCursor": next}))
            }
        },
    );

    let s = issues.clone();
    registry.register_unary(
        "issues.create",
        AuthScope::SourceControlWrite,
        move |_, input: CreateInput| {
            let s = s.clone();
            async move {
                let scope = IssueRef {
                    project_id: input.project_id,
                    tracker: input.tracker,
                    host: input.host,
                    scope: input.scope,
                    key: String::new(),
                };
                let created = s
                    .create(
                        &scope,
                        &NewIssue {
                            title: input.title,
                            body: input.body,
                            labels: input.labels,
                            assignees: input.assignees,
                        },
                    )
                    .await
                    .map_err(fail)?;
                Ok(json!({
                    "key": created.key, "displayKey": created.display_key, "url": created.url,
                }))
            }
        },
    );

    let s = issues.clone();
    registry.register_unary(
        "issues.comment",
        AuthScope::SourceControlWrite,
        move |_, input: CommentInput| {
            let s = s.clone();
            async move {
                s.comment(&input.reference.into_ref(), &input.body)
                    .await
                    .map_err(fail)?;
                Ok(Value::Null)
            }
        },
    );

    let s = issues.clone();
    registry.register_unary(
        "issues.setState",
        AuthScope::SourceControlWrite,
        move |_, input: SetStateInput| {
            let s = s.clone();
            async move {
                s.set_state(&input.reference.into_ref(), &input.state)
                    .await
                    .map_err(fail)?;
                Ok(Value::Null)
            }
        },
    );

    let o = orchestrator.clone();
    registry.register_unary(
        "issues.linkedThreads",
        AuthScope::OrchestrationRead,
        move |_, key: ThreadIssueKey| {
            let o = o.clone();
            async move {
                let snapshot = o
                    .blocking(|store| store.shell_snapshot())
                    .await
                    .map_err(RpcError::defect)?;
                let mut threads: Vec<_> = snapshot
                    .threads
                    .iter()
                    .chain(&snapshot.archived_threads)
                    .filter(|thread| thread.deleted_at.is_none())
                    .filter(|thread| thread.lineage.side_chat != Some(true))
                    .filter(|thread| {
                        thread
                            .issues
                            .iter()
                            .flatten()
                            .any(|link| link.issue_key().same_as(&key))
                    })
                    .collect();
                // Most recently active first.
                threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
                Ok(json!({"threads": threads.iter().map(|thread| json!({
                    "id": thread.id, "projectId": thread.project_id, "title": thread.title,
                    "archivedAt": thread.archived_at,
                    "settled": thread.settled_override == Some(SettledOverride::Settled)
                        || thread.settled_at.is_some(),
                })).collect::<Vec<_>>()}))
            }
        },
    );
}
