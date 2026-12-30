//! The issue service (`IssueService.ts`): which project serves an issue, reads with a short
//! cache, and writes that invalidate it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kiln_protocol::ids::ProjectId;
use kiln_protocol::issue::{
    IssueCapabilities, IssueComment, IssueDetail, IssueListEntry, IssueListProjectError,
    IssueListState, IssueState, IssueTrackerSummary, IssueViewerPermissions,
};
use kiln_protocol::orchestration::{GITHUB_TRACKER, parse_issue_url};
use serde_json::{Value, json};

use crate::orchestrator::Orchestrator;
use crate::pull_requests::{
    CreatedIssue, IssueQuery, IssueRead, IssueTarget, NewIssue, SourceControl, SourceError,
};

/// How long a successful read answers the next one (`DETAIL_CACHE_TTL`).
const DETAIL_TTL: Duration = Duration::from_secs(30);
const DEFAULT_LIST_LIMIT: usize = 50;
/// Comments `issues.detail` carries; older ones come through `issues.comments`.
const COMMENT_PAGE: usize = 30;
/// A failing read waits this long, then twice as long after each further failure.
const FAILED_READ_BACKOFF: Duration = Duration::from_secs(60);
/// What the host could not find or this server cannot read waits this long.
pub const SLOW_READ_BACKOFF: Duration = Duration::from_secs(15 * 60);
/// A rate-limited host pauses this long (doubling per consecutive limit) when it names no reset.
const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(30);

/// Why an issue call failed: `IssueUnavailableError` and `IssueOperationError`.
#[derive(Clone, Debug, PartialEq)]
pub enum IssueError {
    /// `reason`: `tool-missing`, `unauthenticated` or `tracker-unsupported`.
    Unavailable { reason: &'static str },
    Operation {
        operation: &'static str,
        detail: String,
        /// `not-found`, `read-only` or `rate-limited`.
        reason: Option<&'static str>,
        retry_at: Option<i64>,
    },
}

impl IssueError {
    fn op(operation: &'static str, detail: impl Into<String>) -> Self {
        IssueError::Operation {
            operation,
            detail: detail.into(),
            reason: None,
            retry_at: None,
        }
    }

    fn not_found(operation: &'static str, detail: impl Into<String>) -> Self {
        IssueError::Operation {
            operation,
            detail: detail.into(),
            reason: Some("not-found"),
            retry_at: None,
        }
    }

    fn read_only(operation: &'static str) -> Self {
        IssueError::Operation {
            operation,
            detail: "This issue is outside every project's scope here, so it is read-only.".into(),
            reason: Some("read-only"),
            retry_at: None,
        }
    }

    fn unsupported() -> Self {
        IssueError::Unavailable {
            reason: "tracker-unsupported",
        }
    }

    fn from_source(operation: &'static str, error: &SourceError) -> Self {
        match error {
            SourceError::CliMissing => IssueError::Unavailable {
                reason: "tool-missing",
            },
            SourceError::NotSignedIn { .. } => IssueError::Unavailable {
                reason: "unauthenticated",
            },
            SourceError::NotFound => Self::not_found(
                operation,
                "GitHub could not find the issue, or the credential cannot see it.",
            ),
            SourceError::RateLimited { retry_at } => IssueError::Operation {
                operation,
                detail: error.to_string(),
                reason: Some("rate-limited"),
                retry_at: retry_at.map(|at| at.timestamp_millis()),
            },
            SourceError::UnknownProvider => Self::unsupported(),
            SourceError::Failed(message) => Self::op(operation, message.clone()),
        }
    }

    /// The tagged error T3 puts on the wire.
    pub fn to_json(&self) -> Value {
        match self {
            IssueError::Unavailable { reason } => {
                json!({"_tag": "IssueUnavailableError", "reason": reason})
            }
            IssueError::Operation {
                operation,
                detail,
                reason,
                retry_at,
            } => {
                let mut error = json!({
                    "_tag": "IssueOperationError", "operation": operation, "detail": detail,
                });
                if let Some(reason) = reason {
                    error["reason"] = json!(reason);
                }
                if let Some(retry_at) = retry_at {
                    error["retryAt"] = json!(retry_at);
                }
                error
            }
        }
    }

    /// `IssueUnavailableError.message` and `IssueOperationError.message`.
    pub fn message(&self) -> String {
        match self {
            IssueError::Unavailable { reason } => match *reason {
                "tool-missing" => {
                    "The tool this tracker is read through is not installed or set up."
                }
                "unauthenticated" => "This tracker has no working credentials.",
                _ => "Issues cannot be browsed for this project yet.",
            }
            .to_owned(),
            IssueError::Operation {
                operation, detail, ..
            } => format!("Issue operation {operation} failed: {detail}"),
        }
    }
}

/// A project and where its issues live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectScope {
    pub project_id: ProjectId,
    pub title: String,
    pub root: PathBuf,
    pub host: String,
    /// `owner/repo`, lower-cased.
    pub scope: String,
}

/// `IssueRef`: addresses one issue. `host` absent means the project's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueRef {
    pub project_id: ProjectId,
    pub tracker: String,
    pub host: Option<String>,
    pub scope: String,
    pub key: String,
}

/// A reference resolved to the project that serves it.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub project: ProjectScope,
    pub host: String,
    pub scope: String,
    pub key: String,
    /// False for an issue outside every project's scope.
    pub writable: bool,
}

impl Resolved {
    fn target(&self) -> IssueTarget {
        IssueTarget {
            host: self.host.clone(),
            scope: self.scope.clone(),
            key: self.key.clone(),
        }
    }
}

/// What `issues.list` asks for.
#[derive(Clone, Debug, Default)]
pub struct ListInput {
    pub state: IssueListState,
    pub project_id: Option<ProjectId>,
    pub exclude_project_ids: Vec<ProjectId>,
    pub host: Option<String>,
    pub limit: Option<usize>,
    pub query: Option<String>,
}

struct Cached {
    read: IssueRead,
    at_ms: i64,
}

#[derive(Clone, Copy)]
struct Failure {
    retry_at_ms: i64,
    backoff_ms: i64,
}

#[derive(Clone, Copy, Default)]
struct Pause {
    until_ms: i64,
    attempts: u32,
}

#[derive(Default)]
struct State {
    details: HashMap<String, Cached>,
    failed: HashMap<String, (Failure, IssueError)>,
    paused: HashMap<String, Pause>,
}

struct Inner {
    orchestrator: Orchestrator,
    source: Arc<dyn SourceControl>,
    state: Mutex<State>,
    /// How far ahead of the wall clock this service reads time; tests move it.
    skew_ms: AtomicI64,
}

/// The issue tracking service. Cheap to clone.
#[derive(Clone)]
pub struct IssueService {
    inner: Arc<Inner>,
}

fn ms(duration: Duration) -> i64 {
    duration.as_millis() as i64
}

impl IssueService {
    pub fn new(orchestrator: Orchestrator, source: Arc<dyn SourceControl>) -> Self {
        IssueService {
            inner: Arc::new(Inner {
                orchestrator,
                source,
                state: Mutex::new(State::default()),
                skew_ms: AtomicI64::new(0),
            }),
        }
    }

    /// Moves this service's clock forward, so a test can wait out a cache or a back-off.
    pub fn advance_clock(&self, by: Duration) {
        self.inner.skew_ms.fetch_add(ms(by), Ordering::Relaxed);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> i64 {
        Utc::now().timestamp_millis() + self.inner.skew_ms.load(Ordering::Relaxed)
    }

    // --- projects ------------------------------------------------------------------------

    /// The project's issue scope, from its checkout's remote.
    pub async fn project(&self, project_id: &ProjectId) -> Result<ProjectScope, IssueError> {
        let shells = self.shells().await?;
        let shell = shells
            .iter()
            .find(|shell| &shell.id == project_id)
            .ok_or_else(IssueError::unsupported)?;
        scope_of(&shell.id, &shell.title, &shell.workspace_root)
            .await
            .ok_or_else(IssueError::unsupported)
    }

    async fn shells(&self) -> Result<Vec<kiln_protocol::orchestration::ProjectShell>, IssueError> {
        let snapshot = self
            .inner
            .orchestrator
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(|_| IssueError::op("listProjects", "The project list could not be read."))?;
        Ok(snapshot.projects)
    }

    /// Every project whose remote is a GitHub repository.
    async fn supported(&self) -> Result<Vec<ProjectScope>, IssueError> {
        let mut found = vec![];
        for shell in self.shells().await? {
            if let Some(scope) = scope_of(&shell.id, &shell.title, &shell.workspace_root).await {
                found.push(scope);
            }
        }
        Ok(found)
    }

    /// `requireProject`: the project that serves a reference, and whether the reference is one
    /// of its own scopes. Another repository on the same host is served read-only.
    async fn require(&self, reference: &IssueRef) -> Result<Resolved, IssueError> {
        if reference.tracker != GITHUB_TRACKER {
            return Err(IssueError::unsupported());
        }
        let project = self.project(&reference.project_id).await?;
        let host = reference
            .host
            .as_deref()
            .map(|h| h.trim().to_lowercase())
            .unwrap_or_else(|| project.host.clone());
        if host != project.host {
            return Err(IssueError::unsupported());
        }
        // The key goes to `gh` as an argument: only an issue number may.
        if !reference.key.is_empty() && !reference.key.bytes().all(|b| b.is_ascii_digit()) {
            return Err(IssueError::not_found(
                "resolveUrl",
                "An issue is named by its number.",
            ));
        }
        let scope = reference.scope.trim().to_owned();
        let writable = scope.eq_ignore_ascii_case(&project.scope);
        Ok(Resolved {
            host,
            scope,
            key: reference.key.trim().to_owned(),
            writable,
            project,
        })
    }

    async fn require_writable(
        &self,
        reference: &IssueRef,
        operation: &'static str,
    ) -> Result<Resolved, IssueError> {
        let resolved = self.require(reference).await?;
        if resolved.writable {
            Ok(resolved)
        } else {
            Err(IssueError::read_only(operation))
        }
    }

    /// `projectScope`: where a key-only reference is read, or a new issue filed.
    pub async fn project_scope(
        &self,
        project_id: &ProjectId,
        scope: Option<&str>,
    ) -> Result<IssueRef, IssueError> {
        let project = self.project(project_id).await?;
        if let Some(named) = scope.map(str::trim)
            && !named.eq_ignore_ascii_case(&project.scope)
        {
            return Err(IssueError::not_found(
                "scope",
                format!(
                    "This project does not track {named}. Use one of: {}.",
                    project.scope
                ),
            ));
        }
        Ok(IssueRef {
            project_id: project.project_id,
            tracker: GITHUB_TRACKER.into(),
            host: Some(project.host),
            scope: project.scope,
            key: String::new(),
        })
    }

    /// `resolveUrl`: the project that serves an issue URL, preferring the one that owns its
    /// repository, then `preferred`, and reading it read-only through another on the same host.
    pub async fn resolve_url(
        &self,
        url: &str,
        preferred: Option<&ProjectId>,
    ) -> Result<Resolved, IssueError> {
        let key = parse_issue_url(url).ok_or_else(|| {
            IssueError::not_found("resolveUrl", "This is not a recognised issue URL.")
        })?;
        let on_host: Vec<ProjectScope> = self
            .supported()
            .await?
            .into_iter()
            .filter(|project| project.host == key.host)
            .collect();
        let prefer = |projects: Vec<&ProjectScope>| {
            projects
                .iter()
                .find(|p| Some(&p.project_id) == preferred)
                .or(projects.first())
                .map(|p| (*p).clone())
        };
        let own = prefer(on_host.iter().filter(|p| p.scope == key.scope).collect());
        let (project, writable) = match own {
            Some(own) => (own, true),
            None => (
                prefer(on_host.iter().collect()).ok_or_else(|| {
                    IssueError::op(
                        "resolveUrl",
                        format!(
                            "No project in T3 Code is on {}. Add any {} project to read its issues.",
                            key.host, key.host
                        ),
                    )
                })?,
                false,
            ),
        };
        Ok(Resolved {
            host: key.host,
            scope: key.scope,
            key: key.key,
            writable,
            project,
        })
    }

    // --- reads ---------------------------------------------------------------------------

    /// One issue and its comments, from the cache while it is fresh, else from the host. A
    /// failing issue is not asked again until its back-off ends (`refresh` asks anyway, unless
    /// the host is rate limiting).
    async fn read(
        &self,
        resolved: &Resolved,
        operation: &'static str,
        refresh: bool,
    ) -> Result<IssueRead, IssueError> {
        let target = resolved.target();
        let id = target.id();
        let now = self.now();
        {
            let mut state = self.state();
            if refresh {
                state.details.remove(&id);
            }
            if let Some(cached) = state.details.get(&id)
                && now - cached.at_ms < ms(DETAIL_TTL)
            {
                return Ok(cached.read.clone());
            }
            if let Some(pause) = state.paused.get(&resolved.host)
                && now < pause.until_ms
            {
                return Err(IssueError::Operation {
                    operation,
                    detail: SourceError::RateLimited { retry_at: None }.to_string(),
                    reason: Some("rate-limited"),
                    retry_at: Some(pause.until_ms),
                });
            }
            if !refresh
                && let Some((failure, error)) = state.failed.get(&id)
                && now < failure.retry_at_ms
            {
                return Err(error.clone());
            }
        }
        match self
            .inner
            .source
            .issue(&resolved.project.root, &target)
            .await
        {
            Ok(read) => {
                let mut state = self.state();
                state.failed.remove(&id);
                state.paused.remove(&resolved.host);
                state.details.insert(
                    id,
                    Cached {
                        read: read.clone(),
                        at_ms: now,
                    },
                );
                Ok(read)
            }
            Err(error) => {
                self.record_failure(&resolved.host, &id, &error);
                Err(IssueError::from_source(operation, &error))
            }
        }
    }

    fn record_failure(&self, host: &str, id: &str, error: &SourceError) {
        let now = self.now();
        let mut state = self.state();
        if let SourceError::RateLimited { retry_at } = error {
            let pause = state.paused.entry(host.to_owned()).or_default();
            pause.attempts += 1;
            let cooldown = ms(RATE_LIMIT_COOLDOWN) << (pause.attempts - 1).min(5);
            let until = retry_at
                .map(|at: DateTime<Utc>| at.timestamp_millis())
                .unwrap_or(now + cooldown.min(ms(SLOW_READ_BACKOFF)));
            pause.until_ms = until;
            return;
        }
        let backoff = if error.is_unavailable() {
            ms(SLOW_READ_BACKOFF)
        } else {
            let previous = state.failed.get(id).map(|(f, _)| f.backoff_ms);
            previous
                .map(|b| (b * 2).min(ms(SLOW_READ_BACKOFF)))
                .unwrap_or(ms(FAILED_READ_BACKOFF))
        };
        state.failed.insert(
            id.to_owned(),
            (
                Failure {
                    retry_at_ms: now + backoff,
                    backoff_ms: backoff,
                },
                IssueError::from_source("detail", error),
            ),
        );
    }

    fn invalidate(&self, resolved: &Resolved) {
        let id = resolved.target().id();
        let mut state = self.state();
        state.details.remove(&id);
        state.failed.remove(&id);
    }

    fn detail_of(&self, resolved: &Resolved, read: IssueRead) -> IssueDetail {
        let total = read.comments.len();
        let start = total.saturating_sub(COMMENT_PAGE);
        let mut summary = read.summary;
        // The reference's own spelling of the scope, as T3 reports the scope it served.
        summary.host = resolved.host.clone();
        summary.scope = resolved.scope.clone();
        IssueDetail {
            summary,
            project_id: resolved.project.project_id.clone(),
            project_title: resolved.project.title.clone(),
            writable: resolved.writable,
            capabilities: IssueCapabilities::GITHUB,
            viewer_permissions: IssueViewerPermissions {
                set_state: resolved.writable,
                comment: true,
                edit: false,
                labels: false,
                assignees: false,
            },
            states: IssueState::github_states(),
            viewer: None,
            body: read.body,
            reactions: None,
            comments: read.comments[start..].to_vec(),
            comments_cursor: (start > 0).then(|| start.to_string()),
            events: vec![],
            linked_pull_requests: vec![],
        }
    }

    /// `issues.detail`.
    pub async fn detail(
        &self,
        reference: &IssueRef,
        refresh: bool,
    ) -> Result<IssueDetail, IssueError> {
        let resolved = self.require(reference).await?;
        let read = self.read(&resolved, "detail", refresh).await?;
        Ok(self.detail_of(&resolved, read))
    }

    /// A URL or key resolved, and the issue read once: what a thread link names it by.
    pub async fn detail_of_resolved(&self, resolved: &Resolved) -> Result<IssueDetail, IssueError> {
        let read = self.read(resolved, "detail", false).await?;
        Ok(self.detail_of(resolved, read))
    }

    /// `issues.comments`: one page of older comments. The cursor is where the page ends.
    pub async fn comments(
        &self,
        reference: &IssueRef,
        cursor: &str,
    ) -> Result<(Vec<IssueComment>, Option<String>), IssueError> {
        let resolved = self.require(reference).await?;
        let end: usize = cursor
            .parse()
            .map_err(|_| IssueError::op("comments", "That is not a comments cursor."))?;
        let read = self.read(&resolved, "comments", false).await?;
        let end = end.min(read.comments.len());
        let start = end.saturating_sub(COMMENT_PAGE);
        Ok((
            read.comments[start..end].to_vec(),
            (start > 0).then(|| start.to_string()),
        ))
    }

    /// `issues.list`: every supported project's repository, read once each.
    pub async fn list(&self, input: &ListInput) -> Result<ListResult, IssueError> {
        let mut scopes: BTreeMap<(String, String), ProjectScope> = BTreeMap::new();
        let mut project_count = 0u64;
        for project in self.supported().await? {
            if input
                .project_id
                .as_ref()
                .is_some_and(|id| id != &project.project_id)
                || input.exclude_project_ids.contains(&project.project_id)
                || input
                    .host
                    .as_deref()
                    .is_some_and(|h| !h.eq_ignore_ascii_case(&project.host))
            {
                continue;
            }
            project_count += 1;
            // Worktrees of one repository are separate projects; read each repository once.
            scopes
                .entry((project.host.clone(), project.scope.clone()))
                .or_insert(project);
        }
        if input.project_id.is_some() && scopes.is_empty() {
            return Err(IssueError::unsupported());
        }
        let limit = input.limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, 200);
        let query = IssueQuery {
            state: input.state,
            query: input.query.clone(),
            limit,
        };
        let mut entries: Vec<IssueListEntry> = vec![];
        let mut errors: Vec<IssueListProjectError> = vec![];
        let mut hosts: BTreeMap<String, (u64, Option<String>)> = BTreeMap::new();
        for project in scopes.values() {
            let host = hosts.entry(project.host.clone()).or_default();
            host.0 += 1;
            let now = self.now();
            let paused = self
                .state()
                .paused
                .get(&project.host)
                .is_some_and(|pause| now < pause.until_ms);
            let answer = if paused {
                Err(SourceError::RateLimited { retry_at: None })
            } else {
                self.inner
                    .source
                    .issues(&project.root, &project.host, &project.scope, &query)
                    .await
            };
            match answer {
                Ok(rows) => {
                    entries.extend(rows.into_iter().map(|summary| IssueListEntry {
                        summary,
                        project_id: project.project_id.clone(),
                        project_title: project.title.clone(),
                    }));
                }
                Err(error) => {
                    // Only a rate limit is remembered: a listing has no per-issue back-off.
                    if !paused && matches!(error, SourceError::RateLimited { .. }) {
                        self.record_failure(&project.host, "", &error);
                    }
                    if error.is_unavailable() {
                        host.1 = Some(IssueError::from_source("list", &error).message());
                    }
                    errors.push(IssueListProjectError {
                        project_id: project.project_id.clone(),
                        project_title: project.title.clone(),
                        message: IssueError::from_source("list", &error).message(),
                    });
                }
            }
        }
        entries.sort_by(|a, b| {
            b.summary
                .updated_at
                .cmp(&a.summary.updated_at)
                .then_with(|| a.summary.key.cmp(&b.summary.key))
        });
        let _ = project_count;
        let trackers = hosts
            .into_iter()
            .map(|(host, (count, unusable))| IssueTrackerSummary {
                tracker: GITHUB_TRACKER.into(),
                host,
                project_count: count,
                capabilities: Some(IssueCapabilities::GITHUB),
                configured: unusable.is_none(),
                detail: unusable,
            })
            .collect();
        Ok(ListResult {
            trackers,
            entries,
            errors,
            scopes: scopes.values().cloned().collect(),
        })
    }

    // --- writes --------------------------------------------------------------------------

    pub async fn create(
        &self,
        scope: &IssueRef,
        issue: &NewIssue,
    ) -> Result<CreatedIssue, IssueError> {
        let resolved = self.require_writable(scope, "create").await?;
        self.inner
            .source
            .create_issue(
                &resolved.project.root,
                &resolved.host,
                &resolved.scope,
                issue,
            )
            .await
            .map_err(|error| IssueError::from_source("create", &error))
    }

    pub async fn comment(&self, reference: &IssueRef, body: &str) -> Result<(), IssueError> {
        let resolved = self.require_writable(reference, "comment").await?;
        if body.trim().is_empty() {
            return Err(IssueError::op("comment", "A comment needs some text."));
        }
        let outcome = self
            .inner
            .source
            .comment_on_issue(&resolved.project.root, &resolved.target(), body)
            .await;
        self.invalidate(&resolved);
        outcome.map_err(|error| IssueError::from_source("comment", &error))
    }

    /// Moves the issue to the state named `state` (one of [`IssueState::github_states`]).
    pub async fn set_state(&self, reference: &IssueRef, state: &str) -> Result<(), IssueError> {
        let resolved = self.require_writable(reference, "setState").await?;
        let wanted = IssueState::github_states()
            .into_iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(state.trim()))
            .ok_or_else(|| {
                IssueError::op(
                    "setState",
                    format!(
                        "This issue cannot be moved to {state}. Use one of: {}.",
                        IssueState::github_states()
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
            })?;
        let outcome = self
            .inner
            .source
            .set_issue_state(&resolved.project.root, &resolved.target(), &wanted)
            .await;
        self.invalidate(&resolved);
        outcome.map_err(|error| IssueError::from_source("setState", &error))
    }
}

/// What `issues.list` found.
pub struct ListResult {
    pub trackers: Vec<IssueTrackerSummary>,
    pub entries: Vec<IssueListEntry>,
    pub errors: Vec<IssueListProjectError>,
    pub scopes: Vec<ProjectScope>,
}

/// The project's GitHub repository, from its checkout's remotes.
pub(crate) async fn scope_of(
    project_id: &ProjectId,
    title: &str,
    root: &str,
) -> Option<ProjectScope> {
    if root.is_empty() {
        return None;
    }
    let root = crate::workspace::expand_home(root);
    let identity = kiln_git::identity::resolve_repository_identity(&root).await?;
    if identity.provider.as_deref().is_some_and(|p| p != "github") {
        return None;
    }
    let (host, repository) = identity.canonical_key.split_once('/')?;
    // Only GitHub's issues are served here; a host nobody names as GitHub is not guessed at.
    if identity.provider.is_none() && host != "github.com" {
        return None;
    }
    Some(ProjectScope {
        project_id: project_id.clone(),
        title: title.to_owned(),
        root,
        host: host.to_owned(),
        scope: repository.to_lowercase(),
    })
}
