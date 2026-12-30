//! The `pullRequests.*` methods that tie pull requests to threads: `invalidate`, `reportState`,
//! `linkedThreads` and `preview`, and the ones that read a single pull request: `detail`,
//! `checks` and `activity`. The rest of the family (diff, review, merge) is not served yet.

use kiln_protocol::auth::AuthScope;
use kiln_protocol::orchestration::{PullRequestKey, PullRequestState, thread_links, visible_links};
use kiln_protocol::pull_request::{
    PullRequestCapabilities, PullRequestChecks, PullRequestDetail, PullRequestMergeCapabilities,
    PullRequestRef, PullRequestViewerPermissions,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::source::SourceError;
use super::sync::PullRequestSync;
use crate::issues::{ProjectScope, scope_of};
use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

/// The host every read here goes to.
const PROVIDER: &str = "github";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvalidateInput {
    reference: Option<PullRequestRef>,
    /// Refreshes only the viewed marks of a diff, which this server does not serve.
    #[serde(default)]
    files_viewed_only: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportStateInput {
    reference: PullRequestRef,
    #[allow(dead_code)]
    state: PullRequestState,
}

/// A read of one pull request, which a client can pin to the account it expects `gh` to use.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadInput {
    #[serde(flatten)]
    reference: PullRequestRef,
    #[serde(default)]
    expected_account_id: Option<String>,
}

impl ReadInput {
    /// `withRoutingCredential` for a host whose signed-in account can't be verified, as ours can't
    /// yet: a pinned read is refused, even one the cache could answer.
    fn unpinned(self) -> Result<PullRequestRef, RpcError> {
        match self.expected_account_id {
            None => Ok(self.reference),
            Some(_) => Err(operation_error(
                "routeIdentity",
                "The signed-in account could not be verified before starting the operation.",
            )),
        }
    }
}

/// The pull request's identity: the reference's host, else the project's own.
async fn key_of(orchestrator: &Orchestrator, reference: &PullRequestRef) -> Option<PullRequestKey> {
    let host = match &reference.host {
        Some(host) => host.clone(),
        None => {
            let root = orchestrator
                .workspace_root_of(reference.project_id.as_str())
                .await
                .ok()
                .filter(|root| !root.is_empty())?;
            let identity = kiln_git::identity::resolve_repository_identity(
                &crate::workspace::expand_home(&root),
            )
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

fn operation_error(operation: &str, detail: &str) -> RpcError {
    RpcError::Fail(json!({
        "_tag": "PullRequestOperationError", "operation": operation, "detail": detail,
    }))
}

fn unsupported() -> RpcError {
    RpcError::Fail(json!({"_tag": "PullRequestUnavailableError", "reason": "provider-unsupported"}))
}

/// `toPullRequestError`: why the host could not answer, as T3 puts it on the wire.
fn host_error(operation: &str, error: &SourceError) -> RpcError {
    let unusable = |reason: &str| {
        RpcError::Fail(json!({
            "_tag": "PullRequestUnavailableError", "reason": reason, "provider": PROVIDER,
            "requirement": error.to_string(),
        }))
    };
    match error {
        SourceError::CliMissing => unusable("cli-missing"),
        SourceError::NotSignedIn { .. } => unusable("cli-unauthenticated"),
        SourceError::UnknownProvider => unsupported(),
        SourceError::NotFound => RpcError::Fail(json!({
            "_tag": "PullRequestOperationError", "operation": operation,
            "detail": error.to_string(), "reason": "not-found",
        })),
        other => operation_error(operation, &other.to_string()),
    }
}

/// A pull request, and the project it is read through.
struct Routed {
    key: PullRequestKey,
    project: ProjectScope,
}

/// `requireProject`: the project that owns the reference's repository, else one on its host.
/// Any project can read github.com, whatever its own remote.
async fn route(
    orchestrator: &Orchestrator,
    reference: &PullRequestRef,
) -> Result<Routed, RpcError> {
    let projects = orchestrator
        .blocking(|store| store.shell_snapshot())
        .await
        .map_err(RpcError::defect)?
        .projects;
    let selected = projects.iter().find(|p| p.id == reference.project_id);
    let own = match selected {
        Some(p) => scope_of(&p.id, &p.title, &p.workspace_root).await,
        None => None,
    };
    let repository = reference.repository.trim();
    let owns = |project: &ProjectScope| project.scope.eq_ignore_ascii_case(repository);
    let routed = |project: ProjectScope, host: String| Routed {
        key: PullRequestKey {
            host,
            repository: repository.to_owned(),
            number: reference.number,
        }
        .normalized(),
        project,
    };
    let Some(host) = &reference.host else {
        let own = own.ok_or_else(unsupported)?;
        if !owns(&own) {
            return Err(operation_error(
                "resolveRepository",
                "The change request does not belong to the selected project.",
            ));
        }
        let host = own.host.clone();
        return Ok(routed(own, host));
    };
    let host = host.trim().to_lowercase();
    let own = own.filter(|project| project.host == host);
    if let Some(own) = own.clone().filter(owns) {
        return Ok(routed(own, host));
    }
    let mut on_host = own;
    for p in &projects {
        let Some(project) = scope_of(&p.id, &p.title, &p.workspace_root).await else {
            continue;
        };
        if project.host != host {
            continue;
        }
        if owns(&project) {
            return Ok(routed(project, host));
        }
        on_host.get_or_insert(project);
    }
    if let Some(project) = on_host {
        return Ok(routed(project, host));
    }
    match selected {
        Some(p) if host == "github.com" => {
            let project = ProjectScope {
                project_id: p.id.clone(),
                title: p.title.clone(),
                root: crate::workspace::expand_home(&p.workspace_root),
                host: host.clone(),
                scope: repository.to_lowercase(),
            };
            Ok(routed(project, host))
        }
        _ => Err(unsupported()),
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
                if input.files_viewed_only == Some(true) {
                    return Ok(Value::Null);
                }
                let key = match &input.reference {
                    Some(reference) => key_of(&o, reference).await,
                    None => None,
                };
                match key {
                    Some(key) => {
                        s.reads().invalidate(&key);
                        s.request_sync(&key);
                    }
                    None => {
                        s.reads().invalidate_all();
                        s.request_all();
                    }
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
                    s.reads().invalidate(&key);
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
        move |_, reference: PullRequestRef| {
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
                                == Some(kiln_protocol::orchestration::SettledOverride::Settled)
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
        move |_, input: ReadInput| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                let reference = input.unpinned()?;
                let root = o
                    .workspace_root_of(reference.project_id.as_str())
                    .await
                    .map_err(RpcError::defect)?;
                let key = key_of(&o, &reference).await.ok_or_else(|| {
                    operation_error("preview", "This project has no recognised remote.")
                })?;
                let url = format!(
                    "https://{}/{}/pull/{}",
                    key.host, key.repository, key.number
                );
                let cwd = crate::workspace::expand_home(&root);
                let summary = s
                    .source()
                    .summary(&cwd, &key, &url)
                    .await
                    .map_err(|error| host_error("preview", &error))?;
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

    let (o, s) = (orchestrator.clone(), sync.clone());
    registry.register_unary(
        "pullRequests.detail",
        AuthScope::OrchestrationRead,
        move |_, input: ReadInput| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                let reference = input.unpinned()?;
                let Routed { key, project } = route(&o, &reference).await?;
                let read = s
                    .reads()
                    .detail(&project.root, &key)
                    .await
                    .map_err(|error| host_error("detail", &error))?;
                Ok(PullRequestDetail {
                    provider: PROVIDER.to_owned(),
                    // Nothing here writes to the host, whatever the viewer may do there.
                    capabilities: PullRequestCapabilities {
                        checks_always_report: true,
                        ..Default::default()
                    },
                    viewer_permissions: PullRequestViewerPermissions::none(),
                    merge_capabilities: PullRequestMergeCapabilities::default(),
                    project_id: project.project_id,
                    project_title: project.title,
                    workspace_root: project.root.display().to_string(),
                    repository: reference.repository.trim().to_owned(),
                    number: key.number,
                    observed_at: Some(read.at_ms),
                    workflow_approvals_required: None,
                    facts: (*read.value).clone(),
                })
            }
        },
    );

    let (o, s) = (orchestrator.clone(), sync.clone());
    registry.register_unary(
        "pullRequests.checks",
        AuthScope::OrchestrationRead,
        move |_, input: ReadInput| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                let reference = input.unpinned()?;
                let Routed { key, project } = route(&o, &reference).await?;
                let read = s
                    .reads()
                    .checks(&project.root, &key)
                    .await
                    .map_err(|error| host_error("checks", &error))?;
                Ok(PullRequestChecks {
                    observed_at: Some(read.at_ms),
                    state: read.value.state,
                    checks: read.value.checks.clone(),
                    workflow_approvals_required: None,
                })
            }
        },
    );

    let (o, s) = (orchestrator.clone(), sync.clone());
    registry.register_unary(
        "pullRequests.activity",
        AuthScope::OrchestrationRead,
        move |_, input: ReadInput| {
            let (o, s) = (o.clone(), s.clone());
            async move {
                let reference = input.unpinned()?;
                let Routed { key, project } = route(&o, &reference).await?;
                let read = s
                    .reads()
                    .activity(&project.root, &key)
                    .await
                    .map_err(|error| host_error("activity", &error))?;
                Ok(read.value.activity.clone())
            }
        },
    );
}
