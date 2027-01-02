//! Pure translation between the wire model (`kiln-protocol`, what any T3 server speaks) and the
//! view-model the UI renders. No I/O: every function here is tested with payloads from the
//! protocol crate's fixtures.

use chrono::{DateTime, Utc};
use kiln_client::supervisor::ConnectionState as Supervised;
use kiln_domain::pull_request_watch::Told;
use kiln_protocol::ids as wire_ids;
use kiln_protocol::orchestration as wire;
use kiln_protocol::project as wire_project;
use serde_json::Value;

use crate::model::REFS_PAGE_SIZE;
use crate::model::background::{BackgroundKind, BackgroundTask};
use crate::model::diff::DiffRequest;
use crate::model::projects::comparable;
use crate::model::question::answers_to_json;
use crate::model::{
    ApprovalDecision, ApprovalOption, ApprovalState, ArchivedSnapshot, BadgeKind,
    BranchPullRequest, ChangedFile, Command, ConnectionState, DefaultWorkspace, DirectoryEntry,
    DirectoryListing, EntryKind, Environment, EnvironmentId, EnvironmentKind, FileBody, FileEntry,
    GitRef, Handoff, HandoffEndpoint, ItemId, ItemKind, ModelSelection, NoticeTone, PendingRequest,
    PlanStep, PlanStepStatus, Project, ProjectChange, ProjectId, ProjectScript, ProjectSettings,
    ProviderKind, PullRequestBadge, PullRequestRef, PullRequestState, Question, QuestionOption,
    QuestionState, RefList, RequestId, RevertPoint, RuntimeMode, SecretAnswer, SecretCard,
    SecretCardField, SecretCardStatus, SessionStatus, SubagentStatus, TaskCard, ThreadActivity,
    ThreadCheckpoints, ThreadId, ThreadPullRequests, ThreadShell, ToolCallKind, ToolStatus,
    TranscriptItem, TurnChanges, TurnRef, UsageLimitHit, WorkspacePlan,
};
use crate::model::{
    DelegatedFrom, Lineage, QueuedMessage, RemoteTask, SendMode, Task, TaskStatus, ThreadQueue,
};
use crate::model::{IssueRef, IssueStatus, IssueTone, ThreadIssues};
use kiln_protocol::composer_context::Excerpt;
use kiln_protocol::terminal_thread;

// ---- environments, projects, threads ---------------------------------------------------

pub fn connection(state: &Supervised) -> ConnectionState {
    match state {
        Supervised::Offline => ConnectionState::Disconnected,
        Supervised::Connecting { .. } => ConnectionState::Connecting,
        Supervised::Ready => ConnectionState::Connected,
        Supervised::Backoff { .. } => ConnectionState::Backoff,
        Supervised::AuthFailed { .. } => ConnectionState::AuthFailed,
    }
}

pub fn environment(
    id: &str,
    label: &str,
    kind: EnvironmentKind,
    state: &Supervised,
) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: label.to_owned(),
        kind,
        connection: connection(state),
        scratch_root: None,
        pull_request_watch: false,
        pull_request_checks: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    }
}

/// Whether a server's descriptor says it can do `name`.
pub fn capability(capabilities: &std::collections::BTreeMap<String, Value>, name: &str) -> bool {
    capabilities.get(name).and_then(Value::as_bool) == Some(true)
}

/// What a server's descriptor says of its Terminal threads (Kiln-only). One it cannot make sense
/// of counts as none.
pub fn terminal_threads(
    capabilities: &std::collections::BTreeMap<String, Value>,
) -> Option<terminal_thread::Support> {
    serde_json::from_value(capabilities.get(terminal_thread::CAPABILITY)?.clone()).ok()
}

/// What a server's descriptor says of its scheduled tasks. Absent means unsupported.
pub fn task_support(
    capabilities: &std::collections::BTreeMap<String, Value>,
) -> crate::model::TaskSupport {
    let on = |flag: &str| capability(capabilities, flag);
    crate::model::TaskSupport {
        once: on("oneTimeSchedules"),
        thread_modes: on("scheduledTaskThreadModes"),
    }
}

pub fn project(environment_id: &EnvironmentId, shell: &wire::ProjectShell) -> Project {
    Project {
        id: ProjectId::new(shell.id.as_str()),
        environment_id: environment_id.clone(),
        name: shell.title.clone(),
        workspace_root: shell.workspace_root.clone(),
        archived: matches!(&shell.archived_at, Some(Some(_))),
        repository_key: repository_key(shell),
        repository_name: repository_info(shell, "displayName"),
        repository_at_root: repository_at_root(shell),
        default_workspace: match shell.default_thread_env_mode {
            Some(Some(wire::ThreadEnvMode::Local)) => Some(DefaultWorkspace::Local),
            Some(Some(wire::ThreadEnvMode::Worktree)) => Some(DefaultWorkspace::Worktree),
            _ => None,
        },
        pinned: matches!(&shell.pinned_at, Some(Some(_))),
        settings: project_settings(shell),
    }
}

fn project_settings(shell: &wire::ProjectShell) -> ProjectSettings {
    ProjectSettings {
        default_model: shell.default_model_selection.as_ref().map(model_selection),
        auto_pull: shell.auto_pull.unwrap_or(false),
        scripts: shell.scripts.iter().map(project_script).collect(),
    }
}

fn wire_thread_env_mode(mode: DefaultWorkspace) -> wire::ThreadEnvMode {
    match mode {
        DefaultWorkspace::Local => wire::ThreadEnvMode::Local,
        DefaultWorkspace::Worktree => wire::ThreadEnvMode::Worktree,
    }
}

/// A script, keeping the keys this app does not edit in `extra`.
fn project_script(script: &wire::ProjectScript) -> ProjectScript {
    let mut extra = match serde_json::to_value(script) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let text = |extra: &mut serde_json::Map<String, Value>, key: &str| {
        extra
            .remove(key)
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    ProjectScript {
        id: text(&mut extra, "id"),
        name: text(&mut extra, "name"),
        command: text(&mut extra, "command"),
        icon: text(&mut extra, "icon"),
        run_on_worktree_create: extra
            .remove("runOnWorktreeCreate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        extra,
    }
}

/// The wire script for an edited one; `None` when it is not a valid script (an unknown icon).
fn wire_script(script: &ProjectScript) -> Option<wire::ProjectScript> {
    let mut value = script.extra.clone();
    value.insert("id".into(), script.id.clone().into());
    value.insert("name".into(), script.name.clone().into());
    value.insert("command".into(), script.command.clone().into());
    value.insert("icon".into(), script.icon.clone().into());
    value.insert(
        "runOnWorktreeCreate".into(),
        script.run_on_worktree_create.into(),
    );
    serde_json::from_value(Value::Object(value)).ok()
}

/// The archived threads of an environment from `orchestration.getArchivedShellSnapshot`.
pub fn archived_snapshot(
    environment_id: &EnvironmentId,
    result: &Value,
) -> Result<ArchivedSnapshot, String> {
    let projects: Vec<wire::ProjectShell> = serde_json::from_value(result["projects"].clone())
        .map_err(|e| format!("Unreadable archived projects: {e}"))?;
    let threads: Vec<wire::ThreadShell> = serde_json::from_value(result["threads"].clone())
        .map_err(|e| format!("Unreadable archived threads: {e}"))?;
    Ok(ArchivedSnapshot {
        projects: projects
            .iter()
            .map(|p| project(environment_id, p))
            .collect(),
        threads: threads.iter().map(|t| thread_shell(t, true)).collect(),
    })
}

/// T3's `repositoryGroupingKeyOf`: what names the same repository on every machine. A fork's
/// own remote (`origin`) wins over the remote the repository was identified by.
fn repository_key(shell: &wire::ProjectShell) -> Option<String> {
    let identity = shell.repository_identity.as_ref()?.as_ref()?;
    let key = |value: &Value| {
        value
            .get("canonicalKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_owned)
    };
    identity
        .get("origin")
        .and_then(key)
        .or_else(|| key(identity))
}

/// A text field of the identity the repository key came from (the fork's origin when it has
/// one, as `repositoryGroupingDisplayNameOf`).
fn repository_info(shell: &wire::ProjectShell, field: &str) -> Option<String> {
    let identity = shell.repository_identity.as_ref()?.as_ref()?;
    let text = |value: &Value| {
        value
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    match identity.get("origin").filter(|o| o.is_object()) {
        Some(origin) => text(origin).or_else(|| {
            origin
                .get("canonicalKey")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        None => text(identity),
    }
}

/// Whether the project's folder is the repository's top level.
fn repository_at_root(shell: &wire::ProjectShell) -> bool {
    shell
        .repository_identity
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|i| i.get("rootPath"))
        .and_then(Value::as_str)
        .is_some_and(|root| comparable(root) == comparable(&shell.workspace_root))
}

/// The provider a model selection belongs to.
pub fn provider_kind(instance_id: &str) -> ProviderKind {
    ProviderKind::from_instance(instance_id)
}

pub fn model_selection(wire: &wire::ModelSelection) -> ModelSelection {
    ModelSelection {
        provider: provider_kind(wire.instance_id.as_str()),
        instance_id: wire.instance_id.as_str().to_owned(),
        model: wire.model.clone(),
        options: wire
            .options
            .as_ref()
            .map(option_selections)
            .unwrap_or_default(),
    }
}

pub use crate::model::prefs::parse_options as option_selections;

/// The wire selection for the composer's choice. When it is the one the thread already has, the
/// server's own selection (instance id, options) is sent back untouched.
pub fn wire_model_selection(
    choice: &ModelSelection,
    current: Option<&wire::ModelSelection>,
) -> wire::ModelSelection {
    if let Some(current) = current
        && model_selection(current) == *choice
    {
        return current.clone();
    }
    wire::ModelSelection {
        instance_id: choice.instance_id.as_str().into(),
        model: choice.model.clone(),
        options: (!choice.options.is_empty())
            .then(|| crate::model::prefs::options_json(&choice.options)),
    }
}

fn runtime_mode(mode: wire::RuntimeMode) -> RuntimeMode {
    match mode {
        wire::RuntimeMode::ApprovalRequired => RuntimeMode::ApprovalRequired,
        wire::RuntimeMode::AutoAcceptEdits => RuntimeMode::AutoAcceptEdits,
        wire::RuntimeMode::Auto => RuntimeMode::Auto,
        wire::RuntimeMode::FullAccess => RuntimeMode::FullAccess,
    }
}

fn wire_runtime_mode(mode: RuntimeMode) -> wire::RuntimeMode {
    match mode {
        RuntimeMode::ApprovalRequired => wire::RuntimeMode::ApprovalRequired,
        RuntimeMode::AutoAcceptEdits => wire::RuntimeMode::AutoAcceptEdits,
        RuntimeMode::Auto => wire::RuntimeMode::Auto,
        RuntimeMode::FullAccess => wire::RuntimeMode::FullAccess,
    }
}

fn session_status(status: wire::ShellThreadStatus) -> Option<SessionStatus> {
    use wire::ShellThreadStatus as S;
    match status {
        S::Idle => None,
        S::Preparing | S::Queued | S::Starting => Some(SessionStatus::Starting),
        S::Running | S::Waiting => Some(SessionStatus::Running),
        S::Completed | S::RolledBack => Some(SessionStatus::Ready),
        S::Interrupted => Some(SessionStatus::Interrupted),
        S::Cancelled => Some(SessionStatus::Stopped),
        S::Failed => Some(SessionStatus::Error),
    }
}

fn shell_task_status(shell: &wire::ThreadShell) -> TaskStatus {
    use wire::{RunStatus as R, ShellThreadStatus as S};
    match shell.activity_run_status.flatten() {
        Some(R::Preparing | R::Starting) => TaskStatus::Starting,
        Some(R::Queued) => TaskStatus::Queued,
        Some(R::Running) => TaskStatus::Working,
        Some(R::Waiting) => TaskStatus::Waiting,
        _ => match shell.status {
            S::Idle => TaskStatus::Idle,
            S::Preparing | S::Starting => TaskStatus::Starting,
            S::Queued => TaskStatus::Queued,
            S::Running => TaskStatus::Working,
            S::Waiting => TaskStatus::Waiting,
            S::Completed => TaskStatus::Done,
            S::Interrupted | S::Cancelled => TaskStatus::Cancelled,
            S::Failed => TaskStatus::Failed,
            S::RolledBack => TaskStatus::Reverted,
        },
    }
}

fn at(timestamp: kiln_protocol::time::Timestamp) -> DateTime<Utc> {
    timestamp.as_datetime()
}

pub fn thread_shell(shell: &wire::ThreadShell, archived: bool) -> ThreadShell {
    ThreadShell {
        id: ThreadId::new(shell.id.as_str()),
        project_id: ProjectId::new(shell.project_id.as_str()),
        title: shell.title.clone(),
        session: session_status(shell.status),
        has_pending_approval: shell.pending_runtime_request.is_some(),
        last_error: shell.last_error.clone().flatten(),
        created_at: at(shell.created_at),
        updated_at: at(shell.updated_at),
        branch: shell.branch.clone(),
        worktree_path: shell.worktree_path.clone(),
        model: model_selection(&shell.model_selection),
        runtime_mode: runtime_mode(shell.runtime_mode),
        archived: archived || shell.archived_at.is_some(),
        activity: thread_activity(shell),
        pull_requests: pull_requests(shell),
        issues: issues(shell),
        lineage: lineage(shell),
    }
}

/// Whose child the thread is: the wire `lineage` and `delegatedFrom`, which are what T3 itself
/// keys its thread lists on.
fn lineage(shell: &wire::ThreadShell) -> Lineage {
    Lineage {
        parent: shell
            .lineage
            .parent_thread_id
            .as_ref()
            .map(|id| ThreadId::new(id.as_str())),
        subagent: shell.lineage.relationship_to_parent == Some(wire::ThreadRelationship::Subagent),
        launcher_node: match &shell.forked_from {
            Some(wire::ThreadForkedFrom::Node { node_id }) => Some(node_id.as_str().to_owned()),
            _ => None,
        },
        side_chat: shell.lineage.side_chat == Some(true),
        workflow_step: shell.lineage.workflow_step == Some(true),
        provider_created: shell.creation_source == wire::CreationSource::Provider,
        delegated_from: shell
            .delegated_from
            .as_ref()
            .and_then(|from| from.as_ref())
            .map(|from| DelegatedFrom {
                environment_id: EnvironmentId::new(from.environment_id.as_str()),
                thread_id: ThreadId::new(from.thread_id.as_str()),
                title: from.title.clone(),
            }),
    }
}

/// How reading a linked environment's thread is going, for [`Update::LinkedRead`].
pub fn linked_read(state: &kiln_client::linked::LinkedThreadState) -> crate::model::LinkedRead {
    use crate::model::{LinkedHistory, LinkedRead};
    use kiln_client::linked::HistoryLoad;
    // `isLinkedThreadWorking`: a run that has not reached an end.
    let working = state.projection.as_ref().is_some_and(|projection| {
        projection.runs.iter().any(|run| {
            matches!(
                run.status,
                wire::RunStatus::Queued
                    | wire::RunStatus::Preparing
                    | wire::RunStatus::Starting
                    | wire::RunStatus::Running
                    | wire::RunStatus::Waiting
            )
        })
    });
    LinkedRead {
        live: state.status == kiln_client::shell::SyncStatus::Live,
        error: state.error.clone(),
        working,
        title: state
            .projection
            .as_ref()
            .map(|projection| projection.thread.title.clone())
            .filter(|title| !title.trim().is_empty()),
        more_history: state.history_cursor.is_some(),
        history: match state.history {
            HistoryLoad::Idle => LinkedHistory::Idle,
            HistoryLoad::Loading => LinkedHistory::Loading,
            HistoryLoad::Failed => LinkedHistory::Failed,
        },
        loaded: state.projection.is_some(),
    }
}

/// Where a provider-native subagent's work stands: its thread's last runless `root_turn`
/// (`deriveProviderSubagentStatus`). `None` for any other thread, and until that node arrives.
pub fn subagent_run(
    projection: &wire::ThreadProjection,
) -> Option<crate::model::subagent_bar::SubagentRun> {
    use crate::model::subagent_bar::{SubagentRun, SubagentState as S};
    use wire::NodeStatus as N;
    let thread = &projection.thread;
    if thread.lineage.relationship_to_parent != Some(wire::ThreadRelationship::Subagent)
        || thread.creation_source != wire::CreationSource::Provider
    {
        return None;
    }
    let node = projection
        .nodes
        .iter()
        .rfind(|node| node.kind == wire::NodeKind::RootTurn && node.run_id.is_none())?;
    Some(SubagentRun {
        state: match node.status {
            N::Idle => S::Idle,
            N::Pending | N::Running => S::Working,
            N::Waiting => S::Waiting,
            N::Completed => S::Completed,
            N::Interrupted => S::Interrupted,
            N::Failed => S::Failed,
            N::Cancelled | N::RolledBack => S::Cancelled,
        },
        started_at: node.started_at.map(at),
        completed_at: node.completed_at.map(at),
    })
}

/// The delegated tasks and native subagents a thread's projection lists.
pub fn tasks(projection: &wire::ThreadProjection) -> Vec<Task> {
    let rolled_back: std::collections::HashSet<_> = projection
        .runs
        .iter()
        .filter(|run| run.status == wire::RunStatus::RolledBack)
        .map(|run| &run.id)
        .collect();
    projection
        .subagents
        .iter()
        .map(|subagent| {
            let model = subagent.model_selection.as_ref().map(model_selection);
            let remote = subagent.remote_child.as_ref().and_then(|child| {
                let text = |key: &str| child.get(key)?.as_str().map(str::to_owned);
                Some(RemoteTask {
                    environment_id: text("environmentId")?,
                    thread_id: text("threadId")?,
                    label: text("label"),
                })
            });
            let title = [
                subagent.title.as_deref(),
                Some(first_line(subagent.prompt.trim())),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(crate::model::display_title)
            .find(|text| !text.is_empty())
            .unwrap_or_else(|| "Subagent".into());
            Task {
                id: subagent.id.as_str().to_owned(),
                title,
                child: subagent
                    .child_thread_id
                    .as_ref()
                    .map(|id| ThreadId::new(id.as_str())),
                provider: Some(
                    model
                        .as_ref()
                        .map(|m| m.provider)
                        .unwrap_or_else(|| provider_kind(subagent.driver.as_str())),
                ),
                instance_id: Some(model.as_ref().map_or_else(
                    || subagent.provider_instance_id.as_str().to_owned(),
                    |m| m.instance_id.clone(),
                )),
                model_label: None,
                model: model.map(|m| m.model).or_else(|| subagent.model.clone()),
                status: task_status(subagent.status),
                native: subagent.origin == wire::SubagentOrigin::ProviderNative,
                machine: None,
                tree: crate::model::TaskTreeInfo {
                    parent_node: Some(subagent.parent_node_id.as_str().to_owned()),
                    updated_at: Some(at(subagent.updated_at)),
                    completed_at: subagent.completed_at.map(at),
                    rolled_back: subagent
                        .run_id
                        .as_ref()
                        .is_some_and(|id| rolled_back.contains(id)),
                    ..Default::default()
                },
                depth: 0,
                child_count: 0,
                remote,
                started_at: subagent.started_at.map(at),
                detail: Some(crate::model::TaskDetail {
                    prompt: subagent.prompt.clone(),
                    progress: subagent.progress.clone(),
                    result: subagent.result.clone(),
                }),
            }
        })
        .collect()
}

fn task_status(status: wire::ItemStatus) -> TaskStatus {
    use wire::ItemStatus as S;
    match status {
        S::Idle => TaskStatus::Idle,
        S::Pending => TaskStatus::Queued,
        S::Running => TaskStatus::Working,
        S::Waiting => TaskStatus::Waiting,
        S::Completed => TaskStatus::Done,
        S::Failed => TaskStatus::Failed,
        S::Cancelled | S::Interrupted => TaskStatus::Cancelled,
    }
}

/// The thread's linked issues, in the order they were linked.
fn issues(shell: &wire::ThreadShell) -> ThreadIssues {
    ThreadIssues {
        links: shell
            .issues
            .iter()
            .flatten()
            .map(|link| IssueRef {
                id: crate::model::issues::issue_id(
                    &link.tracker,
                    &link.host,
                    &link.scope,
                    &link.key,
                ),
                tracker: link.tracker.clone(),
                host: link.host.clone(),
                scope: link.scope.clone(),
                key: link.key.clone(),
                project_id: ProjectId::new(link.project_id.as_str()),
                url: link.url.clone(),
                display_key: link.display_key.clone(),
                title: link.title.clone(),
            })
            .collect(),
    }
}

/// `issues.detail`'s input for a linked issue.
pub fn issue_detail_input(link: &IssueRef) -> serde_json::Value {
    serde_json::json!({
        "projectId": link.project_id.as_str(), "tracker": link.tracker, "host": link.host,
        "scope": link.scope, "key": link.key,
    })
}

/// What `issues.detail` said about an issue: its state and who opened it.
pub fn issue_status(value: &serde_json::Value) -> Result<IssueStatus, String> {
    let detail: kiln_protocol::issue::IssueDetail = serde_json::from_value(value.clone())
        .map_err(|error| format!("unreadable issue: {error}"))?;
    let state = &detail.summary.state;
    let tone = match (state.category, state.close_reason.as_deref()) {
        (kiln_protocol::issue::IssueStateCategory::Open, _) => IssueTone::Open,
        (_, None | Some("completed")) => IssueTone::Completed,
        _ => IssueTone::Stopped,
    };
    Ok(IssueStatus {
        state: state.name.clone(),
        tone,
        title: detail.summary.title.clone(),
        author: detail.summary.author.as_ref().map(|a| a.login.clone()),
        comment_count: detail.summary.comment_count,
        created_at: detail.summary.created_at.clone(),
        scope: detail.summary.scope.clone(),
    })
}

/// The thread's pull requests as the badge and chip read them. The current link, the badge and
/// the order of the list come from the same `kiln-protocol` helpers the server uses.
fn pull_requests(shell: &wire::ThreadShell) -> ThreadPullRequests {
    let links = wire::thread_links(
        shell.pull_requests.as_deref(),
        shell.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
    );
    let state_of = |link: &wire::PullRequestLink| {
        link.snapshot.as_ref().map(|snapshot| match snapshot.state {
            wire::PullRequestState::Open if snapshot.is_draft => PullRequestState::Draft,
            wire::PullRequestState::Open => PullRequestState::Open,
            wire::PullRequestState::Closed => PullRequestState::Closed,
            wire::PullRequestState::Merged => PullRequestState::Merged,
        })
    };
    let reference = |link: &wire::PullRequestLink| PullRequestRef {
        number: link.number,
        host: link.host.clone(),
        repository: link.repository.clone(),
        url: link.url.clone(),
        title: link.snapshot.as_ref().map(|s| s.title.clone()),
        state: state_of(link),
        watching: link.watch.is_some(),
        snapshot: link.snapshot.clone().map(Box::new),
    };
    // One stack after another, the most recently updated first.
    let updated = |link: &wire::PullRequestLink| {
        link.snapshot
            .as_ref()
            .and_then(|s| s.updated_at.clone())
            .unwrap_or_else(|| link.linked_at.clone())
    };
    let mut chains = wire::chains(&links);
    chains.sort_by_key(|chain| std::cmp::Reverse(chain.layers.iter().map(|l| updated(l)).max()));
    let ordered: Vec<&wire::PullRequestLink> = chains
        .iter()
        .flat_map(|chain| chain.layers.iter().copied())
        .collect();
    let current = wire::current_link(&links);
    ThreadPullRequests {
        links: ordered.iter().map(|link| reference(link)).collect(),
        current: current.and_then(|current| {
            ordered
                .iter()
                .position(|link| link.key().same_as(&current.key()))
        }),
        badge: wire::pull_request_badge(&links).map(|badge| PullRequestBadge {
            state: match badge.state {
                wire::BadgeState::Open => PullRequestState::Open,
                wire::BadgeState::Draft => PullRequestState::Draft,
                wire::BadgeState::Closed => PullRequestState::Closed,
                wire::BadgeState::Merged => PullRequestState::Merged,
            },
            kind: match badge.kind {
                wire::BadgeKind::Stack { layers } => BadgeKind::Stack { layers },
                wire::BadgeKind::PullRequest { others } => BadgeKind::PullRequest { others },
            },
        }),
        branch: shell
            .branch_pull_request
            .clone()
            .flatten()
            .map(|branch| BranchPullRequest {
                key: wire::legacy_key(&branch),
                url: branch.url,
            }),
    }
}

fn thread_activity(shell: &wire::ThreadShell) -> ThreadActivity {
    let tasks = shell
        .pending_background_tasks
        .as_deref()
        .unwrap_or_default();
    let flat = |value: &Option<Option<kiln_protocol::time::Timestamp>>| value.flatten().map(at);
    ThreadActivity {
        opens: shell
            .opens
            .clone()
            .flatten()
            .and_then(|opens| serde_json::from_value(opens).ok()),
        run_requested_at: flat(&shell.latest_run_requested_at),
        activity_run_started_at: flat(&shell.activity_run_started_at),
        subagent_status: Some(shell_task_status(shell)),
        run_started_at: flat(&shell.latest_run_started_at),
        run_completed_at: flat(&shell.latest_run_completed_at),
        // Agents also post in the user role; only what the user wrote counts when the server
        // can tell (`latestUserAuthoredMessageAt`), as in T3's sort.
        last_user_message_at: match shell.latest_user_authored_message_at {
            Some(authored) => authored.map(at),
            None => shell.latest_user_message_at.map(at),
        },
        last_visited_at: flat(&shell.last_visited_at),
        settled: shell.settled_override == Some(wire::SettledOverride::Settled),
        settled_at: shell.settled_at.map(at),
        unsettled_at: flat(&shell.unsettled_at),
        archived_at: shell.archived_at.map(at),
        regenerating_title: matches!(&shell.title_regeneration, Some(Some(_))),
        pinned_at: flat(&shell.pinned_at),
        pin_order_key: shell.pin_order_key.clone().flatten(),
        snoozed_until: flat(&shell.snoozed_until),
        snoozed_at: flat(&shell.snoozed_at),
        auto_settle_disabled: flat(&shell.auto_settle_disabled_at).is_some(),
        pending_request: shell
            .pending_runtime_request
            .as_ref()
            .map(|request| PendingRequest {
                is_question: request.kind == wire::RuntimeRequestKind::UserInput,
                created_at: at(request.created_at),
            }),
        pending_guest_messages: shell.pending_guest_message_count.unwrap_or(0),
        plan_ready: shell.interaction_mode == wire::InteractionMode::Plan
            && shell.has_actionable_proposed_plan,
        run_active: shell.activity_run_status.flatten().is_some(),
        running_subagent_count: shell.running_subagent_count.or_else(|| {
            let count = tasks
                .iter()
                .filter(|task| task.kind == wire::PendingBackgroundTaskKind::Subagent)
                .count();
            (count > 0).then_some(count as u64)
        }),
        preparing: shell.activity_run_status.flatten() == Some(wire::RunStatus::Preparing),
        pending_request_id: shell
            .pending_runtime_request
            .as_ref()
            .map(|request| request.id.as_str().to_owned()),
        latest_run_id: shell
            .latest_run_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        // An idle thread reads as waiting in T3, so only a completed run is done.
        latest_run_ok: shell.latest_run_id.is_some()
            && shell.status == wire::ShellThreadStatus::Completed,
        stop_requested: shell.latest_run_stop_requested == Some(true),
        background_wake: shell.latest_run_background_wake == Some(true),
        background_hold: kiln_domain::background_work_holds(tasks),
        monitor_holds_wake: kiln_domain::alerts::monitor_holds_wake(
            tasks,
            shell.latest_run_background_wake == Some(true),
        ),
        usage_limited: shell.last_error_class == Some(Some(wire::ProviderFailureClass::UsageLimit)),
        usage_limit_reset_at: shell
            .usage_limit_reset_at
            .as_ref()
            .and_then(|at| at.as_deref())
            .and_then(|at| at.parse::<kiln_protocol::time::Timestamp>().ok())
            .map(|at| at.as_datetime()),
        resumes_at: resumes_at(shell),
    }
}

/// T3's `limitRecoveryScheduleState`: an armed auto-resume for the thread's current limit
/// resumes at the reset, or when a later snooze ends.
fn resumes_at(shell: &wire::ThreadShell) -> Option<DateTime<Utc>> {
    if shell.status != wire::ShellThreadStatus::Failed
        || shell.last_error_class != Some(Some(wire::ProviderFailureClass::UsageLimit))
        || shell.settled_override == Some(wire::SettledOverride::Settled)
    {
        return None;
    }
    let reset_text = shell.usage_limit_reset_at.clone().flatten()?;
    let recovery = shell.limit_recovery.clone().flatten()?;
    if !recovery.auto_resume
        || Some(&recovery.run_id) != shell.latest_run_id.as_ref()
        || recovery.reset_at != reset_text
    {
        return None;
    }
    let reset = reset_text
        .parse::<kiln_protocol::time::Timestamp>()
        .ok()?
        .as_datetime();
    let snoozed = shell.snoozed_until.flatten().map(|at| at.as_datetime());
    Some(snoozed.filter(|until| *until > reset).unwrap_or(reset))
}

// ---- background work ---------------------------------------------------------------------

/// The background work a thread's agent left running (T3's `deriveThreadPendingBackgroundTasks`).
///
/// Work outlives the run that started it: it is listed once the latest run that is not live has
/// settled, while a later run's own items stay its foreground work. The provider's roster is not
/// tied to a run, so it drops entries naming a live run's item. Each task then reads its turn
/// item for its start, command, running output and progress (`backgroundWorkNowItem`).
///
/// Not ported: pull-request watches (T3 lists them as monitors), a usage-limited run presented
/// as the latest (`usageLimitRunPresentedAsLatest`), and `latestUnheldRun` passing over a queued
/// message's run that a steer cancelled before it started.
pub fn background_work(projection: &wire::ThreadProjection) -> Vec<BackgroundTask> {
    use std::collections::HashSet;
    use wire::RunStatus as R;
    let live = |status: R| matches!(status, R::Queued | R::Preparing | R::Starting | R::Running);
    let live_runs: HashSet<&str> = projection
        .runs
        .iter()
        .filter(|run| live(run.status))
        .map(|run| run.id.as_str())
        .collect();
    let rolled_back: HashSet<&str> = projection
        .runs
        .iter()
        .filter(|run| run.status == R::RolledBack)
        .map(|run| run.id.as_str())
        .collect();
    let in_live_run = |item: &wire::KnownTurnItem| {
        item.run_id
            .as_ref()
            .is_some_and(|run| live_runs.contains(run.as_str()))
    };
    let items: Vec<&wire::KnownTurnItem> = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .collect();
    let latest = projection
        .runs
        .iter()
        .filter(|run| !live(run.status))
        .max_by_key(|run| run.ordinal);
    // `SETTLED_FOR_BACKGROUND_WAIT_RUN_STATUSES`.
    if !latest.is_some_and(|run| {
        matches!(
            run.status,
            R::Cancelled | R::Completed | R::Failed | R::Interrupted | R::Waiting
        )
    }) {
        return Vec::new();
    }
    let native_key = |item: &wire::KnownTurnItem| -> String {
        item.native_item_ref
            .as_ref()
            .and_then(|r| r.native_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| item.id.as_str().to_owned())
    };
    let foreground: HashSet<String> = items
        .iter()
        .filter(|item| in_live_run(item))
        .filter_map(|item| item.native_item_ref.as_ref()?.native_id.clone())
        .collect();

    // Each task with the child thread a subagent runs in.
    let mut tasks: Vec<(BackgroundTask, Option<String>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let roster = projection
        .provider_threads
        .iter()
        .filter(|thread| {
            projection
                .thread
                .active_provider_thread_id
                .as_ref()
                .is_none_or(|active| *active == thread.id)
        })
        .flat_map(|thread| thread.pending_background_tasks.iter().flatten());
    for task in roster {
        if task.task_id.is_empty()
            || foreground.contains(&task.task_id)
            || !seen.insert(task.task_id.clone())
        {
            continue;
        }
        let key = task.native_item_id.clone().unwrap_or(task.task_id.clone());
        let item = items
            .iter()
            .rev()
            .copied()
            .find(|item| match &task.item_id {
                Some(id) => item.id == *id,
                None => native_key(item) == key,
            });
        let mut entry = background_task(
            task.task_id.clone(),
            background_kind(task.kind),
            task.description.clone(),
            item,
        );
        entry.awaited = task.awaited == Some(true);
        if task.command.is_some() {
            entry.command = task.command.clone();
        }
        let child = task
            .child_thread_id
            .as_ref()
            .map(|id| id.as_str().to_owned());
        tasks.push((entry, child));
    }
    for item in items.iter().copied() {
        let background = match &item.body {
            wire::TurnItemBody::CommandExecution(_) | wire::TurnItemBody::Subagent(_) => true,
            // A persistent tool (a server it keeps up) is not waited on.
            wire::TurnItemBody::DynamicTool(tool) => tool.input["persistent"] != true,
            _ => false,
        };
        let active = matches!(
            item.status,
            wire::ItemStatus::Pending | wire::ItemStatus::Running | wire::ItemStatus::Waiting
        );
        let rolled = item
            .run_id
            .as_ref()
            .is_some_and(|run| rolled_back.contains(run.as_str()));
        if !background || !active || rolled || in_live_run(item) {
            continue;
        }
        let task_id = native_key(item);
        if !seen.insert(task_id.clone()) {
            continue;
        }
        let (kind, child) = match &item.body {
            wire::TurnItemBody::Subagent(s) => (
                BackgroundKind::Subagent,
                s.child_thread_id.as_ref().map(|id| id.as_str().to_owned()),
            ),
            wire::TurnItemBody::CommandExecution(c) if c.monitor == Some(true) => {
                (BackgroundKind::Monitor, None)
            }
            wire::TurnItemBody::CommandExecution(_) => (BackgroundKind::Command, None),
            _ => (BackgroundKind::BackgroundTask, None),
        };
        tasks.push((
            background_task(task_id, kind, item_description(item), Some(item)),
            child,
        ));
    }
    // Follow-ups can share a child thread; the list counts agents, not messages.
    let mut children: HashSet<String> = HashSet::new();
    tasks
        .into_iter()
        .filter(|(task, child)| {
            task.kind != BackgroundKind::Subagent
                || child
                    .as_ref()
                    .is_none_or(|child| children.insert(child.clone()))
        })
        .map(|(task, _)| task)
        .collect()
}

fn background_kind(kind: wire::PendingBackgroundTaskKind) -> BackgroundKind {
    use wire::PendingBackgroundTaskKind as K;
    match kind {
        K::Subagent => BackgroundKind::Subagent,
        K::Command => BackgroundKind::Command,
        K::Monitor => BackgroundKind::Monitor,
        K::BackgroundTask => BackgroundKind::BackgroundTask,
    }
}

/// `descriptionFromTurnItem`: its title, a command's input, a tool's name or a subagent's prompt.
fn item_description(item: &wire::KnownTurnItem) -> Option<String> {
    let trimmed = |text: &str| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    if let Some(title) = item.title.as_deref().and_then(trimmed) {
        return Some(title);
    }
    match &item.body {
        wire::TurnItemBody::CommandExecution(c) => trimmed(&c.input),
        wire::TurnItemBody::DynamicTool(t) => t.tool_name.as_deref().and_then(trimmed),
        wire::TurnItemBody::Subagent(s) => trimmed(&s.prompt),
        _ => None,
    }
}

/// A task with what its turn item says about it.
fn background_task(
    task_id: String,
    kind: BackgroundKind,
    description: Option<String>,
    item: Option<&wire::KnownTurnItem>,
) -> BackgroundTask {
    let command = item.and_then(|item| match &item.body {
        wire::TurnItemBody::CommandExecution(c) => Some(c),
        _ => None,
    });
    BackgroundTask {
        task_id,
        kind,
        description: description
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty()),
        awaited: false,
        command: command.map(|c| c.input.clone()),
        started_at: item.and_then(|item| item.started_at).map(at),
        output: command
            .filter(|_| item.is_some_and(|item| item.status == wire::ItemStatus::Running))
            .and_then(|c| c.output.clone()),
        activity: item.and_then(|item| match &item.body {
            wire::TurnItemBody::Subagent(s) => {
                s.progress.clone().map(|text| (text, at(item.updated_at)))
            }
            _ => None,
        }),
    }
}

// ---- transcript -------------------------------------------------------------------------

/// Claude Code's own limit messages, such as "You've hit your 5-hour limit · resets 7:10am"
/// (T3's `PROVIDER_LIMIT_NOTICE`).
static PROVIDER_LIMIT_NOTICE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^(?:You[’']ve hit your (?:(?:5-hour|session|weekly|usage) )?limit|You[’']re out of extra usage|Claude AI usage limit reached)(?: · resets (?:[1-9]|1[0-2])(?::[0-5]\d)?(?:am|pm)(?: \([A-Za-z0-9_+-]+(?:/[A-Za-z0-9_+-]+)*\))?)?\.?$",
    )
    .expect("a valid pattern")
});

/// T3's `deriveUsageLimitNoticeRows`: while the latest run's usage limit holds the thread (the
/// banner above the composer says so), the rows that repeat it: the run's limit failures, Claude's
/// pause notices and its own limit message. Empty once another run executes.
///
/// Beyond T3: a failure row Kiln's adapters wrote as `completed` before BG1 is hidden too.
fn usage_limit_notice_rows(projection: &wire::ThreadProjection) -> std::collections::HashSet<&str> {
    let mut hidden = std::collections::HashSet::new();
    let Some(run) = projection
        .runs
        .iter()
        .filter(|run| run.status != wire::RunStatus::Queued)
        .max_by_key(|run| run.ordinal)
        .filter(|run| run.status == wire::RunStatus::Failed)
    else {
        return hidden;
    };
    let items: Vec<&wire::KnownTurnItem> = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .filter(|item| item.run_id.as_ref() == Some(&run.id))
        .collect();
    fn root_failure<'a>(
        run: &wire::Run,
        item: &'a wire::KnownTurnItem,
    ) -> Option<&'a wire::ErrorItem> {
        match &item.body {
            wire::TurnItemBody::Error(error)
                if item.node_id == run.root_node_id
                    && matches!(
                        item.status,
                        wire::ItemStatus::Failed | wire::ItemStatus::Completed
                    ) =>
            {
                Some(error)
            }
            _ => None,
        }
    }
    // `latestRootProviderFailure`: the run failed on a usage limit.
    let Some(latest) = items
        .iter()
        .filter(|item| root_failure(run, item).is_some())
        .max_by_key(|item| item.ordinal)
    else {
        return hidden;
    };
    if root_failure(run, latest).map(|error| error.failure.class)
        != Some(wire::ProviderFailureClass::UsageLimit)
    {
        return hidden;
    }
    for item in &items {
        if root_failure(run, item)
            .is_some_and(|error| error.failure.class == wire::ProviderFailureClass::UsageLimit)
        {
            hidden.insert(item.id.as_str());
        }
    }
    let Some(turn) = latest.provider_turn_id.as_ref() else {
        return hidden;
    };
    let prefix = format!("usage-limit:{}:", turn.as_str());
    let mut provider_notice: Option<&wire::KnownTurnItem> = None;
    for item in items
        .iter()
        .filter(|item| item.provider_turn_id.as_ref() == Some(turn))
    {
        match &item.body {
            wire::TurnItemBody::SystemNotice(_)
                if item.node_id == run.root_node_id
                    && item.parent_item_id.is_none()
                    && item.native_item_ref.as_ref().is_some_and(|r| {
                        r.driver.as_str() == "claudeAgent"
                            && r.native_id
                                .as_deref()
                                .is_some_and(|id| id.starts_with(&prefix))
                    }) =>
            {
                hidden.insert(item.id.as_str());
            }
            wire::TurnItemBody::AssistantMessage(_)
                if item.parent_item_id.is_none()
                    && provider_notice.is_none_or(|notice| item.ordinal > notice.ordinal) =>
            {
                provider_notice = Some(item);
            }
            _ => {}
        }
    }
    if let Some(notice) = provider_notice
        && let wire::TurnItemBody::AssistantMessage(message) = &notice.body
        && PROVIDER_LIMIT_NOTICE.is_match(message.text.trim())
    {
        hidden.insert(notice.id.as_str());
    }
    hidden
}

pub(super) fn shared_transcript(
    projection: &wire::ThreadProjection,
) -> Vec<std::sync::Arc<TranscriptItem>> {
    transcript_items(projection)
        .map(std::sync::Arc::new)
        .collect()
}

/// The thread's timeline as transcript items, in timeline order. Turn item kinds without a view
/// (such as bookkeeping) are skipped.
///
/// Messages are keyed by their *message id*, not the turn item id: that is the id the composer
/// picked for a sent message, so the server's echo replaces the optimistic item in place.
pub fn transcript(projection: &wire::ThreadProjection) -> Vec<TranscriptItem> {
    transcript_items(projection).collect()
}

fn transcript_items(
    projection: &wire::ThreadProjection,
) -> impl Iterator<Item = TranscriptItem> + '_ {
    let mut rows: Vec<&wire::ProjectedTurnItem> = projection.visible_turn_items.iter().collect();
    rows.sort_by_key(|row| row.position);
    // A message waiting for its turn is shown above the composer, not in the conversation
    // (T3's `activeVisibleTurnItems`); it joins the transcript when its run starts.
    let queued: std::collections::HashSet<&str> = projection
        .runs
        .iter()
        .filter(|run| run.status == wire::RunStatus::Queued)
        .map(|run| run.user_message_id.as_str())
        .collect();
    // Nor does one of its own that was removed from there before its run started (`isHeldRun`). One
    // steered into another run leaves the same kind of run behind, but has an item in the other.
    let removed: std::collections::HashSet<&str> = projection
        .runs
        .iter()
        .filter(|run| run.status == wire::RunStatus::Cancelled && run.started_at.is_none())
        .map(|run| run.id.as_str())
        .collect();
    let limit_rows = usage_limit_notice_rows(projection);
    rows.into_iter()
        .filter_map(|row| Some((row.visibility, row.item.known()?)))
        .filter(move |(_, item)| !limit_rows.contains(item.id.as_str()))
        .filter(move |(visibility, item)| {
            let wire::TurnItemBody::UserMessage(message) = &item.body else {
                return true;
            };
            let was_removed = *visibility == wire::TurnItemVisibility::Local
                && message.input_intent == wire::InputIntent::QueuedTurn
                && item
                    .run_id
                    .as_ref()
                    .is_some_and(|run| removed.contains(run.as_str()));
            !was_removed && !queued.contains(message.message_id.as_str())
        })
        .filter_map(move |(_, item)| transcript_item(item, projection))
}

/// What pull request watches have told the agent. A wake still in the queue hasn't reached it, nor
/// did one that was removed from there, and a rewound thread no longer has it.
pub(super) fn watch_told(projection: &wire::ThreadProjection) -> Told {
    let reached = |message: &wire::ConversationMessage| {
        // One steered into another run is that run's message.
        let run = message.run_id.as_ref();
        let run = run.and_then(|id| projection.runs.iter().find(|run| run.id == *id));
        run.is_some_and(|run| match run.status {
            wire::RunStatus::Queued | wire::RunStatus::RolledBack => false,
            wire::RunStatus::Cancelled => run.started_at.is_some(),
            _ => true,
        })
    };
    let wakes = projection.messages.iter().filter(|message| {
        let source = message.notification.as_ref().map(|n| &n.source);
        source.is_some_and(|s| s["kind"] == "monitor" && s["pullRequest"].is_object())
            && reached(message)
    });
    Told::in_wakes(wakes.map(|message| message.text.as_str()))
}

// ---- the queue ---------------------------------------------------------------------------------

/// The thread's queued messages and what can be done with them (`deriveThreadQueueWorkflowState`).
pub fn queue(projection: &wire::ThreadProjection) -> ThreadQueue {
    use wire::RunStatus as R;
    let active = projection.runs.iter().rev().find(|run| {
        matches!(
            run.status,
            R::Preparing | R::Starting | R::Running | R::Waiting
        )
    });
    // Delegated completions and notifications queue themselves; they are not the person's.
    let automatic: std::collections::HashSet<&str> = projection
        .messages
        .iter()
        .filter(|m| m.delegated_completion.is_some() || m.notification.is_some())
        .map(|m| m.id.as_str())
        .collect();
    let mut queued: Vec<&wire::Run> = projection
        .runs
        .iter()
        .filter(|run| run.status == R::Queued && !automatic.contains(run.user_message_id.as_str()))
        .collect();
    queued.sort_by_key(|run| {
        (
            run.queue_position.flatten().unwrap_or(run.ordinal),
            run.ordinal,
        )
    });
    let messages = queued
        .into_iter()
        .map(|run| {
            let message = projection
                .messages
                .iter()
                .find(|m| m.id == run.user_message_id);
            QueuedMessage {
                run_id: run.id.as_str().to_owned(),
                message_id: ItemId::new(run.user_message_id.as_str()),
                text: message.map_or_else(|| "Queued message".to_owned(), |m| m.text.clone()),
                attachments: message
                    .map(|m| m.attachments.iter().map(Into::into).collect())
                    .unwrap_or_default(),
                context: message.and_then(|m| m.context.clone()),
            }
        })
        .collect();
    // The provider session the thread's runs are on says whether it takes steering input; no
    // session yet reads as yes.
    let can_steer = projection
        .provider_sessions
        .iter()
        .rev()
        .find(|s| {
            !matches!(
                s.status,
                wire::ProviderSessionStatus::Stopped | wire::ProviderSessionStatus::Error
            )
        })
        .map(|s| &s.capabilities.turns)
        .is_none_or(|turns| {
            turns.supports_active_steering
                || (turns.supports_interrupt && turns.supports_steering_by_interrupt_restart)
        });
    let has_running_turn = active.is_some_and(|run| {
        run.status == R::Running
            && run.active_attempt_id.is_some()
            && projection.provider_turns.iter().any(|turn| {
                turn.run_attempt_id == run.active_attempt_id
                    && turn.status == wire::ProviderTurnStatus::Running
            })
    });
    let can_promote = active
        .is_some_and(|run| matches!(run.status, R::Preparing | R::Starting) && can_steer)
        || (has_running_turn && can_steer);
    ThreadQueue {
        messages,
        held: projection
            .runs
            .iter()
            .any(|run| run.status == R::Queued && run.queue_held == Some(true)),
        can_steer,
        can_promote,
        can_send_now: active.is_none()
            && projection.thread.archived_at.is_none()
            && projection.thread.deleted_at.is_none(),
        last_ran: last_ran(projection),
    }
}

/// What the last run to reach a provider used (`resolvePendingHandoff`). A run being started with
/// a handoff counts: its row is in the timeline already.
fn last_ran(projection: &wire::ThreadProjection) -> Option<HandoffEndpoint> {
    if projection.visible_turn_items.is_empty() {
        return None;
    }
    projection
        .runs
        .iter()
        .filter(|run| {
            run.status != wire::RunStatus::RolledBack
                && (run.started_at.is_some()
                    || (run.status == wire::RunStatus::Starting
                        && run.context_handoff_id.is_some()))
        })
        .max_by_key(|run| run.ordinal)
        .map(|run| handoff_endpoint(&run.model_selection))
}

fn handoff_endpoint(selection: &wire::ModelSelection) -> HandoffEndpoint {
    HandoffEndpoint {
        instance_id: selection.instance_id.as_str().to_owned(),
        model: Some(selection.model.clone()),
    }
}

/// T3's `resolveHandoffEndpoints`: rows that do not name their models take them from the runs.
fn handoff(
    item: &wire::KnownTurnItem,
    body: &wire::HandoffItem,
    projection: &wire::ThreadProjection,
) -> Handoff {
    let run = item
        .run_id
        .as_ref()
        .and_then(|id| projection.runs.iter().find(|run| &run.id == id));
    let from = match body.from_model_selections.as_deref() {
        Some(selections) if !selections.is_empty() => {
            selections.iter().map(handoff_endpoint).collect()
        }
        _ => body
            .from_provider_instance_ids
            .iter()
            .map(|instance| HandoffEndpoint {
                instance_id: instance.as_str().to_owned(),
                model: projection
                    .runs
                    .iter()
                    .filter(|r| &r.provider_instance_id == instance)
                    .filter(|r| run.is_none_or(|run| r.ordinal < run.ordinal))
                    .max_by_key(|r| r.ordinal)
                    .map(|r| r.model_selection.model.clone()),
            })
            .collect(),
    };
    Handoff {
        from,
        to: HandoffEndpoint {
            instance_id: body.to_provider_instance_id.as_str().to_owned(),
            model: body.to_model.clone().or_else(|| {
                run.filter(|run| run.provider_instance_id == body.to_provider_instance_id)
                    .map(|run| run.model_selection.model.clone())
            }),
        },
    }
}

/// The `projects.searchEntries` input for what follows `@`.
pub fn search_entries_input(cwd: &str, query: &str) -> Value {
    // T3 sends at most 256 characters, never cutting a character in two.
    let query: String = query.trim().chars().take(256).collect();
    serde_json::json!({"cwd": cwd, "query": query, "limit": crate::model::PATH_SEARCH_LIMIT})
}

fn transcript_item(
    item: &wire::KnownTurnItem,
    projection: &wire::ThreadProjection,
) -> Option<TranscriptItem> {
    use wire::TurnItemBody as B;
    let created_at = at(item.started_at.unwrap_or(item.updated_at));
    let status = tool_status(item.status);
    let tool =
        |name: &str, summary: String, detail: String, call: ToolCallKind| ItemKind::ToolCall {
            name: name.to_owned(),
            summary,
            status,
            detail,
            call,
        };
    // A system notice stands outside the turn it came in (T3 never folds or fails a run by it).
    let mut run_id = item.run_id.as_ref().map(|run| run.as_str().to_owned());
    let (id, kind) = match &item.body {
        B::UserMessage(m) => (
            m.message_id.as_str(),
            ItemKind::UserMessage {
                text: m.text.clone(),
                attachments: m.attachments.iter().map(Into::into).collect(),
                context: Excerpt::in_context(m.context.as_ref()),
            },
        ),
        B::AssistantMessage(m) => {
            if m.text.is_empty() && !m.streaming {
                return None;
            }
            (
                m.message_id.as_str(),
                ItemKind::AssistantMessage {
                    markdown: m.text.clone(),
                    streaming: m.streaming,
                },
            )
        }
        B::Reasoning(r) => (
            item.id.as_str(),
            ItemKind::Reasoning {
                text: r.text.clone(),
                streaming: r.streaming,
            },
        ),
        B::ProposedPlan(p) => (
            item.id.as_str(),
            ItemKind::ProposedPlan {
                markdown: format!("**Proposed plan**\n\n{}", p.markdown),
                streaming: p.streaming,
            },
        ),
        B::TodoList(t) => (
            item.id.as_str(),
            ItemKind::Plan {
                steps: t.steps.iter().map(plan_step).collect(),
            },
        ),
        B::CommandExecution(c) => {
            let summary = item
                .title
                .clone()
                .unwrap_or_else(|| first_line(&c.input).to_owned());
            let mut detail = format!("$ {}", c.input);
            if let Some(output) = c.output.as_deref().filter(|o| !o.is_empty()) {
                detail.push_str("\n\n");
                detail.push_str(output);
            }
            if let Some(code) = c.exit_code.filter(|code| *code != 0) {
                detail.push_str(&format!("\n\nexit code {code}"));
            }
            let mut kind = tool(
                "Bash",
                summary,
                detail,
                ToolCallKind::Command {
                    command: c.input.clone(),
                },
            );
            if c.output_indicates_failure == Some(true)
                && let ItemKind::ToolCall { status, .. } = &mut kind
                && *status == ToolStatus::Completed
            {
                *status = ToolStatus::Failed;
            }
            (item.id.as_str(), kind)
        }
        B::FileChange(f) => {
            let mut summary = f
                .file_name
                .rsplit('/')
                .next()
                .unwrap_or(&f.file_name)
                .to_owned();
            if f.additions.is_some() || f.deletions.is_some() {
                summary.push_str(&format!(
                    "  +{} −{}",
                    f.additions.unwrap_or(0),
                    f.deletions.unwrap_or(0)
                ));
            }
            let detail = f.diff_str.clone().unwrap_or_else(|| f.file_name.clone());
            let call = ToolCallKind::FileChange {
                path: f.file_name.clone(),
            };
            (item.id.as_str(), tool("Edit", summary, detail, call))
        }
        B::FileSearch(s) => {
            let summary = s.pattern.clone().unwrap_or_default();
            let detail = s
                .results
                .iter()
                .flatten()
                .map(|r| match r.line {
                    Some(line) => format!("{}:{line}", r.file_name),
                    None => r.file_name.clone(),
                })
                .collect::<Vec<_>>()
                .join("\n");
            let call = ToolCallKind::FileSearch {
                pattern: summary.clone(),
            };
            (item.id.as_str(), tool("Search", summary, detail, call))
        }
        B::WebSearch(s) => {
            let summary = s.patterns.iter().flatten().cloned().collect::<Vec<_>>();
            let detail = s
                .results
                .iter()
                .flatten()
                .map(|r| {
                    format!(
                        "{} {}",
                        r.title.as_deref().unwrap_or(""),
                        r.url.as_deref().unwrap_or("")
                    )
                    .trim()
                    .to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let query = summary.join(", ");
            let call = ToolCallKind::WebSearch {
                query: query.clone(),
            };
            (item.id.as_str(), tool("Web search", query, detail, call))
        }
        B::DynamicTool(t)
            if is_send_to_user(t.tool_name.as_deref()) && t.input["message"].is_string() =>
        {
            (
                item.id.as_str(),
                ItemKind::AssistantMessage {
                    markdown: t.input["message"].as_str().unwrap_or_default().to_owned(),
                    streaming: false,
                },
            )
        }
        // A page the agent showed (`htmlRenderFromToolItem`), once the call completed.
        B::DynamicTool(t)
            if item.status == wire::ItemStatus::Completed
                && let Some(reference) = kiln_html::reference::from_tool_output(
                    t.tool_name.as_deref(),
                    t.output.as_ref(),
                ) =>
        {
            (item.id.as_str(), ItemKind::HtmlRender(reference))
        }
        B::DynamicTool(t) => {
            let name = t.tool_name.as_deref().unwrap_or("Tool");
            let summary = compact_json(&t.input, 120);
            let detail = t
                .output
                .as_ref()
                .map(|o| serde_json::to_string_pretty(o).unwrap_or_default())
                .unwrap_or_default();
            let call = ToolCallKind::Dynamic {
                tool_name: name.to_owned(),
                input: t.input.clone(),
                output: t.output.clone(),
            };
            (item.id.as_str(), tool(name, summary, detail, call))
        }
        B::Subagent(s) => (item.id.as_str(), ItemKind::Task(task_card(item, s))),
        B::RunInterruptRequest(_) | B::RunInterruptResult(_) => {
            (item.id.as_str(), ItemKind::Interrupted)
        }
        B::Checkpoint(c) => {
            if c.files.is_empty() {
                return None;
            }
            // The turn this checkpoint closes: the diff views address it by its run's ordinal.
            let turn = projection
                .checkpoints
                .iter()
                .find(|checkpoint| checkpoint.id == c.checkpoint_id)
                .and_then(|checkpoint| checkpoint.app_run_ordinal)?;
            let files: Vec<ChangedFile> = c
                .files
                .iter()
                .map(|f| ChangedFile {
                    path: f.path.clone(),
                    additions: f.additions,
                    deletions: f.deletions,
                })
                .collect();
            // A prefix of the files may be all the wire carries; the totals cover the rest.
            let (total_files, additions, deletions) = match &c.files_total {
                Some(totals) => (totals.count, totals.additions, totals.deletions),
                None => (
                    files.len() as u64,
                    files.iter().map(|f| f.additions).sum(),
                    files.iter().map(|f| f.deletions).sum(),
                ),
            };
            (
                item.id.as_str(),
                ItemKind::TurnChanges(TurnChanges {
                    turn,
                    files,
                    total_files,
                    additions,
                    deletions,
                }),
            )
        }
        B::UserInputRequest(r) => {
            let request = projection
                .runtime_requests
                .iter()
                .find(|req| req.id == r.request_id);
            let state = match request {
                Some(req) => match req.status {
                    wire::RuntimeRequestStatus::Pending => QuestionState::Pending,
                    wire::RuntimeRequestStatus::Resolved => QuestionState::Answered,
                    _ => QuestionState::Dismissed,
                },
                None if matches!(
                    item.status,
                    wire::ItemStatus::Waiting
                        | wire::ItemStatus::Pending
                        | wire::ItemStatus::Running
                ) =>
                {
                    QuestionState::Pending
                }
                None => QuestionState::Answered,
            };
            let questions: Vec<Question> = r.questions.iter().map(question).collect();
            let answers = request
                .and_then(|req| req.answers.as_ref())
                .map(|answers| answer_summary(&questions, answers))
                .unwrap_or_default();
            (
                item.id.as_str(),
                ItemKind::Question {
                    request_id: RequestId::new(r.request_id.as_str()),
                    questions,
                    state,
                    answers,
                    unanswerable: request.and_then(unanswerable),
                    by_subagent: request.is_some_and(|r| by_subagent(projection, r)),
                    by_message: r.response_mode.as_deref() == Some("message")
                        || request.is_some_and(|req| {
                            matches!(req.response_capability, wire::ResponseCapability::Message)
                        }),
                },
            )
        }
        B::ApprovalRequest(a) => {
            let request = projection
                .runtime_requests
                .iter()
                .find(|r| r.id == a.request_id);
            let state = match request {
                Some(r) if r.status == wire::RuntimeRequestStatus::Pending => {
                    ApprovalState::Pending
                }
                Some(r)
                    if r.status == wire::RuntimeRequestStatus::Resolved && r.decision.is_none() =>
                {
                    ApprovalState::Answered
                }
                Some(r) => ApprovalState::Resolved(match r.decision {
                    Some(
                        wire::ApprovalDecision::Accept
                        | wire::ApprovalDecision::AcceptForSession
                        | wire::ApprovalDecision::AcceptAlways,
                    ) => ApprovalDecision::Approve,
                    Some(wire::ApprovalDecision::Cancel) => ApprovalDecision::Cancel,
                    _ => ApprovalDecision::Deny,
                }),
                // No request record: trust the item's own status.
                None if matches!(
                    item.status,
                    wire::ItemStatus::Waiting
                        | wire::ItemStatus::Pending
                        | wire::ItemStatus::Running
                ) =>
                {
                    ApprovalState::Pending
                }
                None => ApprovalState::Resolved(ApprovalDecision::Deny),
            };
            let summary = a
                .prompt
                .clone()
                .or_else(|| item.title.clone())
                .unwrap_or_else(|| match a.request_kind {
                    wire::ProviderRequestKind::Command => "Run a command".to_owned(),
                    wire::ProviderRequestKind::FileRead => "Read a file".to_owned(),
                    wire::ProviderRequestKind::FileChange => "Change files".to_owned(),
                    wire::ProviderRequestKind::McpElicitation => "MCP request".to_owned(),
                    wire::ProviderRequestKind::Permission => "Permission request".to_owned(),
                });
            let unanswerable = request.and_then(unanswerable);
            let is_mcp = a.request_kind == wire::ProviderRequestKind::McpElicitation;
            (
                item.id.as_str(),
                ItemKind::Approval {
                    request_id: RequestId::new(a.request_id.as_str()),
                    summary,
                    detail: a.reason.clone().unwrap_or_default(),
                    unanswerable,
                    by_subagent: request.is_some_and(|r| by_subagent(projection, r)),
                    app_name: a.app_name.as_ref().filter(|_| is_mcp).cloned(),
                    options: a
                        .options
                        .as_deref()
                        .filter(|_| is_mcp)
                        .into_iter()
                        .flatten()
                        .map(|option| ApprovalOption {
                            decision: match option.decision {
                                wire::ApprovalDecision::Accept => ApprovalDecision::Approve,
                                wire::ApprovalDecision::AcceptForSession => {
                                    ApprovalDecision::ApproveForSession
                                }
                                wire::ApprovalDecision::AcceptAlways => {
                                    ApprovalDecision::ApproveAlways
                                }
                                wire::ApprovalDecision::Decline => ApprovalDecision::Deny,
                                wire::ApprovalDecision::Cancel => ApprovalDecision::Cancel,
                            },
                            label: option.label.clone(),
                        })
                        .collect(),
                    state,
                },
            )
        }
        B::SecretRequest(card) => (
            item.id.as_str(),
            ItemKind::SecretRequest(secret_card(item.id.as_str(), card)),
        ),
        B::LinkRequest(card) => (
            item.id.as_str(),
            ItemKind::LinkRequest(link_card(item.id.as_str(), card)),
        ),
        B::Compaction(c) => (
            item.id.as_str(),
            ItemKind::Notice {
                text: compaction_label(item.status, c),
                tone: match item.status {
                    wire::ItemStatus::Failed => NoticeTone::Error,
                    _ => NoticeTone::Info,
                },
                notification: false,
            },
        ),
        B::Fork(f) => match &f.source {
            wire::ThreadForkedFrom::Run { thread_id, .. } => (
                item.id.as_str(),
                ItemKind::Fork {
                    source: ThreadId::new(thread_id.as_str()),
                },
            ),
            _ => return None,
        },
        B::Handoff(h) => (
            item.id.as_str(),
            ItemKind::Handoff {
                title: match (h.strategy, item.title.as_deref()) {
                    (wire::HandoffStrategy::ForkDeltaSummary, _) | (_, Some("Fork context")) => {
                        item.title.clone()
                    }
                    _ => None,
                },
                endpoints: handoff(item, h, projection),
                failed: item.status == wire::ItemStatus::Failed,
            },
        ),
        B::Notification(n) => (
            item.id.as_str(),
            ItemKind::Notice {
                text: n.summary.clone(),
                tone: match n.outcome {
                    wire::NotificationOutcome::Failed => NoticeTone::Error,
                    _ => NoticeTone::Info,
                },
                notification: true,
            },
        ),
        B::Error(e) => (
            item.id.as_str(),
            ItemKind::Error {
                message: e.failure.message.clone(),
                usage_limit: (e.failure.class == wire::ProviderFailureClass::UsageLimit).then(
                    || UsageLimitHit {
                        reset_at: e
                            .failure
                            .reset_at
                            .clone()
                            .flatten()
                            .and_then(|at| at.parse::<kiln_protocol::time::Timestamp>().ok())
                            .map(|at| at.as_datetime()),
                    },
                ),
            },
        ),
        B::SystemNotice(n) if n.mcp_sign_in.is_some() => (
            item.id.as_str(),
            ItemKind::McpSignIn(crate::model::McpSignInCard {
                server: n.mcp_sign_in.as_ref().expect("checked").server.clone(),
            }),
        ),
        B::SystemNotice(n) => {
            if n.level == Some(wire::NoticeLevel::Info) {
                return None;
            }
            run_id = None;
            (
                item.id.as_str(),
                ItemKind::Error {
                    message: n.message.clone(),
                    usage_limit: None,
                },
            )
        }
        _ => return None,
    };
    Some(TranscriptItem {
        turn: TurnRef {
            run_id,
            updated_at: Some(at(item.updated_at)),
        },
        id: ItemId::new(id),
        created_at,
        kind,
    })
}

/// T3's inline task card for a `subagent` item (`SubagentTimelineLink`).
fn task_card(item: &wire::KnownTurnItem, s: &wire::SubagentItem) -> TaskCard {
    use wire::ItemStatus as S;
    let status = match item.status {
        S::Pending => SubagentStatus::Queued,
        S::Running => SubagentStatus::Running,
        S::Waiting => SubagentStatus::Waiting,
        S::Idle => SubagentStatus::Idle,
        S::Completed => SubagentStatus::Completed,
        S::Failed => SubagentStatus::Failed,
        S::Cancelled | S::Interrupted => SubagentStatus::Stopped,
    };
    let title = [item.title.as_deref(), Some(s.prompt.as_str())]
        .into_iter()
        .flatten()
        .map(|text| first_line(text.trim()))
        .find(|line| !line.is_empty())
        .unwrap_or(if s.origin == wire::SubagentOrigin::ProviderNative {
            "Subagent"
        } else {
            "Task"
        });
    // A settled task shows what it reported; a running one its progress.
    let (first, second) = if status.is_active() {
        (&s.progress, &s.result)
    } else {
        (&s.result, &s.progress)
    };
    let detail = [first, second]
        .into_iter()
        .flatten()
        .map(|text| first_line(text.trim()).to_owned())
        .find(|line| !line.is_empty());
    TaskCard {
        subagent_id: s.subagent_id.as_str().to_owned(),
        title: crate::model::display_title(title),
        status,
        child: s
            .child_thread_id
            .as_ref()
            .map(|id| ThreadId::new(id.as_str())),
        app_owned: s.origin == wire::SubagentOrigin::AppOwned,
        started_at: item.started_at.map(at),
        completed_at: item.completed_at.map(at),
        detail,
    }
}

fn secret_card(turn_item_id: &str, card: &wire::SecretRequestItem) -> SecretCard {
    let fields = match &card.fields {
        Some(fields) => fields
            .iter()
            .map(|field| SecretCardField {
                name: Some(field.name.clone()),
                label: field.label.clone(),
                placeholder: field.placeholder.clone(),
                secret: field.secret != Some(false),
            })
            .collect(),
        None => vec![SecretCardField {
            name: None,
            label: card.label.clone(),
            placeholder: card.placeholder.clone(),
            secret: true,
        }],
    };
    SecretCard {
        turn_item_id: turn_item_id.to_owned(),
        label: card.label.clone(),
        reason: card.reason.clone(),
        url: card.url.clone(),
        to_file: card.delivery.as_deref() == Some("file"),
        fields,
        status: match card.secret_status {
            wire::SecretRequestStatus::Pending => SecretCardStatus::Pending,
            wire::SecretRequestStatus::Saved => SecretCardStatus::Saved,
            wire::SecretRequestStatus::Declined => SecretCardStatus::Declined,
            wire::SecretRequestStatus::Cancelled => SecretCardStatus::Cancelled,
        },
    }
}

fn link_card(turn_item_id: &str, card: &wire::LinkRequestItem) -> crate::model::LinkCard {
    use crate::model::{LinkAccess, LinkCardStatus};
    let access = |a: &Option<String>| a.as_deref().and_then(LinkAccess::from_wire);
    crate::model::LinkCard {
        turn_item_id: turn_item_id.to_owned(),
        url: card.url.clone(),
        reason: card.reason.clone(),
        environment_id: card.environment_id.as_ref().map(ToString::to_string),
        hint: card.hint.clone(),
        requested_access: access(&card.requested_access),
        status: match card.link_status {
            wire::LinkRequestStatus::Pending => LinkCardStatus::Pending,
            wire::LinkRequestStatus::Linked => LinkCardStatus::Linked,
            wire::LinkRequestStatus::Declined => LinkCardStatus::Declined,
            wire::LinkRequestStatus::Cancelled => LinkCardStatus::Cancelled,
            wire::LinkRequestStatus::Failed => LinkCardStatus::Failed,
        },
        linked_label: card.linked_label.clone(),
        linked_access: access(&card.linked_access),
        failure: card.failure.clone(),
    }
}

/// `peerLinks.answerRequest`'s payload (`PeerLinkRequestAnswerInput`).
pub fn link_answer_payload(
    thread_id: &str,
    turn_item_id: &str,
    answer: &crate::model::LinkAnswer,
) -> Value {
    use crate::model::LinkAnswer;
    let answer = match answer {
        LinkAnswer::Decline => serde_json::json!({"type": "decline"}),
        LinkAnswer::UseExisting { environment_id } => {
            serde_json::json!({"type": "use-existing", "environmentId": environment_id})
        }
        LinkAnswer::Link {
            urls,
            pairing_code,
            access,
            environment_id,
            label,
        } => {
            let mut answer = serde_json::json!({"type": "link"});
            if let Some(id) = environment_id {
                answer["environmentId"] = Value::from(id.as_str());
            }
            if let Some(label) = label {
                answer["label"] = Value::from(label.as_str());
            }
            answer["urls"] = serde_json::json!(urls);
            answer["access"] = Value::from(access.wire());
            answer["pairingCode"] = Value::from(pairing_code.as_str());
            answer
        }
    };
    serde_json::json!({"threadId": thread_id, "turnItemId": turn_item_id, "answer": answer})
}

/// `secrets.answerRequest`'s payload (`SecretRequestAnswerInput`).
pub fn secret_answer_payload(thread_id: &str, turn_item_id: &str, answer: &SecretAnswer) -> Value {
    let answer = match answer {
        SecretAnswer::Decline => serde_json::json!({"type": "decline"}),
        SecretAnswer::Save(values) => match values.as_slice() {
            [(None, value)] => serde_json::json!({"type": "save", "secret": value}),
            values => serde_json::json!({"type": "save", "values": values
                .iter()
                .map(|(name, value)| (name.clone().unwrap_or_default(), Value::String(value.clone())))
                .collect::<serde_json::Map<_, _>>()}),
        },
    };
    serde_json::json!({"threadId": thread_id, "turnItemId": turn_item_id, "answer": answer})
}

/// T3's own `send_to_user` tool, however the provider names it (`resolveT3McpToolId`):
/// `mcp__t3-code__send_to_user`, `t3-code.send_to_user` or bare.
fn is_send_to_user(tool_name: Option<&str>) -> bool {
    let Some(name) = tool_name else {
        return false;
    };
    let server = name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.strip_suffix("__send_to_user"))
        .or_else(|| name.strip_suffix(".send_to_user"));
    match server {
        Some(server) => matches!(
            server.to_ascii_lowercase().as_str(),
            "t3-code" | "t3_code" | "t3code" | "t3-code-direct" | "t3_code_direct"
        ),
        None => name == "send_to_user",
    }
}

/// `contextCompactionLabel` (`client-runtime/src/work-log/presentation.ts`).
fn compaction_label(status: wire::ItemStatus, item: &wire::CompactionItem) -> String {
    use wire::ItemStatus as S;
    match status {
        S::Failed => "Context compaction failed".into(),
        S::Cancelled | S::Interrupted => "Context compaction stopped".into(),
        S::Idle | S::Pending | S::Running | S::Waiting => "Compacting context".into(),
        S::Completed => match (item.before_token_count, item.after_token_count) {
            (Some(before), Some(after)) => format!(
                "Context compacted {} → {} tokens",
                compaction_tokens(before),
                compaction_tokens(after)
            ),
            _ => "Context compacted".into(),
        },
    }
}

/// `formatTokens` (`shared/src/usageFormat.ts`): `950`, `1.25K`, `39.3K`, `120K`, `1.5M`.
fn compaction_tokens(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    let trim = |x: f64| {
        let digits = if x >= 100.0 {
            0
        } else if x >= 10.0 {
            1
        } else {
            2
        };
        let text = format!("{x:.digits$}");
        match text.split_once('.') {
            Some((whole, fraction)) if fraction.chars().all(|c| c == '0') => whole.to_owned(),
            _ => text,
        }
    };
    let mut scaled = value as f64 / 1_000.0;
    let suffixes = ["K", "M", "B", "T"];
    let mut unit = 0;
    while trim(scaled).parse::<f64>().unwrap_or(0.0) >= 1_000.0 && unit < suffixes.len() - 1 {
        scaled /= 1_000.0;
        unit += 1;
    }
    format!("{}{}", trim(scaled), suffixes[unit])
}

/// Why nobody can answer the request from a client, if so.
fn unanswerable(request: &wire::RuntimeRequest) -> Option<String> {
    match &request.response_capability {
        wire::ResponseCapability::NotResumable { reason } => Some(reason.clone()),
        _ => None,
    }
}

/// Whether a subagent asks. The request is the thread's all the same; its node is the subagent's.
fn by_subagent(projection: &wire::ThreadProjection, request: &wire::RuntimeRequest) -> bool {
    let node = projection.nodes.iter().find(|n| n.id == request.node_id);
    node.and_then(|node| node.parent_node_id.as_ref())
        .is_some_and(|parent| projection.subagents.iter().any(|s| s.id == *parent))
}

fn question(q: &wire::UserInputQuestion) -> Question {
    Question {
        id: q.id.clone(),
        header: q.header.clone(),
        question: q.question.clone(),
        options: q
            .options
            .iter()
            .map(|o| QuestionOption {
                label: o.label.clone(),
                description: o.description.clone(),
                value: o.value.clone(),
            })
            .collect(),
        multi_select: q.multi_select == Some(true),
        allow_custom_answer: q.allow_custom_answer,
        initial_answer: q.initial_answer.clone(),
        required: q.required,
    }
}

/// `(header, answer)` for the answers a resolved request carries, in question order.
fn answer_summary(
    questions: &[Question],
    answers: &serde_json::Map<String, Value>,
) -> Vec<(String, String)> {
    questions
        .iter()
        .filter_map(|q| {
            let text = match answers.get(&q.id)? {
                Value::String(s) => s.clone(),
                Value::Array(list) => list
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                other => other.to_string(),
            };
            Some((q.header.clone(), text))
        })
        .collect()
}

fn tool_status(status: wire::ItemStatus) -> ToolStatus {
    use wire::ItemStatus as S;
    match status {
        S::Idle | S::Pending | S::Running | S::Waiting => ToolStatus::Running,
        S::Completed => ToolStatus::Completed,
        S::Failed | S::Cancelled | S::Interrupted => ToolStatus::Failed,
    }
}

fn plan_step(step: &wire::PlanStep) -> PlanStep {
    PlanStep {
        text: step.text.clone(),
        status: match step.status {
            wire::PlanStepStatus::Pending => PlanStepStatus::Pending,
            wire::PlanStepStatus::Running => PlanStepStatus::InProgress,
            wire::PlanStepStatus::Completed => PlanStepStatus::Completed,
        },
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

fn compact_json(value: &Value, max: usize) -> String {
    let text = match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let text = first_line(&text);
    if text.chars().count() > max {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    } else {
        text.to_owned()
    }
}

// ---- UI intents → wire commands ---------------------------------------------------------

/// What the backend knows about the thread a UI command targets.
#[derive(Clone, Debug, Default)]
pub struct ThreadFacts {
    /// The running run, if any (needed to interrupt it).
    pub active_run_id: Option<wire_ids::RunId>,
    /// The thread still has the placeholder title, so the first message seeds a real one.
    pub untitled: bool,
    /// The server's own model selection for the thread.
    pub model_selection: Option<wire::ModelSelection>,
    /// The thread's current runtime mode on the server.
    pub runtime_mode: Option<wire::RuntimeMode>,
}

/// The `orchestration.dispatchCommand` payload for a UI intent, or `None` when the intent needs
/// no dispatch (or cannot be carried out, e.g. stopping a thread with no active run).
pub fn dispatch_command(command: &Command, facts: &ThreadFacts) -> Option<wire::Command> {
    let command_id = || wire_ids::CommandId::new(uuid::Uuid::new_v4().to_string());
    match command {
        Command::RevertToTurn {
            thread_id,
            checkpoint_id,
            scope_id,
            restore_files,
        } => Some(wire::Command::CheckpointRollback {
            restore_files: Some(*restore_files),
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            scope_id: wire_ids::CheckpointScopeId::new(scope_id.as_str()),
            checkpoint_id: wire_ids::CheckpointId::new(checkpoint_id.as_str()),
        }),
        Command::SendMessage {
            thread_id,
            message_id,
            text,
            model,
            runtime_mode: _,
            // Uploaded first; the backend puts the uploaded attachments in.
            attachments: _,
            context,
            mode,
        } => Some(wire::Command::MessageDispatch(Box::new(
            wire::MessageDispatch {
                notification: None,
                guest_message_id: None,
                created_by: wire::Actor::User,
                creation_source: wire::CreationSource::Web,
                scheduled_task_id: None,
                sender_thread_id: None,
                linked_sender: None,
                idle_compaction: None,
                fresh_context: None,
                output_schema: None,
                command_id: command_id(),
                thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
                message_id: wire_ids::MessageId::new(message_id.as_str()),
                text: text.clone(),
                context: context.clone(),
                attachments: Vec::new(),
                title_seed: facts
                    .untitled
                    .then(|| crate::model::draft::title_from(text)),
                model_selection: Some(wire_model_selection(model, facts.model_selection.as_ref())),
                source_plan_ref: None,
                restart_continuation_of_run_id: None,
                usage_limit_continuation_of_run_id: None,
                manual_continuation_of_run_id: None,
                steer_follow_up_of_run_id: None,
                steer_follow_up_after_run_ordinal: None,
                usage_limit_recovery_request_id: None,
                // As T3's `dispatchThreadMessage`: a queued message names no intent and waits
                // its turn; the others ask the server to start, or to steer the running turn.
                delivery_intent: match mode {
                    SendMode::Start => Some(wire::DeliveryIntent::Auto),
                    SendMode::Steer => Some(wire::DeliveryIntent::Steer),
                    SendMode::Queue => None,
                },
                explicit_queue: None,
                delegated_completion: None,
                dispatch_mode: match mode {
                    SendMode::Queue => wire::DispatchMode::QueueAfterActive,
                    SendMode::Start | SendMode::Steer => wire::DispatchMode::StartImmediately,
                },
            },
        ))),
        Command::EditQueuedRun {
            thread_id,
            run_id,
            text,
            context,
        } => Some(wire::Command::QueuedRunEdit {
            model_selection: None,
            context: context.clone(),
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            run_id: wire_ids::RunId::new(run_id.as_str()),
            text: text.clone(),
            // Absent: the message keeps its attachments.
            attachments: None,
        }),
        Command::CancelQueuedRun { thread_id, run_id } => Some(wire::Command::QueuedRunCancel {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            run_id: wire_ids::RunId::new(run_id.as_str()),
        }),
        Command::StartQueuedRun { thread_id, run_id } => Some(wire::Command::QueuedRunStart {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            run_id: wire_ids::RunId::new(run_id.as_str()),
        }),
        Command::SteerQueuedRun { thread_id, run_id } => {
            Some(wire::Command::QueuedMessagePromoteToSteer {
                command_id: command_id(),
                thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
                queued_run_id: wire_ids::RunId::new(run_id.as_str()),
                target_run_id: facts.active_run_id.clone()?,
            })
        }
        Command::Stop { thread_id } => Some(wire::Command::RunInterrupt {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            run_id: facts.active_run_id.clone()?,
            reason: None,
            hold_queue: None,
        }),
        Command::RespondToApproval {
            thread_id,
            request_id,
            decision,
        } => Some(wire::Command::RuntimeRequestRespond {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            request_id: wire_ids::RuntimeRequestId::new(request_id.as_str()),
            decision: Some(match decision {
                ApprovalDecision::Approve => wire::ApprovalDecision::Accept,
                ApprovalDecision::ApproveForSession => wire::ApprovalDecision::AcceptForSession,
                ApprovalDecision::ApproveAlways => wire::ApprovalDecision::AcceptAlways,
                ApprovalDecision::Deny => wire::ApprovalDecision::Decline,
                ApprovalDecision::Cancel => wire::ApprovalDecision::Cancel,
            }),
            feedback: None,
            answers: None,
            attachments_by_question_id: None,
        }),
        Command::RespondToQuestion {
            thread_id,
            request_id,
            answers,
        } => Some(wire::Command::RuntimeRequestRespond {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            request_id: wire_ids::RuntimeRequestId::new(request_id.as_str()),
            decision: None,
            feedback: None,
            answers: Some(answers_to_json(answers)),
            attachments_by_question_id: None,
        }),
        Command::DismissQuestion {
            thread_id,
            request_id,
        } => Some(wire::Command::ThreadUserInputDismiss {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            request_id: wire_ids::RuntimeRequestId::new(request_id.as_str()),
        }),
        Command::ArchiveThread { thread_id } => Some(wire::Command::ThreadArchive {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
        }),
        Command::UnarchiveThread { thread_id } => Some(wire::Command::ThreadUnarchive {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
        }),
        Command::VisitThread {
            thread_id,
            visited_at,
            opened,
            search_query,
        } => Some(wire::Command::ThreadVisit {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            visited_at: visited_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            // Older servers ignore the flag and only move the read watermark.
            opened: opened.then_some(true),
            search_query: search_query.clone(),
        }),
        Command::SetThreadSettled {
            thread_id,
            settled: true,
        } => Some(wire::Command::ThreadSettle {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            expected_latest_run_id: None,
            settled_at: None,
        }),
        Command::SetThreadSettled {
            thread_id,
            settled: false,
        } => Some(wire::Command::ThreadUnsettle {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            reason: "user".to_owned(),
            restore_unsettled_at: None,
        }),
        Command::SetThreadPinned {
            thread_id,
            pinned: true,
        } => Some(wire::Command::ThreadPin {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            order_key: None,
        }),
        Command::SetThreadPinned {
            thread_id,
            pinned: false,
        } => Some(wire::Command::ThreadUnpin {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
        }),
        Command::SnoozeThread { thread_id, until } => Some(wire::Command::ThreadSnooze {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            snoozed_until: until.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }),
        Command::WakeThread { thread_id } => Some(wire::Command::ThreadUnsnooze {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            reason: "user".to_owned(),
        }),
        Command::MarkThreadUnread { thread_id } => Some(wire::Command::ThreadMarkUnread {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
        }),
        Command::SetThreadAutoSettle { thread_id, enabled } => {
            Some(wire::Command::ThreadAutoSettleSet {
                command_id: command_id(),
                thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
                enabled: *enabled,
            })
        }
        Command::UnlinkIssue { thread_id, link } => Some(wire::Command::ThreadIssueUnlink {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            tracker: link.tracker.clone(),
            host: link.host.clone(),
            scope: link.scope.clone(),
            key: link.key.clone(),
        }),
        Command::UnlinkPullRequest { thread_id, url } => {
            // The key the server knows the link by is the one its URL names.
            let key = wire::parse_pull_request_url(url)?;
            Some(wire::Command::ThreadPullRequestUnlink {
                command_id: command_id(),
                thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
                host: key.host,
                repository: key.repository,
                number: key.number,
            })
        }
        Command::SetPullRequestWatching {
            thread_id,
            url,
            watching,
        } => {
            let key = wire::parse_pull_request_url(url)?;
            Some(wire::Command::ThreadPullRequestWatch {
                command_id: command_id(),
                thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
                host: key.host,
                repository: key.repository,
                number: key.number,
                watching: *watching,
                until: None,
                checks_pending: None,
                expected_ended_watch: None,
                link: None,
            })
        }
        Command::RegenerateThreadTitle { thread_id } => Some(wire::Command::ThreadMetadataUpdate {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            title: None,
            regenerate_title: Some(true),
            branch: None,
            worktree_path: None,
            expected_worktree_path: None,
            expected_branch: None,
            continuation: None,
            expected_empty: None,
            limit_recovery: None,
            linked_pull_request: None,
        }),
        Command::DeleteThread { thread_id } => Some(wire::Command::ThreadDelete {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            only_if_unused: None,
        }),
        Command::SetThreadBranch {
            thread_id,
            branch,
            expected,
        } => Some(wire::Command::ThreadMetadataUpdate {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            title: None,
            regenerate_title: None,
            branch: Some(Some(branch.clone())),
            worktree_path: None,
            expected_worktree_path: None,
            expected_branch: Some(expected.clone()),
            continuation: None,
            expected_empty: None,
            limit_recovery: None,
            linked_pull_request: None,
        }),
        Command::RenameThread { thread_id, title } => Some(wire::Command::ThreadMetadataUpdate {
            command_id: command_id(),
            thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
            title: Some(title.clone()),
            regenerate_title: None,
            branch: None,
            worktree_path: None,
            expected_worktree_path: None,
            expected_branch: None,
            continuation: None,
            expected_empty: None,
            limit_recovery: None,
            linked_pull_request: None,
        }),
        Command::AddEnvironment { .. }
        | Command::CreateProject { .. }
        | Command::LaunchThread { .. }
        | Command::LoadSurface { .. }
        | Command::ResumeCli { .. }
        | Command::LoadAttachment { .. }
        | Command::LoadIssue { .. }
        | Command::ReadPullRequest { .. }
        | Command::SaveScheduledTask { .. }
        | Command::SetScheduledTaskEnabled { .. }
        | Command::RunScheduledTask { .. }
        | Command::DeleteScheduledTask { .. }
        | Command::ReadDraftWorktrees { .. }
        | Command::LoadRefs { .. }
        | Command::LoadGitStatus { .. }
        | Command::RunGitAction { .. }
        | Command::PullGitBranch { .. }
        | Command::ListDirectory { .. }
        | Command::ReadFile { .. }
        | Command::ReadImage { .. }
        | Command::SearchEntries { .. }
        | Command::SearchPaletteFiles { .. }
        | Command::SearchThreads { .. }
        | Command::RenameProject { .. }
        | Command::SetProjectArchived { .. }
        | Command::SetProjectPinned { .. }
        | Command::UpdateProject { .. }
        | Command::LoadArchived { .. }
        | Command::DeleteProject { .. }
        | Command::BrowseDirectory { .. }
        | Command::RemoveEnvironment { .. }
        | Command::RenameEnvironment { .. }
        | Command::ReconnectEnvironment { .. }
        | Command::RefreshNetworkAccess
        | Command::SetRemoteAccess { .. }
        | Command::AskServerWork
        | Command::StopServer { .. }
        | Command::SetBuiltInTailscale { .. }
        | Command::ControlServer { .. }
        | Command::RestartServerWhenIdle(_)
        | Command::SetTailscaleHostname { .. }
        | Command::SetLinkedEnvironments { .. }
        | Command::SetLimitRecoverySetting { .. }
        | Command::SetWorktrunk { .. }
        | Command::SetTextGenerationModel { .. }
        | Command::MutateProviderInstance { .. }
        | Command::UpdateProvider(_)
        | Command::UpdateAllProviders(_)
        | Command::RefreshProviders
        | Command::RefreshUsageLimits { .. }
        | Command::RefreshWorkspaceSkills { .. }
        | Command::ReadUsage { .. }
        | Command::RefreshLimits { .. }
        | Command::CreatePairingLink { .. }
        | Command::RevokeDevice { .. }
        | Command::RevokePairingLink { .. }
        | Command::RevokeOtherDevices
        | Command::RefreshLinks
        | Command::LinkEnvironment { .. }
        | Command::Import(_)
        | Command::UnlinkEnvironment { .. }
        | Command::DiscoverMachines
        | Command::RequestAccess { .. }
        | Command::RefreshMachines
        | Command::LinkMachine { .. }
        | Command::UnlinkMachine { .. }
        | Command::AnswerAccessRequest { .. }
        | Command::SetAccessRequestsEnabled(_)
        | Command::OpenLinkedThread { .. }
        | Command::RetryLinkedThread { .. }
        | Command::LoadEarlierLinked { .. }
        | Command::LoadDiff { .. }
        | Command::AnswerSecret { .. }
        | Command::AnswerLinkRequest { .. }
        | Command::StartMcpSignIn { .. }
        | Command::CompleteMcpSignIn { .. }
        | Command::LoadMarkdownImage { .. }
        | Command::LoadHtmlRender { .. }
        | Command::UpdateModelFavorites { .. }
        | Command::OpenHtmlRender { .. }
        | Command::OpenEditor(_) => None,
    }
}

/// The unary RPC (tag and payload) that fetches a diff.
pub fn diff_rpc(thread_id: &ThreadId, request: DiffRequest) -> (&'static str, Value) {
    match request {
        DiffRequest::Full { to } => (
            "orchestration.getFullThreadDiff",
            serde_json::json!({"threadId": thread_id.as_str(), "toTurnCount": to}),
        ),
        DiffRequest::Turn { n } => (
            "orchestration.getTurnDiff",
            serde_json::json!({
                "threadId": thread_id.as_str(),
                "fromTurnCount": n.saturating_sub(1),
                "toTurnCount": n
            }),
        ),
    }
}

/// The patch text in a `ThreadTurnDiff` result: the thread folder's own diff, then each tracked
/// repository's with its paths prefixed by where that repository lives.
pub fn diff_text(result: &Value) -> String {
    let mut out = result
        .get("diff")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let repositories = result
        .get("repositories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for repository in repositories {
        let Some(diff) = repository.get("diff").and_then(Value::as_str) else {
            continue;
        };
        let prefix = repository
            .get("relativePath")
            .and_then(Value::as_str)
            .map(|p| p.trim_matches('/'))
            .filter(|p| !p.is_empty() && *p != ".")
            .or_else(|| repository.get("name").and_then(Value::as_str));
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        match prefix {
            Some(prefix) => out.push_str(&prefix_diff_paths(diff, prefix)),
            None => out.push_str(diff),
        }
    }
    out
}

/// Rewrites `a/x b/x` headers and `---`/`+++` lines so paths carry `prefix/`.
fn prefix_diff_paths(diff: &str, prefix: &str) -> String {
    diff.split_inclusive('\n')
        .map(|line| {
            let body = line.trim_end_matches('\n');
            let newline = &line[body.len()..];
            if let Some(rest) = body.strip_prefix("diff --git a/") {
                if let Some((old, new)) = rest.rsplit_once(" b/") {
                    return format!("diff --git a/{prefix}/{old} b/{prefix}/{new}{newline}");
                }
            } else if let Some(path) = body.strip_prefix("--- a/") {
                return format!("--- a/{prefix}/{path}{newline}");
            } else if let Some(path) = body.strip_prefix("+++ b/") {
                return format!("+++ b/{prefix}/{path}{newline}");
            }
            line.to_owned()
        })
        .collect()
}

/// The `peerLinks.link` payload for a link URL (or host and code) and the access to link at.
/// A link URL carries its code; a bare host needs `code`.
pub fn peer_link_request(
    target: &str,
    code: Option<&str>,
    access: crate::model::LinkAccess,
) -> Result<Value, String> {
    use kiln_client::pairing::PairingTarget;
    let parsed = match code.map(str::trim).filter(|c| !c.is_empty()) {
        Some(code) => PairingTarget::from_host_and_code(target, code),
        None => PairingTarget::parse(target),
    }
    .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "url": parsed.base_url.as_str().trim_end_matches('/'),
        "pairingCode": parsed.code,
        "access": access.wire(),
    }))
}

/// What the user is told about linking back (`kiln.peerLinks.linkBack`): done, or why not.
pub fn link_back_notice(answer: &Result<Value, kiln_client::environment::MutationError>) -> String {
    match answer {
        Ok(answer) if answer["type"] == "linked" => format!(
            "{} linked back to this machine.",
            answer["link"]["label"]
                .as_str()
                .unwrap_or("The other machine")
        ),
        Ok(answer) => answer["message"]
            .as_str()
            .unwrap_or("The other machine did not link back; link it from there.")
            .to_owned(),
        // An older server here has no such method.
        Err(_) => {
            "This computer's server can't ask the other machine to link back; link it from there."
                .to_owned()
        }
    }
}

/// What to tell the user when a `peerLinks.*` call failed: the link error's own message.
pub fn peer_link_error(error: &kiln_client::environment::MutationError) -> String {
    use kiln_client::environment::MutationError as E;
    match error {
        E::Defect(_) => "This server does not support linked environments.".to_owned(),
        E::NotConnected => "Not connected to the server.".to_owned(),
        other => other.to_string(),
    }
}

/// The `projects.mutate` payload that registers a folder as a project, as T3's web client sends
/// it: the folder is created when missing and no default model is chosen.
pub fn create_project_mutation(
    project_id: &ProjectId,
    title: &str,
    workspace_root: &str,
) -> wire_project::ProjectCreate {
    wire_project::ProjectCreate {
        command_id: wire_ids::CommandId::new(uuid::Uuid::new_v4().to_string()),
        project_id: wire_ids::ProjectId::new(project_id.as_str()),
        title: title.to_owned(),
        workspace_root: workspace_root.to_owned(),
        create_workspace_root_if_missing: Some(true),
        default_model_selection: None,
    }
}

/// The `orchestration.launchThread` input for a new-thread draft's first send, as T3's web client
/// builds it (`startThreadTurn` with a bootstrap): the title is seeded from the message and the
/// server may replace it, and the workspace strategy says whether the thread works in the
/// project's folder, an existing worktree, or a worktree the server prepares.
pub fn launch_input(
    command: &Command,
    project_id: &ProjectId,
    attachments: &[wire::ChatAttachment],
) -> Option<Value> {
    let Command::LaunchThread {
        thread_id,
        message_id,
        text,
        model,
        runtime_mode,
        workspace,
        ..
    } = command
    else {
        return None;
    };
    Some(serde_json::json!({
        "commandId": uuid::Uuid::new_v4().to_string(),
        "creationSource": serde_json::to_value(wire::CreationSource::Web).ok()?,
        "threadId": thread_id.as_str(),
        "projectId": project_id.as_str(),
        "title": crate::model::draft::title_from(text),
        "generateTitle": true,
        "modelSelection": serde_json::to_value(wire_model_selection(model, None)).ok()?,
        "runtimeMode": serde_json::to_value(wire_runtime_mode(*runtime_mode)).ok()?,
        "interactionMode": serde_json::to_value(wire::InteractionMode::Default).ok()?,
        "workspaceStrategy": serde_json::to_value(wire_workspace_strategy(workspace)).ok()?,
        "initialMessage": {
            "messageId": message_id.as_str(),
            "text": text,
            "attachments": attachments,
        },
    }))
}

/// The `kiln.terminalThreads.launch` input for a draft whose thread runs in the terminal: as
/// [`launch_input`], with the first message as the CLI's prompt.
pub fn terminal_launch_input(
    command: &Command,
    project_id: &ProjectId,
) -> Option<terminal_thread::LaunchInput> {
    let Command::LaunchThread {
        thread_id,
        text,
        model,
        runtime_mode,
        workspace,
        ..
    } = command
    else {
        return None;
    };
    Some(terminal_thread::LaunchInput {
        command_id: uuid::Uuid::new_v4().to_string(),
        thread_id: Some(wire_ids::ThreadId::new(thread_id.as_str())),
        creation_source: Some(wire::CreationSource::Web),
        project_id: project_id.as_str().to_owned(),
        title: crate::model::draft::title_from(text),
        generate_title: Some(true),
        model_selection: wire_model_selection(model, None),
        runtime_mode: wire_runtime_mode(*runtime_mode),
        interaction_mode: wire::InteractionMode::Default,
        workspace_strategy: wire_workspace_strategy(workspace),
        initial_message: (!text.is_empty()).then(|| text.clone()),
    })
}

pub fn wire_workspace_strategy(plan: &WorkspacePlan) -> wire::WorkspaceStrategy {
    match plan {
        WorkspacePlan::Root { branch } => wire::WorkspaceStrategy::Root {
            branch: branch.clone(),
        },
        WorkspacePlan::ExistingWorktree {
            worktree_path,
            branch,
        } => wire::WorkspaceStrategy::ExistingWorktree {
            worktree_path: worktree_path.clone(),
            branch: branch.clone(),
        },
        WorkspacePlan::Worktree {
            base_ref,
            branch,
            start_from_origin,
        } => wire::WorkspaceStrategy::Worktree {
            base_ref: base_ref.clone(),
            branch: branch.clone(),
            // The web client sends the flag only when it is on.
            start_from_origin: start_from_origin.then_some(true),
            repositories: None,
        },
    }
}

/// The `vcs.listRefs` input for one page of a project folder's refs: those matching `query`
/// (all of them when it is empty), starting at `cursor`.
pub fn list_refs_input(cwd: &str, query: &str, cursor: u64) -> Value {
    let mut input = serde_json::json!({"cwd": cwd, "limit": REFS_PAGE_SIZE});
    if !query.is_empty() {
        input["query"] = Value::String(query.chars().take(256).collect());
    }
    if cursor > 0 {
        input["cursor"] = Value::from(cursor);
    }
    input
}

/// A `vcs.listRefs` result as the draft's picker needs it.
pub fn ref_list(result: &Value) -> RefList {
    let flag = |value: &Value, key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
    RefList {
        is_repo: flag(result, "isRepo"),
        has_primary_remote: flag(result, "hasPrimaryRemote"),
        refs: result
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| {
                Some(GitRef {
                    name: r.get("name")?.as_str()?.to_owned(),
                    is_remote: flag(r, "isRemote"),
                    current: flag(r, "current"),
                    is_default: flag(r, "isDefault"),
                    worktree_path: r
                        .get("worktreePath")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })
            })
            .collect(),
        next_cursor: result.get("nextCursor").and_then(Value::as_u64),
        total_count: result
            .get("totalCount")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    }
}

/// The `projects.mutate` payload for a project command: a rename, archiving or bringing back,
/// or removal (with its threads, as T3's "Remove project" does). `None` for other commands.
pub fn project_mutation(command: &Command) -> Option<serde_json::Value> {
    let command_id = wire_ids::CommandId::new(uuid::Uuid::new_v4().to_string());
    let value = match command {
        Command::RenameProject { project_id, title } => {
            serde_json::to_value(wire_project::ProjectUpdate {
                title: Some(title.clone()),
                ..wire_project::ProjectUpdate::new(
                    command_id,
                    wire_ids::ProjectId::new(project_id.as_str()),
                )
            })
        }
        Command::SetProjectArchived {
            project_id,
            archived,
        } => serde_json::to_value(wire_project::ProjectUpdate {
            archived: Some(*archived),
            ..wire_project::ProjectUpdate::new(
                command_id,
                wire_ids::ProjectId::new(project_id.as_str()),
            )
        }),
        Command::SetProjectPinned { project_id, pinned } => {
            serde_json::to_value(wire_project::ProjectUpdate {
                pinned: Some(*pinned),
                ..wire_project::ProjectUpdate::new(
                    command_id,
                    wire_ids::ProjectId::new(project_id.as_str()),
                )
            })
        }
        Command::UpdateProject { project_id, change } => {
            let mut update = wire_project::ProjectUpdate::new(
                command_id,
                wire_ids::ProjectId::new(project_id.as_str()),
            );
            match change {
                ProjectChange::DefaultModel(model) => {
                    update.default_model_selection =
                        Some(model.as_ref().map(|m| wire_model_selection(m, None)));
                }
                ProjectChange::DefaultThreadEnvMode(mode) => {
                    update.default_thread_env_mode = Some(mode.map(wire_thread_env_mode));
                }
                ProjectChange::AutoPull(on) => update.auto_pull = Some(*on),
                ProjectChange::Scripts(scripts) => {
                    update.scripts = Some(scripts.iter().map(wire_script).collect::<Option<_>>()?);
                }
            }
            serde_json::to_value(update)
        }
        Command::DeleteProject { project_id } => {
            serde_json::to_value(wire_project::ProjectDelete {
                command_id,
                project_id: wire_ids::ProjectId::new(project_id.as_str()),
                force: Some(true),
            })
        }
        _ => return None,
    };
    value.ok()
}

/// What to say when a thread or project command was refused.
pub fn action_failure_title(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::RenameThread { .. } => "Failed to rename thread",
        Command::RevertToTurn { .. } => "Failed to rewind thread",
        Command::ArchiveThread { .. } => "Failed to archive thread",
        Command::UnarchiveThread { .. } => "Failed to unarchive thread",
        Command::DeleteThread { .. } => "Failed to delete thread",
        Command::SetThreadSettled { settled: true, .. } => "Failed to settle thread",
        Command::SetThreadSettled { settled: false, .. } => "Failed to unsettle thread",
        Command::SetThreadPinned { pinned: true, .. } => "Failed to pin thread",
        Command::SetThreadPinned { pinned: false, .. } => "Failed to unpin thread",
        Command::SnoozeThread { .. } => "Failed to snooze thread",
        Command::WakeThread { .. } => "Failed to wake thread",
        Command::MarkThreadUnread { .. } => "Failed to mark thread unread",
        Command::RegenerateThreadTitle { .. } => "Failed to regenerate title",
        Command::SetThreadAutoSettle { .. } => "Failed to update auto-settle",
        Command::UnlinkPullRequest { .. } => "Failed to unlink pull request",
        Command::SetPullRequestWatching { watching: true, .. } => "Failed to watch pull request",
        Command::SetPullRequestWatching {
            watching: false, ..
        } => "Failed to stop watching pull request",
        Command::UnlinkIssue { .. } => "Failed to unlink issue",
        Command::SetProjectPinned { pinned: true, .. } => "Failed to pin project",
        Command::SetProjectPinned { pinned: false, .. } => "Failed to unpin project",
        Command::UpdateProject { .. } => "Failed to save project settings",
        Command::RenameProject { .. } => "Failed to rename project",
        Command::SetProjectArchived { archived: true, .. } => "Failed to archive project",
        Command::SetProjectArchived {
            archived: false, ..
        } => "Failed to unarchive project",
        Command::DeleteProject { .. } => "Failed to remove project",
        _ => return None,
    })
}

// ---- workspace files -------------------------------------------------------------------

/// The `projects.listEntries` input for one folder (empty: the top level of the workspace).
pub fn list_entries_input(cwd: &str, directory: &str) -> Value {
    serde_json::json!({"cwd": cwd, "directoryPath": directory})
}

/// The entries of a `projects.listEntries` answer.
pub fn file_entries(result: &Value) -> Vec<FileEntry> {
    result
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let kind = match entry.get("kind")?.as_str()? {
                "directory" => EntryKind::Directory,
                "file" => EntryKind::File,
                _ => return None,
            };
            Some(FileEntry {
                path: entry.get("path")?.as_str()?.to_owned(),
                kind,
                ignored: entry
                    .get("ignored")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

/// The `projects.readFile` input for one workspace file.
pub fn read_file_input(cwd: &str, path: &str) -> Value {
    serde_json::json!({"cwd": cwd, "relativePath": path})
}

/// The text of a `projects.readFile` answer.
pub fn file_text(result: &Value) -> Result<FileBody, String> {
    let contents = result
        .get("contents")
        .and_then(Value::as_str)
        .ok_or("The server sent no file contents.")?;
    Ok(FileBody::Text {
        contents: contents.to_owned(),
        byte_length: result
            .get("byteLength")
            .and_then(Value::as_u64)
            .unwrap_or(contents.len() as u64),
        truncated: result
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// The server refused to read the file because it is not text.
pub fn is_binary_failure(error: &kiln_client::environment::MutationError) -> bool {
    matches!(
        error,
        kiln_client::environment::MutationError::Rejected { error, .. }
            if error.get("failure").and_then(Value::as_str) == Some("binary_file")
    )
}

/// The `filesystem.getMetadata` input that sizes one file by its full path.
pub fn metadata_input(cwd: &str, path: &str) -> Value {
    serde_json::json!({"paths": [format!("{}/{path}", cwd.trim_end_matches('/'))]})
}

/// The size in a `filesystem.getMetadata` answer for one file.
pub fn metadata_size(result: &Value) -> Option<u64> {
    result
        .get("entries")?
        .as_array()?
        .first()?
        .get("byteLength")?
        .as_u64()
}

/// What to tell the user when a listing or a read failed: the reason, not the wrapper around it.
pub fn file_error(error: &kiln_client::environment::MutationError) -> String {
    use kiln_client::environment::MutationError as E;
    match error {
        E::Rejected { error, message } => error
            .pointer("/cause/message")
            .and_then(Value::as_str)
            .map_or_else(|| message.clone(), str::to_owned),
        other => project_error(other),
    }
}

/// The `filesystem.browse` payload for a partly typed folder path.
pub fn browse_input(partial_path: &str) -> wire_project::FilesystemBrowseInput {
    wire_project::FilesystemBrowseInput {
        partial_path: partial_path.to_owned(),
        cwd: None,
    }
}

pub fn directory_listing(result: &wire_project::FilesystemBrowseResult) -> DirectoryListing {
    DirectoryListing {
        parent_path: result.parent_path.clone(),
        entries: result
            .entries
            .iter()
            .map(|entry| DirectoryEntry {
                name: entry.name.clone(),
                full_path: entry.full_path.clone(),
            })
            .collect(),
    }
}

/// What to tell the user when a request to add a project or browse folders failed.
pub fn project_error(error: &kiln_client::environment::MutationError) -> String {
    use kiln_client::environment::MutationError as E;
    match error {
        E::NotConnected => "Not connected to the server.".to_owned(),
        E::Defect(_) => "This server could not complete the request.".to_owned(),
        other => other.to_string(),
    }
}

/// What to tell the user when a diff request failed.
pub fn diff_error(error: &kiln_client::environment::MutationError) -> String {
    use kiln_client::environment::MutationError as E;
    match error {
        E::Defect(_) => "This server doesn't support diffs yet.".to_owned(),
        E::NotConnected => "Not connected to the server.".to_owned(),
        other => other.to_string(),
    }
}

/// The turns of a thread that have a diff: those with a ready checkpoint in the thread's own
/// scope. Turn counts are run ordinals, so a rewound-and-continued thread skips some.
pub fn turns(projection: &wire::ThreadProjection) -> Vec<u64> {
    // Only a completed run's checkpoint is a turn the server will diff (`getTurnDiff`).
    let completed = |run: &Option<wire_ids::RunId>| {
        projection
            .runs
            .iter()
            .any(|r| Some(&r.id) == run.as_ref() && r.status == wire::RunStatus::Completed)
    };
    let mut turns: Vec<u64> = projection
        .checkpoints
        .iter()
        .filter(|c| c.status == wire::CheckpointStatus::Ready)
        .filter(|c| completed(&c.run_id))
        .filter(|c| is_thread_scope(projection, &c.scope_id))
        .filter_map(|c| c.app_run_ordinal)
        .collect();
    turns.sort_unstable();
    turns.dedup();
    turns
}

/// A repository tracked beside the thread's folder has checkpoints of its own; they follow the
/// thread's and are never a place to rewind to.
fn is_thread_scope(
    projection: &wire::ThreadProjection,
    scope: &wire_ids::CheckpointScopeId,
) -> bool {
    projection
        .checkpoint_scopes
        .iter()
        .find(|s| &s.id == scope)
        .is_none_or(|s| s.repository_path.is_none())
}

/// A thread's checkpoints for the UI: its turns, and where each user message can rewind to
/// (T3's `deriveRevertTurnCountByUserMessageId`). A message rewinds to the state after the
/// previous *visible* run (rolled-back runs are not visible), or the thread's start for the
/// first one; a run that has no checkpoint, or is still going, offers nothing.
pub fn checkpoints(projection: &wire::ThreadProjection) -> ThreadCheckpoints {
    use std::collections::{HashMap, HashSet};
    let rewindable = |c: &&wire::Checkpoint| {
        c.status != wire::CheckpointStatus::Stale && is_thread_scope(projection, &c.scope_id)
    };
    let mut by_run: HashMap<&wire_ids::RunId, &wire::Checkpoint> = HashMap::new();
    for checkpoint in projection.checkpoints.iter().filter(rewindable) {
        if let (Some(run), Some(_)) = (&checkpoint.run_id, checkpoint.app_run_ordinal) {
            by_run.insert(run, checkpoint);
        }
    }
    let start = projection
        .checkpoints
        .iter()
        .filter(rewindable)
        .rfind(|c| c.ordinal_within_scope == 0 && c.app_run_ordinal.is_none());
    let unsettled: HashSet<&wire_ids::RunId> = projection
        .runs
        .iter()
        .filter(|run| {
            matches!(
                run.status,
                wire::RunStatus::Queued
                    | wire::RunStatus::Preparing
                    | wire::RunStatus::Starting
                    | wire::RunStatus::Running
                    | wire::RunStatus::Waiting
            )
        })
        .map(|run| &run.id)
        .collect();

    // A fork's inherited rows are its source's: there is nothing here to rewind to.
    let mut rows: Vec<&wire::ProjectedTurnItem> = projection
        .visible_turn_items
        .iter()
        .filter(|row| row.visibility != wire::TurnItemVisibility::Inherited)
        .collect();
    rows.sort_by_key(|row| row.position);
    let mut reverts = HashMap::new();
    let mut targets: HashMap<&wire_ids::RunId, Option<&wire::Checkpoint>> = HashMap::new();
    let mut previous: Option<&wire_ids::RunId> = None;
    for item in rows.into_iter().filter_map(|row| row.item.known()) {
        let Some(run) = &item.run_id else { continue };
        if !targets.contains_key(run) {
            let target = match previous {
                None => start,
                Some(previous) => by_run.get(previous).copied(),
            };
            targets.insert(run, target);
            previous = Some(run);
        }
        let wire::TurnItemBody::UserMessage(message) = &item.body else {
            continue;
        };
        if !matches!(
            message.input_intent,
            wire::InputIntent::TurnStart | wire::InputIntent::QueuedTurn
        ) || unsettled.contains(run)
        {
            continue;
        }
        if let Some(Some(target)) = targets.get(run) {
            reverts.insert(
                ItemId::new(message.message_id.as_str()),
                RevertPoint {
                    turn: target.app_run_ordinal.unwrap_or(0),
                    checkpoint_id: target.id.to_string(),
                    scope_id: target.scope_id.to_string(),
                    files_restorable: target.status == wire::CheckpointStatus::Ready,
                },
            );
        }
    }
    ThreadCheckpoints {
        turns: turns(projection),
        reverts,
    }
}

/// `message.dispatch` carries no runtime mode, so a composer mode that differs from the
/// thread's is applied first with `thread.runtime-mode.set`.
pub fn runtime_mode_update(command: &Command, facts: &ThreadFacts) -> Option<wire::Command> {
    let Command::SendMessage {
        thread_id,
        runtime_mode,
        ..
    } = command
    else {
        return None;
    };
    let wanted = wire_runtime_mode(*runtime_mode);
    (facts.runtime_mode? != wanted).then(|| wire::Command::ThreadRuntimeModeSet {
        command_id: wire_ids::CommandId::new(uuid::Uuid::new_v4().to_string()),
        thread_id: wire_ids::ThreadId::new(thread_id.as_str()),
        runtime_mode: wanted,
    })
}

#[cfg(test)]
mod tests;

/// The server's message for a rewind that failed (`thread.rollbackFailure`), if the thread's
/// current rollback request has one.
pub fn rollback_failure(projection: &wire::ThreadProjection) -> Option<String> {
    let failure = projection.thread.rollback_failure.as_ref()?.as_ref()?;
    let request = projection.thread.rollback_request_id.as_ref()?;
    (failure.get("requestId")?.as_str()? == request.as_str())
        .then(|| failure.get("message")?.as_str().map(str::to_owned))
        .flatten()
}

/// The `orchestration.searchThreads` input for the palette's query: T3 cuts it to 200 characters.
pub fn search_threads_input(query: &str) -> Value {
    let query: String = query.trim().chars().take(200).collect();
    serde_json::json!({"query": query})
}

/// The message hits of one environment's answer.
pub fn search_hits(
    environment_id: &EnvironmentId,
    answer: &Value,
) -> Vec<crate::model::search::SearchHit> {
    let Ok(result) = serde_json::from_value::<wire::SearchThreadsResult>(answer.clone()) else {
        return Vec::new();
    };
    result
        .matches
        .into_iter()
        .map(|hit| crate::model::search::SearchHit {
            environment_id: environment_id.clone(),
            thread_id: ThreadId::new(hit.thread_id.as_str()),
            message_id: hit.message_id.map(|id| id.to_string()),
            from_user: hit.source == wire::ThreadSearchSource::User,
            snippet: hit.snippet,
            created_at: hit.message_created_at,
            quality: hit.quality,
            hits: hit.hits,
        })
        .collect()
}

// ---- scheduled tasks -----------------------------------------------------------------------

/// A scheduled task as the page shows it.
pub fn scheduled_task(
    task: &kiln_protocol::scheduled_task::ScheduledTask,
) -> crate::model::ScheduledTask {
    use crate::model::{LastRun, TaskSchedule, TaskWorkspace, ThreadMode};
    use kiln_protocol::scheduled_task as st;
    let schedule = match &task.schedule {
        st::Schedule::Interval { every_ms } => TaskSchedule::Interval {
            every_ms: *every_ms,
        },
        st::Schedule::FixedTime {
            time_of_day,
            weekdays,
        } => TaskSchedule::FixedTime {
            time_of_day: time_of_day.clone(),
            weekdays: weekdays.clone().unwrap_or_default(),
        },
        st::Schedule::Once { run_at } => TaskSchedule::Once {
            run_at: DateTime::parse_from_rfc3339(run_at)
                .map(|at| at.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
        },
        st::Schedule::Webhook { .. } => TaskSchedule::Webhook,
    };
    let workspace = match &task.workspace_strategy {
        wire::WorkspaceStrategy::Worktree { base_ref, .. } => TaskWorkspace::Worktree {
            base_ref: base_ref.clone(),
        },
        wire::WorkspaceStrategy::ExistingWorktree { worktree_path, .. } => {
            TaskWorkspace::Existing {
                path: worktree_path.clone(),
            }
        }
        wire::WorkspaceStrategy::Root { .. } => TaskWorkspace::Root,
    };
    let text = |value: Value| value.as_str().unwrap_or_default().to_owned();
    crate::model::ScheduledTask {
        id: task.id.to_string(),
        title: task.title.clone(),
        prompt: task.prompt.clone(),
        enabled: task.enabled,
        schedule,
        project_id: ProjectId::new(task.project_id.as_str()),
        thread_id: task.thread_id.as_ref().map(|t| ThreadId::new(t.as_str())),
        thread_mode: match task.mode() {
            st::ThreadMode::NewThread => ThreadMode::NewThread,
            st::ThreadMode::Continue => ThreadMode::Continue,
            st::ThreadMode::FreshSession => ThreadMode::FreshSession,
        },
        workspace,
        model: model_selection(&task.model_selection),
        model_wire: serde_json::to_value(&task.model_selection).unwrap_or(Value::Null),
        runtime_mode: text(serde_json::to_value(task.runtime_mode).unwrap_or(Value::Null)),
        interaction_mode: text(serde_json::to_value(task.interaction_mode).unwrap_or(Value::Null)),
        last_run: match task.last_run_status {
            st::RunStatus::Never => LastRun::Never,
            st::RunStatus::Running => LastRun::Running,
            st::RunStatus::Succeeded => LastRun::Succeeded,
            st::RunStatus::Failed => LastRun::Failed,
        },
        last_run_error: task.last_run_error.clone().filter(|e| !e.is_empty()),
        next_run_at: task.next_run_at.map(|at| at.as_datetime()),
        last_run_at: task.last_run_at.map(|at| at.as_datetime()),
        run_count: task.run_count,
        blocked_by_policy: task.blocked_by_policy.clone(),
    }
}

/// An environment's list for the page.
pub fn scheduled_tasks(
    state: &kiln_client::scheduled::ScheduledTasksState,
) -> crate::model::EnvironmentTasks {
    crate::model::EnvironmentTasks {
        loaded: state.loaded,
        tasks: state.tasks.iter().map(scheduled_task).collect(),
        time_zone: state.time_zone.clone(),
        error: state.error.clone(),
    }
}

/// What the card says when the thread has no agent session to ask.
pub const MCP_SESSION_ENDED: &str =
    "The agent session has ended. Send a message, then sign in again.";

/// The RPC and payload for starting (no `callback_url`) or finishing a sign-in to an MCP server
/// (`provider.mcpSignIn.start` / `.complete`).
pub fn mcp_sign_in_rpc(
    thread_id: &str,
    provider_thread_id: &str,
    server: &str,
    callback_url: Option<&str>,
) -> (&'static str, Value) {
    let mut payload = serde_json::json!({
        "threadId": thread_id,
        "providerThreadId": provider_thread_id,
        "server": server,
    });
    match callback_url {
        None => ("provider.mcpSignIn.start", payload),
        Some(url) => {
            payload["callbackUrl"] = Value::from(url);
            ("provider.mcpSignIn.complete", payload)
        }
    }
}

/// The address `provider.mcpSignIn.start` answered with; `None` for a server that needs no
/// sign-in any more (and for `complete`'s answer, which has none).
pub fn mcp_sign_in_authorization_url(value: &Value) -> Option<String> {
    value
        .get("authorizationUrl")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A sentence for the sign-in card: the server's `ProviderMcpSignInError.detail` (written to be
/// shown), else a plain account of what went wrong.
pub fn mcp_sign_in_error(server: &str, error: &kiln_client::environment::MutationError) -> String {
    use kiln_client::environment::MutationError as E;
    match error {
        E::Rejected { error, .. } => error
            .get("detail")
            .and_then(Value::as_str)
            .map_or_else(|| format!("Couldn't sign in to {server}."), str::to_owned),
        E::NotConnected | E::Disconnected(_) => "Not connected to the server.".to_owned(),
        _ => format!("Couldn't sign in to {server}."),
    }
}
