//! The issue tools of `/mcp` (`list_issues` … `list_thread_issues`), after
//! `apps/server/src/mcp/toolkits/issues/handlers.ts`.
//!
//! Linking and unlinking are commands on the thread, so they take the same path as the UI's. The
//! rest go through the [`crate::issues::IssueService`]. Failures use the orchestrator's
//! `OrchestratorMcpFailure` shape with T3's messages (T3 has a tagged error per case).

use kiln_mcp::input::*;
use kiln_mcp::{CallerContext, FailureCode, McpFailure, ToolResult};
use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::issue::{IssueDetail, IssueListState};
use kiln_protocol::orchestration::{Command, GITHUB_TRACKER, IssueLinkSource, ThreadIssueKey};
use serde_json::{Value, json};

use crate::issues::{IssueError, IssueRef, IssueService, ListInput, Resolved};
use crate::mcp_api::OrchestratorApi;
use crate::mcp_manage::{target_thread, within_limits};
use crate::pull_requests::NewIssue;

const PROJECT_REQUIRED: &str = "Pass projectId: this MCP client is not running inside a T3 thread.";

fn failure(error: IssueError) -> McpFailure {
    McpFailure::new(FailureCode::OrchestrationError, error.message())
}

impl OrchestratorApi {
    fn issue_service(&self) -> Result<&IssueService, McpFailure> {
        self.issues.as_ref().ok_or_else(|| {
            McpFailure::orchestration_error("Issue tracking is not supported by this server.")
        })
    }

    /// The project a key-only call reads: the one named, else the calling thread's.
    fn issue_project(
        caller: &CallerContext,
        named: Option<&ProjectId>,
    ) -> Result<ProjectId, McpFailure> {
        named
            .cloned()
            .or_else(|| caller.thread.as_ref().map(|t| t.project_id.clone()))
            .ok_or_else(|| McpFailure::target_required(PROJECT_REQUIRED))
    }

    /// `resolveTarget`: a URL is served by whichever project is a checkout of its repository
    /// (read-only when none is); a key is completed with the project's own repository.
    async fn resolve_issue_target(
        &self,
        caller: &CallerContext,
        target: &IssueTarget,
        default_project: Option<&ProjectId>,
    ) -> Result<(Resolved, Option<String>), McpFailure> {
        let issues = self.issue_service()?;
        if let Some(url) = &target.url {
            let preferred = target
                .project_id
                .clone()
                .or_else(|| default_project.cloned())
                .or_else(|| caller.thread.as_ref().map(|t| t.project_id.clone()));
            let resolved = issues
                .resolve_url(url, preferred.as_ref())
                .await
                .map_err(failure)?;
            return Ok((resolved, Some(url.trim().to_owned())));
        }
        let Some(key) = &target.key else {
            return Err(McpFailure::invalid_request(
                "Pass either url, or key (with projectId when not running inside a T3 thread).",
            ));
        };
        let project_id = target
            .project_id
            .clone()
            .or_else(|| default_project.cloned());
        let project_id = Self::issue_project(caller, project_id.as_ref())?;
        let scope = issues.project_scope(&project_id, None).await.map_err(|_| {
            McpFailure::invalid_request(format!(
                "Project {project_id} was not found or has no issue tracker."
            ))
        })?;
        let project = issues.project(&project_id).await.map_err(failure)?;
        Ok((
            Resolved {
                host: project.host.clone(),
                scope: scope.scope,
                key: key.trim().to_owned(),
                writable: true,
                project,
            },
            None,
        ))
    }

    fn issue_ref(resolved: &Resolved) -> IssueRef {
        IssueRef {
            project_id: resolved.project.project_id.clone(),
            tracker: GITHUB_TRACKER.into(),
            host: Some(resolved.host.clone()),
            scope: resolved.scope.clone(),
            key: resolved.key.clone(),
        }
    }

    /// How a tool names an issue back: enough to pass to any other issue tool. A write named by
    /// key alone never read the issue, so it has no URL.
    fn issue_identity(resolved: &Resolved, url: Option<&str>) -> Value {
        let mut identity = json!({
            "projectId": resolved.project.project_id, "tracker": GITHUB_TRACKER,
            "host": resolved.host, "scope": resolved.scope, "key": resolved.key,
        });
        if let Some(url) = url {
            identity["url"] = json!(url);
        }
        identity
    }

    async fn issue_thread(
        &self,
        caller: &CallerContext,
        asked: Option<&ThreadId>,
        writes: bool,
    ) -> Result<kiln_protocol::orchestration::ThreadProjection, McpFailure> {
        let thread_id = target_thread(caller, asked)?;
        let projection = self.projection(&thread_id).await?;
        if writes {
            within_limits(caller, &projection)?;
        }
        Ok(projection)
    }

    pub(crate) async fn issue_tools_impl(
        &self,
        caller: &CallerContext,
        call: IssueCall,
    ) -> ToolResult {
        match call {
            IssueCall::List {
                project_id,
                state,
                query,
                limit,
                cursors: _,
            } => {
                let project_id = Self::issue_project(caller, project_id.as_ref())?;
                let found = self
                    .issue_service()?
                    .list(&ListInput {
                        state: match state {
                            IssueListFilter::All => IssueListState::All,
                            IssueListFilter::Open => IssueListState::Open,
                            IssueListFilter::Closed => IssueListState::Closed,
                        },
                        project_id: Some(project_id),
                        query,
                        limit: limit.map(|l| l as usize),
                        ..ListInput::default()
                    })
                    .await
                    .map_err(failure)?;
                Ok(json!({
                    "issues": found.entries.iter().map(|entry| {
                        let s = &entry.summary;
                        json!({
                            "projectId": entry.project_id, "tracker": s.tracker, "host": s.host,
                            "scope": s.scope, "key": s.key, "url": s.url,
                            "displayKey": s.display_key, "title": s.title, "state": s.state,
                            "author": s.author.as_ref().map(|a| a.login.clone()),
                            "assignees": s.assignees.iter().map(|a| a.login.clone()).collect::<Vec<_>>(),
                            "labels": s.labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>(),
                            "updatedAt": s.updated_at, "commentCount": s.comment_count,
                        })
                    }).collect::<Vec<_>>(),
                    "nextCursors": {},
                    "errors": found.errors.iter().map(|e| json!({
                        "projectId": e.project_id, "message": e.message,
                    })).collect::<Vec<_>>(),
                }))
            }
            IssueCall::Read { target } => {
                let (resolved, url) = self.resolve_issue_target(caller, &target, None).await?;
                let detail = self
                    .issue_service()?
                    .detail(&Self::issue_ref(&resolved), false)
                    .await
                    .map_err(failure)?;
                Ok(read_result(&resolved, url.as_deref(), &detail))
            }
            IssueCall::Create {
                project_id,
                scope,
                title,
                body,
                labels,
                assignees,
            } => {
                let issues = self.issue_service()?;
                let project_id = Self::issue_project(caller, project_id.as_ref())?;
                let at = issues
                    .project_scope(&project_id, scope.as_deref())
                    .await
                    .map_err(failure)?;
                let created = issues
                    .create(
                        &at,
                        &NewIssue {
                            title,
                            body: body.unwrap_or_default(),
                            labels,
                            assignees,
                        },
                    )
                    .await
                    .map_err(failure)?;
                Ok(json!({
                    "projectId": project_id, "tracker": GITHUB_TRACKER,
                    "host": at.host, "scope": at.scope, "key": created.key,
                    "url": created.url, "displayKey": created.display_key,
                }))
            }
            IssueCall::Comment { target, body } => {
                let (resolved, url) = self.resolve_issue_target(caller, &target, None).await?;
                self.issue_service()?
                    .comment(&Self::issue_ref(&resolved), &body)
                    .await
                    .map_err(failure)?;
                Ok(Self::issue_identity(&resolved, url.as_deref()))
            }
            IssueCall::SetState { target, state } => {
                let (resolved, url) = self.resolve_issue_target(caller, &target, None).await?;
                self.issue_service()?
                    .set_state(&Self::issue_ref(&resolved), &state)
                    .await
                    .map_err(failure)?;
                Ok(Self::issue_identity(&resolved, url.as_deref()))
            }
            IssueCall::Link { thread_id, target } => {
                let thread = self.issue_thread(caller, thread_id.as_ref(), true).await?;
                let (resolved, url) = self
                    .resolve_issue_target(caller, &target, Some(&thread.thread.project_id))
                    .await?;
                // Reading the issue proves it exists and names it for the thread's row.
                let detail = self
                    .issue_service()?
                    .detail_of_resolved(&resolved)
                    .await
                    .map_err(failure)?;
                let url = url.unwrap_or_else(|| detail.summary.url.clone());
                let key = ThreadIssueKey {
                    tracker: GITHUB_TRACKER.into(),
                    host: resolved.host.clone(),
                    scope: resolved.scope.clone(),
                    key: resolved.key.clone(),
                };
                let linked = thread
                    .thread
                    .issues
                    .iter()
                    .flatten()
                    .any(|link| link.issue_key().same_as(&key));
                if !linked {
                    self.orchestrator
                        .dispatch(Command::ThreadIssueLink {
                            command_id: format!(
                                "server:thread-issue-link:{}:{}",
                                thread.thread.id,
                                uuid::Uuid::new_v4()
                            )
                            .into(),
                            thread_id: thread.thread.id.clone(),
                            tracker: key.tracker,
                            host: key.host,
                            scope: key.scope,
                            key: key.key,
                            project_id: resolved.project.project_id.clone(),
                            url: url.clone(),
                            display_key: detail.summary.display_key.clone(),
                            title: detail.summary.title.clone(),
                            source: IssueLinkSource::Agent,
                        })
                        .await
                        .map_err(|_| {
                            McpFailure::orchestration_error("Could not change the issue link.")
                        })?;
                }
                let mut result = Self::issue_identity(&resolved, Some(&url));
                result["alreadyLinked"] = json!(linked);
                Ok(result)
            }
            IssueCall::Unlink { thread_id, target } => {
                let thread = self.issue_thread(caller, thread_id.as_ref(), true).await?;
                let (resolved, _) = self
                    .resolve_issue_target(caller, &target, Some(&thread.thread.project_id))
                    .await?;
                let key = ThreadIssueKey {
                    tracker: GITHUB_TRACKER.into(),
                    host: resolved.host.clone(),
                    scope: resolved.scope.clone(),
                    key: resolved.key.clone(),
                };
                let existing = thread
                    .thread
                    .issues
                    .iter()
                    .flatten()
                    .find(|link| link.issue_key().same_as(&key));
                let Some(existing) = existing else {
                    let mut result = Self::issue_identity(&resolved, None);
                    result["wasLinked"] = json!(false);
                    return Ok(result);
                };
                let url = existing.url.clone();
                self.orchestrator
                    .dispatch(Command::ThreadIssueUnlink {
                        command_id: format!(
                            "server:thread-issue-unlink:{}:{}",
                            thread.thread.id,
                            uuid::Uuid::new_v4()
                        )
                        .into(),
                        thread_id: thread.thread.id.clone(),
                        tracker: key.tracker,
                        host: key.host,
                        scope: key.scope,
                        key: key.key,
                    })
                    .await
                    .map_err(|_| {
                        McpFailure::orchestration_error("Could not change the issue link.")
                    })?;
                let mut result = Self::issue_identity(&resolved, Some(&url));
                result["wasLinked"] = json!(true);
                Ok(result)
            }
            IssueCall::ListThread { thread_id } => {
                let thread = self.issue_thread(caller, thread_id.as_ref(), false).await?;
                Ok(list_thread_issues(&thread.thread))
            }
        }
    }
}

/// `listThreadIssues`: what a thread's links say, as they were made.
pub(crate) fn list_thread_issues(thread: &kiln_protocol::orchestration::AppThread) -> Value {
    json!({"issues": thread.issues.iter().flatten().map(|link| json!({
        "projectId": link.project_id, "tracker": link.tracker, "host": link.host,
        "scope": link.scope, "key": link.key, "url": link.url, "source": link.source,
        "displayKey": link.display_key, "title": link.title,
    })).collect::<Vec<_>>()})
}

fn read_result(resolved: &Resolved, url: Option<&str>, detail: &IssueDetail) -> Value {
    let s = &detail.summary;
    json!({
        "projectId": resolved.project.project_id, "tracker": GITHUB_TRACKER,
        "host": resolved.host, "scope": resolved.scope, "key": resolved.key,
        "url": url.unwrap_or(&s.url),
        "displayKey": s.display_key, "title": s.title, "state": s.state,
        "writable": detail.writable, "capabilities": detail.capabilities,
        "states": detail.states,
        "author": s.author.as_ref().map(|a| a.login.clone()),
        "assignees": s.assignees.iter().map(|a| a.login.clone()).collect::<Vec<_>>(),
        "labels": s.labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>(),
        "createdAt": s.created_at, "updatedAt": s.updated_at, "closedAt": s.closed_at,
        "body": detail.body,
        "comments": detail.comments.iter().map(|c| json!({
            "id": c.id, "author": c.author.as_ref().map(|a| a.login.clone()),
            "body": c.body, "createdAt": c.created_at,
        })).collect::<Vec<_>>(),
        "commentsTruncated": detail.comments_cursor.is_some(),
        "linkedPullRequests": detail.linked_pull_requests.iter().map(|pr| json!({
            "url": pr.url, "title": pr.title, "state": pr.state, "closesIssue": pr.closes_issue,
        })).collect::<Vec<_>>(),
    })
}
