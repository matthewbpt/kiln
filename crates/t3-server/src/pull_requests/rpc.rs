//! The `pullRequests.*` methods that tie pull requests to threads: `invalidate`, `reportState`,
//! `linkedThreads` and `preview`. The rest of the family (detail panel, review, merge) is not
//! served yet.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};
use t3_protocol::auth::AuthScope;
use t3_protocol::ids::ProjectId;
use t3_protocol::orchestration::{PullRequestKey, PullRequestState, thread_links, visible_links};

use super::source::SourceError;
use super::sync::PullRequestSync;
use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

/// `PullRequestRef`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reference {
    project_id: ProjectId,
    host: Option<String>,
    repository: String,
    number: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvalidateInput {
    reference: Option<Reference>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportStateInput {
    reference: Reference,
    #[allow(dead_code)]
    state: PullRequestState,
}

/// The pull request's identity: the reference's host, else the project's own.
async fn key_of(orchestrator: &Orchestrator, reference: &Reference) -> Option<PullRequestKey> {
    let host = match &reference.host {
        Some(host) => host.clone(),
        None => {
            let root = orchestrator
                .workspace_root_of(reference.project_id.as_str())
                .await
                .ok()
                .filter(|root| !root.is_empty())?;
            let identity = t3_git::identity::resolve_repository_identity(&PathBuf::from(
                crate::workspace::expand_home(&root),
            ))
            .await?;
            identity.canonical_key.split('/').next()?.to_owned()
        }
    };
    Some(
        PullRequestKey {
            host,
            repository: reference.repository.clone(),
            number: reference.number,
        }
        .normalized(),
    )
}

fn unavailable(error: &SourceError) -> RpcError {
    match error {
        SourceError::CliMissing => RpcError::Fail(
            json!({"_tag": "PullRequestUnavailableError", "reason": "cli-missing", "provider": "github"}),
        ),
        SourceError::NotSignedIn { .. } => RpcError::Fail(
            json!({"_tag": "PullRequestUnavailableError", "reason": "cli-unauthenticated", "provider": "github"}),
        ),
        SourceError::NotFound => RpcError::Fail(json!({
            "_tag": "PullRequestOperationError", "operation": "preview",
            "detail": error.to_string(), "reason": "not-found",
        })),
        other => RpcError::Fail(json!({
            "_tag": "PullRequestOperationError", "operation": "preview", "detail": other.to_string(),
        })),
    }
}

pub(crate) fn register(
    registry: &mut Registry,
    orchestrator: &Orchestrator,
    sync: &PullRequestSync,
) {
    let (o, s) = (orchestrator.clone(), sync.clone());
    registry.register_unary(
        "pullRequests.invalidate",
        AuthScope::OrchestrationRead,
        move |_, input: InvalidateInput| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                match input.reference {
                    None => s.request_all(),
                    Some(reference) => match key_of(&o, &reference).await {
                        Some(key) => s.request_sync(&key),
                        None => s.request_all(),
                    },
                }
                Ok(Value::Null)
            }
        },
    );

    let (o, s) = (orchestrator.clone(), sync.clone());
    registry.register_unary(
        "pullRequests.reportState",
        AuthScope::OrchestrationRead,
        move |_, input: ReportStateInput| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                // The client saw the pull request change: read it now rather than at its cadence.
                if let Some(key) = key_of(&o, &input.reference).await {
                    s.request_sync(&key);
                }
                Ok(Value::Null)
            }
        },
    );

    let o = orchestrator.clone();
    registry.register_unary(
        "pullRequests.linkedThreads",
        AuthScope::OrchestrationRead,
        move |_, reference: Reference| {
            let o = o.clone();
            async move {
                let Some(key) = key_of(&o, &reference).await else {
                    return Ok(json!({"threads": []}));
                };
                let snapshot = o
                    .blocking(|store| store.shell_snapshot())
                    .await
                    .map_err(RpcError::defect)?;
                let threads: Vec<Value> = snapshot
                    .threads
                    .iter()
                    .chain(&snapshot.archived_threads)
                    .filter(|thread| thread.deleted_at.is_none())
                    .filter(|thread| {
                        let links = thread_links(
                            thread.pull_requests.as_deref(),
                            thread.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
                        );
                        visible_links(&links).any(|link| link.key().same_as(&key))
                    })
                    .map(|thread| {
                        json!({
                            "id": thread.id, "projectId": thread.project_id, "title": thread.title,
                            "archivedAt": thread.archived_at,
                            "settled": thread.settled_override
                                == Some(t3_protocol::orchestration::SettledOverride::Settled)
                                || thread.settled_at.is_some(),
                        })
                    })
                    .collect();
                Ok(json!({"threads": threads}))
            }
        },
    );

    let (o, s) = (orchestrator.clone(), sync.clone());
    registry.register_unary(
        "pullRequests.preview",
        AuthScope::OrchestrationRead,
        move |_, reference: Reference| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                let root = o
                    .workspace_root_of(reference.project_id.as_str())
                    .await
                    .map_err(RpcError::defect)?;
                let key = key_of(&o, &reference).await.ok_or_else(|| {
                    RpcError::Fail(json!({
                        "_tag": "PullRequestOperationError", "operation": "preview",
                        "detail": "This project has no recognised remote.",
                    }))
                })?;
                let url = format!(
                    "https://{}/{}/pull/{}",
                    key.host, key.repository, key.number
                );
                let cwd = PathBuf::from(crate::workspace::expand_home(&root));
                let summary = s
                    .source()
                    .summary(&cwd, &key, &url)
                    .await
                    .map_err(|error| unavailable(&error))?;
                Ok(json!({
                    "projectId": reference.project_id,
                    "repository": reference.repository,
                    "number": reference.number,
                    "title": summary.title,
                    "url": summary.url,
                    "author": summary.author,
                    "state": summary.state,
                    "isDraft": summary.is_draft,
                    "createdAt": summary.created_at,
                    "updatedAt": summary.updated_at,
                }))
            }
        },
    );
}
