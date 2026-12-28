//! The tool registry: upstream's definitions, access levels, validation and dispatch.
//!
//! `definitions.json` holds each tool exactly as `t3 serve` advertises it in `tools/list`
//! (name, title, description, `inputSchema`, `outputSchema`, annotations), captured from a real
//! server, so agents see the same descriptions and schemas. Handlers live behind [`T3Api`].

use std::sync::OnceLock;

use jsonschema::Validator;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::access::{self, Access, Visibility};
use crate::api::{ForwardedSend, T3Api, ToolResult};
use crate::caller::{CallerContext, Capability};
use crate::delegate;
use crate::error::McpFailure;
use crate::html_tools::{self, HtmlPreviewInput, HtmlRenderInput};
use crate::input::*;
use crate::schema_errors;
use kiln_html::HtmlRender;

const DEFINITIONS: &str = include_str!("definitions.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolId {
    OrchestratorCapabilities,
    DelegateTask,
    TaskStatus,
    TaskCancel,
    BackgroundWait,
    RequestSecret,
    SendToUser,
    CreateThreads,
    ThreadUpdate,
    ThreadOrganize,
    PendingRequest,
    Queue,
    WorktreeHandoff,
    ThreadList,
    ThreadRead,
    ThreadSend,
    ThreadWait,
    ThreadInterrupt,
    ThreadSearch,
    ThreadConfigure,
    ThreadTransfer,
    EnvironmentLinks,
    EnvironmentLink,
    EnvironmentUnlink,
    ThreadLaunch,
    ProjectList,
    ProjectRead,
    ProjectCreate,
    ProjectUpdate,
    ProjectDelete,
    ProjectClone,
    EnvironmentRead,
    WorktreeStatus,
    WorktreeList,
    LinkPullRequest,
    LinkPullRequests,
    UnlinkPullRequest,
    UnlinkPullRequests,
    ListThreadPullRequests,
    WatchPullRequest,
    UnwatchPullRequest,
    ListIssues,
    ReadIssue,
    CreateIssue,
    CommentOnIssue,
    SetIssueState,
    LinkIssue,
    UnlinkIssue,
    ListThreadIssues,
    HtmlRender,
    HtmlPreview,
}

/// How each tool is guarded: `(name, id, access, visibility, capability)`. The order is the
/// order of `tools/list` and of `definitions.json`.
const TABLE: &[(&str, ToolId, Access, Visibility, Option<Capability>)] = &[
    (
        "orchestrator_capabilities",
        ToolId::OrchestratorCapabilities,
        Access::Reads,
        Visibility::Everyone,
        None,
    ),
    (
        "delegate_task",
        ToolId::DelegateTask,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        Some(Capability::Orchestration),
    ),
    (
        "task_status",
        ToolId::TaskStatus,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        Some(Capability::Orchestration),
    ),
    (
        "task_cancel",
        ToolId::TaskCancel,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        Some(Capability::Orchestration),
    ),
    (
        "t3_background_wait",
        ToolId::BackgroundWait,
        Access::ReadsAsCaller,
        Visibility::ThreadsWith(Capability::BackgroundWait),
        None,
    ),
    (
        "request_secret",
        ToolId::RequestSecret,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        None,
    ),
    (
        "create_threads",
        ToolId::CreateThreads,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_list",
        ToolId::ThreadList,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_read",
        ToolId::ThreadRead,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_update",
        ToolId::ThreadUpdate,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_send",
        ToolId::ThreadSend,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_wait",
        ToolId::ThreadWait,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_interrupt",
        ToolId::ThreadInterrupt,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_environment_links",
        ToolId::EnvironmentLinks,
        Access::UsesLinks,
        Visibility::WhileLinksOn,
        None,
    ),
    (
        "t3_environment_link",
        ToolId::EnvironmentLink,
        Access::ActsAsCaller,
        Visibility::WhileLinksOn,
        None,
    ),
    (
        "t3_environment_unlink",
        ToolId::EnvironmentUnlink,
        Access::WritesEnvironment,
        Visibility::WhileLinksOn,
        None,
    ),
    (
        "t3_thread_search",
        ToolId::ThreadSearch,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    // `Access::Reads` is the default; setting `modelSelection` writes ([`Tool::access_for`]).
    (
        "t3_thread_configure",
        ToolId::ThreadConfigure,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    // `Access::Reads` is the default; `fork` and `merge_back` write ([`Tool::access_for`]).
    (
        "t3_thread_transfer",
        ToolId::ThreadTransfer,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_organize",
        ToolId::ThreadOrganize,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    // `Access::Reads` is the default; `respond` writes ([`Tool::access_for`]).
    (
        "t3_pending_request",
        ToolId::PendingRequest,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    // Likewise: every action but `list` and `read` writes.
    (
        "t3_queue",
        ToolId::Queue,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_thread_launch",
        ToolId::ThreadLaunch,
        Access::StartsThreads,
        Visibility::Everyone,
        Some(Capability::Orchestration),
    ),
    (
        "t3_project_list",
        ToolId::ProjectList,
        Access::Reads,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_project_read",
        ToolId::ProjectRead,
        Access::Reads,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_project_create",
        ToolId::ProjectCreate,
        Access::AddsProject,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_project_update",
        ToolId::ProjectUpdate,
        Access::WritesEnvironment,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_project_delete",
        ToolId::ProjectDelete,
        Access::WritesEnvironment,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_project_clone",
        ToolId::ProjectClone,
        Access::AddsProject,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_environment_read",
        ToolId::EnvironmentRead,
        Access::Reads,
        Visibility::Everyone,
        None,
    ),
    (
        "t3_worktree_handoff",
        ToolId::WorktreeHandoff,
        Access::ActsAsCaller,
        // It ends the session and continues with a message.
        Visibility::ThreadsWith(Capability::LiveSession),
        Some(Capability::Worktree),
    ),
    (
        "t3_worktree_status",
        ToolId::WorktreeStatus,
        Access::ReadsAsCaller,
        Visibility::ThreadsOnly,
        Some(Capability::Worktree),
    ),
    (
        "t3_worktree_list",
        ToolId::WorktreeList,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Worktree),
    ),
    (
        "link_pull_request",
        ToolId::LinkPullRequest,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::PullRequests),
    ),
    (
        "link_pull_requests",
        ToolId::LinkPullRequests,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::PullRequests),
    ),
    (
        "unlink_pull_request",
        ToolId::UnlinkPullRequest,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::PullRequests),
    ),
    (
        "unlink_pull_requests",
        ToolId::UnlinkPullRequests,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::PullRequests),
    ),
    (
        "list_thread_pull_requests",
        ToolId::ListThreadPullRequests,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::PullRequests),
    ),
    (
        "watch_pull_request",
        ToolId::WatchPullRequest,
        Access::WritesThreads,
        // It wakes the agent with a message.
        Visibility::OutsideOrThreadsWith(Capability::LiveSession),
        Some(Capability::PullRequests),
    ),
    (
        "unwatch_pull_request",
        ToolId::UnwatchPullRequest,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::PullRequests),
    ),
    (
        "list_issues",
        ToolId::ListIssues,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "read_issue",
        ToolId::ReadIssue,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "create_issue",
        ToolId::CreateIssue,
        Access::WritesWithCapability,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "comment_on_issue",
        ToolId::CommentOnIssue,
        Access::WritesWithCapability,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "set_issue_state",
        ToolId::SetIssueState,
        Access::WritesWithCapability,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "link_issue",
        ToolId::LinkIssue,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "unlink_issue",
        ToolId::UnlinkIssue,
        Access::WritesThreads,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "list_thread_issues",
        ToolId::ListThreadIssues,
        Access::Reads,
        Visibility::Everyone,
        Some(Capability::Issues),
    ),
    (
        "send_to_user",
        ToolId::SendToUser,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        None,
    ),
    // Only the caller's thread changes, so read-only sandboxes and plan mode may show a page.
    (
        "html_render",
        ToolId::HtmlRender,
        Access::ActsAsCaller,
        Visibility::ThreadsOnly,
        None,
    ),
    (
        "html_preview",
        ToolId::HtmlPreview,
        Access::ReadsAsCaller,
        Visibility::ThreadsOnly,
        None,
    ),
];

pub struct Tool {
    pub name: &'static str,
    /// The `tools/list` entry.
    pub definition: Value,
    id: ToolId,
    pub access: Access,
    pub visibility: Visibility,
    pub capability: Option<Capability>,
    validator: Validator,
    accepted_arguments: Vec<String>,
}

pub struct Registry {
    tools: Vec<Tool>,
}

impl Registry {
    pub fn builtin() -> &'static Registry {
        static REGISTRY: OnceLock<Registry> = OnceLock::new();
        REGISTRY.get_or_init(|| Registry::load().expect("definitions.json matches the tool table"))
    }

    fn load() -> Result<Registry, String> {
        let definitions: Vec<Value> =
            serde_json::from_str(DEFINITIONS).map_err(|e| e.to_string())?;
        let mut tools = Vec::new();
        for (name, id, access, visibility, capability) in TABLE {
            let definition = definitions
                .iter()
                .find(|d| d["name"] == *name)
                .ok_or_else(|| format!("no definition for {name}"))?
                .clone();
            let schema = &definition["inputSchema"];
            let validator = jsonschema::validator_for(schema).map_err(|e| e.to_string())?;
            let accepted_arguments = schema["properties"]
                .as_object()
                .map(|p| p.keys().cloned().collect())
                .unwrap_or_default();
            tools.push(Tool {
                name,
                definition,
                id: *id,
                access: *access,
                visibility: *visibility,
                capability: *capability,
                validator,
                accepted_arguments,
            });
        }
        if tools.len() != definitions.len() {
            return Err("definitions.json has tools the table does not know".into());
        }
        Ok(Registry { tools })
    }

    /// The tools `caller` is offered (`tools/list`).
    pub fn list<'a>(&'a self, caller: &'a CallerContext) -> impl Iterator<Item = &'a Tool> + 'a {
        self.tools.iter().filter(|t| t.visibility.shows_to(caller))
    }

    /// A tool the caller is offered; a hidden tool does not exist for it.
    pub fn find(&self, name: &str, caller: &CallerContext) -> Option<&Tool> {
        self.tools
            .iter()
            .find(|t| t.name == name && t.visibility.shows_to(caller))
    }
}

/// `tools/call` failed before the tool ran: a JSON-RPC `-32602`.
#[derive(Debug, PartialEq)]
pub struct InvalidParams(pub String);

use crate::forward::{self, LINKED_ENVIRONMENTS_OFF, PeerForwarder};

impl Tool {
    pub(crate) fn writes_project(&self) -> bool {
        matches!(
            self.id,
            ToolId::ProjectCreate
                | ToolId::ProjectUpdate
                | ToolId::ProjectDelete
                | ToolId::ProjectClone
        )
    }

    /// The access this call needs. Most tools have one level; `t3_pending_request` reads except
    /// when it responds, `t3_thread_configure` except when it sets a model, `t3_thread_transfer`
    /// except for `status`, and `t3_queue` except for `list` and `read`
    /// (`McpToolAccess.either`).
    fn access_for(&self, arguments: &Map<String, Value>) -> Access {
        if self.needs_live_write(arguments) {
            Access::WritesThreads
        } else {
            self.access
        }
    }

    /// The writing side of an `either` tool, which also needs a live calling thread.
    fn needs_live_write(&self, arguments: &Map<String, Value>) -> bool {
        match self.id {
            ToolId::PendingRequest => {
                arguments.get("action").and_then(Value::as_str) == Some("respond")
            }
            ToolId::ThreadConfigure => arguments.contains_key("modelSelection"),
            ToolId::ThreadTransfer => matches!(
                arguments.get("action").and_then(Value::as_str),
                Some("fork" | "merge_back")
            ),
            ToolId::Queue => arguments
                .get("action")
                .and_then(|action| QueueAction::deserialize(action).ok())
                .is_none_or(QueueAction::writes),
            _ => false,
        }
    }

    /// Arguments where `null` is a value. Listing any makes `null` mean "absent" for the tool's
    /// other optional arguments, as T3 decodes them.
    fn nullable_arguments(&self) -> &'static [&'static str] {
        match self.id {
            ToolId::Queue => &["beforeRunId"],
            _ => &[],
        }
    }

    /// Validates `arguments` and runs the tool.
    ///
    /// The outer `Err` is a malformed call (JSON-RPC `-32602`); the inner result is the tool's
    /// own, a success or a declared failure.
    pub async fn call(
        &self,
        api: &dyn T3Api,
        forwarder: Option<&dyn PeerForwarder>,
        html: Option<&HtmlRender>,
        caller: &CallerContext,
        arguments: Value,
    ) -> Result<ToolResult, InvalidParams> {
        let invalid = |reason: String| {
            InvalidParams(format!(
                "Invalid parameters for tool '{}': {reason}",
                self.name
            ))
        };
        let mut arguments = match arguments {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => return Err(InvalidParams("Invalid method parameters".into())),
        };
        // `target` may arrive as JSON text (some clients stringify objects).
        if self.id == ToolId::DelegateTask
            && let Some(Value::String(text)) = arguments.get("target")
        {
            let parsed = serde_json::from_str(text)
                .map_err(|e| invalid(format!("\"target\" is not valid JSON: {e}")))?;
            arguments.insert("target".into(), parsed);
        }
        if self.id == ToolId::CreateThreads
            && let Some(Value::Array(threads)) = arguments.get_mut("threads")
        {
            for thread in threads {
                if let Some(Value::String(text)) = thread.get("target") {
                    let parsed = serde_json::from_str(text)
                        .map_err(|e| invalid(format!("\"target\" is not valid JSON: {e}")))?;
                    thread["target"] = parsed;
                }
            }
        }
        // Kiln-only (LINK2): accepted but not advertised. A Kiln sends it to a linked Kiln that
        // advertises `kilnRemoteWorktreeTasks`; T3's own validation refuses it as unknown.
        let kiln_isolation = match self.id {
            ToolId::ThreadLaunch => match arguments.remove(forward::KILN_ISOLATION_FIELD) {
                None => None,
                Some(Value::String(isolation)) if isolation == "worktree" => {
                    Some(Value::String(isolation))
                }
                Some(_) => return Err(invalid("\"kilnIsolation\" must be \"worktree\".".into())),
            },
            _ => None,
        };
        let unknown: Vec<String> = arguments
            .keys()
            .filter(|k| !self.accepted_arguments.contains(k))
            .map(|k| format!("\"{k}\""))
            .collect();
        if !unknown.is_empty() {
            return Err(invalid(format!(
                "Unknown argument{} {}. Accepted arguments: {}.",
                if unknown.len() == 1 { "" } else { "s" },
                unknown.join(", "),
                self.accepted_arguments.join(", ")
            )));
        }
        let nullable = self.nullable_arguments();
        if !nullable.is_empty() {
            arguments.retain(|name, value| !value.is_null() || nullable.contains(&name.as_str()));
        }
        let writes_project = self.writes_project();
        let schema = &self.definition["inputSchema"];
        let arguments_value = if writes_project {
            crate::project_args::validation_input(self.name, schema, &mut arguments)
                .map_err(invalid)?
        } else if self.id == ToolId::ThreadConfigure {
            crate::configure_args::validation_input(&mut arguments).map_err(invalid)?
        } else if self.id == ToolId::ThreadTransfer {
            crate::transfer_args::validation_input(&mut arguments).map_err(invalid)?
        } else {
            // The advertised schema does not say which arguments take `null`.
            let mut checked = arguments.clone();
            checked.retain(|name, value| !(value.is_null() && nullable.contains(&name.as_str())));
            Value::Object(checked)
        };
        if let Some(reason) =
            schema_errors::describe(&self.validator, schema, &arguments_value, nullable)
        {
            return Err(invalid(reason));
        }
        if writes_project {
            crate::project_args::decode(&mut arguments).map_err(invalid)?;
        }
        if let Some(isolation) = kiln_isolation {
            arguments.insert(forward::KILN_ISOLATION_FIELD.into(), isolation);
        }
        // `environmentId` is routing. The handler never sees it, so it cannot leak into what
        // it writes. Another environment is a linked one: the call is checked here, then runs
        // there. (`t3_environment_link` and `_unlink` name a machine for their own reasons.)
        let routes = !matches!(self.id, ToolId::EnvironmentLink | ToolId::EnvironmentUnlink);
        if routes
            && let Some(target) = arguments.remove("environmentId")
            && target.as_str() != Some(caller.environment_id.as_str())
        {
            let target = target.as_str().unwrap_or_default().to_owned();
            if !forwarder.is_some_and(|f| f.enabled()) {
                return Ok(Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF)));
            }
            if writes_project && let Err(denied) = check_project_caller(api, caller).await {
                return Ok(Err(denied));
            }
            let access = if writes_project {
                Access::ForwardsProjectWrite
            } else {
                self.access_for(&arguments)
            };
            if self.needs_live_write(&arguments) {
                if let Err(denied) = check_live_write(api, caller, access, self.capability).await {
                    return Ok(Err(denied));
                }
            } else if self.id != ToolId::PendingRequest
                && let Err(denied) = access::check(caller, access, self.capability)
            {
                return Ok(Err(denied));
            }
            if self.id == ToolId::ThreadLaunch {
                let requested: ThreadLaunchModes =
                    serde_json::from_value(Value::Object(arguments.clone()))
                        .map_err(|e| invalid(e.to_string()))?;
                if let Err(denied) = access::resolve_modes(
                    caller.limits,
                    requested.runtime_mode,
                    requested.interaction_mode,
                ) {
                    return Ok(Err(denied));
                }
            }
            let send = (self.id == ToolId::ThreadSend).then(|| ForwardedSend {
                message: arguments
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                client_request_id: arguments
                    .get("clientRequestId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
            let result =
                forward::forward(api, forwarder, caller, self.name, &target, arguments).await;
            return Ok(match (result, send) {
                (Ok(sent), Some(send)) => api.thread_sent_there(caller, &target, send, sent).await,
                (result, _) => result,
            });
        }
        if writes_project && let Err(denied) = check_project_caller(api, caller).await {
            return Ok(Err(denied));
        }
        let access = self.access_for(&arguments);
        if self.needs_live_write(&arguments) {
            if let Err(denied) = check_live_write(api, caller, access, self.capability).await {
                return Ok(Err(denied));
            }
        } else if let Err(denied) = access::check(caller, access, self.capability) {
            return Ok(Err(denied));
        }
        self.dispatch(api, forwarder, html, caller, Value::Object(arguments))
            .await
            .map_err(invalid)
    }

    async fn dispatch(
        &self,
        api: &dyn T3Api,
        forwarder: Option<&dyn PeerForwarder>,
        html: Option<&HtmlRender>,
        caller: &CallerContext,
        arguments: Value,
    ) -> Result<ToolResult, String> {
        fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, String> {
            serde_json::from_value(arguments).map_err(|e| e.to_string())
        }
        fn clamp(limit: Option<u64>, max: u64) -> Option<u64> {
            limit.map(|l| l.min(max))
        }
        Ok(match self.id {
            ToolId::OrchestratorCapabilities => {
                api.orchestrator_capabilities(caller, parse(arguments)?)
                    .await
            }
            ToolId::EnvironmentRead => api.environment_read(caller).await,
            ToolId::EnvironmentLinks => match forwarder.filter(|f| f.enabled()) {
                Some(forwarder) => forwarder.links(caller).await,
                None => Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF)),
            },
            ToolId::EnvironmentUnlink => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Unlink {
                    environment_id: String,
                }
                let input: Unlink = parse(arguments)?;
                match forwarder.filter(|f| f.enabled()) {
                    Some(forwarder) => forwarder.unlink(&input.environment_id).await,
                    None => Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF)),
                }
            }
            ToolId::EnvironmentLink => {
                // Linking changes the environment: the caller must be full access and unfenced.
                if let Err(denied) = access::check(caller, Access::WritesEnvironment, None) {
                    return Ok(Err(denied));
                }
                let input: EnvironmentLinkInput = parse(arguments)?;
                if forwarder.is_some_and(|f| !f.enabled()) {
                    return Ok(Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF)));
                }
                if input.url.is_some() && input.environment_id.is_some() {
                    return Ok(Err(McpFailure::invalid_request(
                        "Pass either environmentId or url, not both. Pass neither to let the user pick the machine.",
                    )));
                }
                // A machine that is already linked needs no card. With a clientRequestId the
                // implementation answers, so it can also close that request's card.
                let linked = match (&input.environment_id, forwarder) {
                    (Some(id), Some(forwarder)) if input.client_request_id.is_none() => {
                        forwarder.link_info(id).await
                    }
                    _ => None,
                };
                match linked {
                    Some(link) if !link.expired => Ok(json!({
                        "status": "linked",
                        "environmentId": link.environment_id,
                        "label": link.label,
                        "access": link.access,
                    })),
                    _ => api.environment_link(caller, input).await,
                }
            }
            ToolId::ProjectList => {
                let mut input: ProjectListInput = parse(arguments)?;
                input.limit = clamp(input.limit, 100);
                api.project_list(caller, input).await
            }
            ToolId::ProjectRead => api.project_read(caller, parse(arguments)?).await,
            ToolId::ProjectCreate | ToolId::ProjectUpdate | ToolId::ProjectDelete => {
                let mut mutation = arguments;
                mutation["type"] = json!(match self.id {
                    ToolId::ProjectCreate => "project.create",
                    ToolId::ProjectUpdate => "project.update",
                    _ => "project.delete",
                });
                api.project_mutate(caller, mutation).await
            }
            ToolId::ProjectClone => api.project_clone(caller, parse(arguments)?).await,
            ToolId::ThreadList => {
                let mut input: ThreadListInput = parse(arguments)?;
                input.limit = clamp(input.limit, 100);
                api.thread_list(caller, input).await
            }
            ToolId::ThreadRead => {
                let mut input: ThreadReadInput = parse(arguments)?;
                input.limit = clamp(input.limit, 100);
                input.run_limit = clamp(input.run_limit, 50);
                input.max_chars_per_item = clamp(input.max_chars_per_item, 20_000);
                api.thread_read(caller, input).await
            }
            ToolId::ThreadSearch => api.thread_search(caller, parse(arguments)?).await,
            ToolId::ThreadConfigure => api.thread_configure(caller, parse(arguments)?).await,
            ToolId::ThreadTransfer => api.thread_transfer(caller, parse(arguments)?).await,
            ToolId::ThreadLaunch => {
                let input: ThreadLaunchInput = parse(arguments)?;
                let modes = match access::resolve_modes(
                    caller.limits,
                    input.runtime_mode,
                    input.interaction_mode,
                ) {
                    Ok(modes) => modes,
                    Err(denied) => return Ok(Err(denied)),
                };
                api.thread_launch(caller, input, modes).await
            }
            ToolId::ThreadSend => api.thread_send(caller, parse(arguments)?).await,
            ToolId::DelegateTask => {
                return delegate::delegate_task(api, forwarder, caller, parse(arguments)?).await;
            }
            ToolId::TaskStatus => api.task_status(caller, parse(arguments)?).await,
            ToolId::TaskCancel => api.task_cancel(caller, parse(arguments)?).await,
            ToolId::BackgroundWait => {
                let mut input: BackgroundWaitInput = parse(arguments)?;
                for id in &mut input.task_ids {
                    *id = id.trim().to_owned();
                }
                if input.task_ids.iter().any(String::is_empty) {
                    return Err("\"taskIds\" must not hold empty ids".into());
                }
                api.background_wait(caller, input).await
            }
            ToolId::RequestSecret => api.request_secret(caller, parse(arguments)?).await,
            ToolId::SendToUser => {
                let input: SendToUserInput = parse(arguments)?;
                // The transcript shows the call's input; nothing else is needed.
                Ok(json!({
                    "sentMessage": input.message,
                    "message": "Shown to the user. Don't repeat it.",
                }))
            }
            ToolId::HtmlPreview => {
                let input: HtmlPreviewInput = parse(arguments)?;
                html_tools::preview(html, caller, input).await
            }
            ToolId::HtmlRender => {
                let input: HtmlRenderInput = parse(arguments)?;
                html_tools::render(html, caller, input).await
            }
            ToolId::CreateThreads => {
                let wire: CreateThreadsWire = parse(arguments)?;
                let mut specs = Vec::with_capacity(wire.threads.len());
                for spec in wire.threads {
                    if spec
                        .prompt
                        .as_ref()
                        .is_some_and(|p| p.chars().count() > MAX_PROMPT_CHARS)
                    {
                        return Err(format!(
                            "\"prompt\" must be at most {MAX_PROMPT_CHARS} characters"
                        ));
                    }
                    let modes = match delegate::resolve_modes(
                        caller,
                        spec.runtime_mode.as_deref(),
                        spec.interaction_mode.as_deref(),
                    )? {
                        Ok(modes) => modes,
                        Err(denied) => return Ok(Err(denied)),
                    };
                    if let Err(refused) =
                        delegate::refuse_remote_target(caller, spec.target.as_ref())
                    {
                        return Ok(Err(refused));
                    }
                    specs.push(ThreadSpec {
                        prompt: spec.prompt,
                        title: spec.title,
                        target: spec.target,
                        modes,
                    });
                }
                api.create_threads(
                    caller,
                    CreateThreadsInput {
                        threads: specs,
                        client_request_id: wire.client_request_id,
                    },
                )
                .await
            }
            ToolId::WorktreeHandoff => api.worktree_handoff(caller, parse(arguments)?).await,
            ToolId::ThreadOrganize => {
                let input: ThreadOrganizeInput = parse(arguments)?;
                if input.action == OrganizeAction::Snooze && input.snoozed_until.is_none() {
                    return Ok(Err(McpFailure::invalid_request(
                        "snooze requires snoozedUntil.",
                    )));
                }
                api.thread_organize(caller, input).await
            }
            ToolId::Queue => {
                let wire: QueueWire = parse(arguments)?;
                match QueueInput::try_from(wire) {
                    Ok(input) => api.queue(caller, input).await,
                    Err(failure) => Err(failure),
                }
            }
            ToolId::PendingRequest => {
                let wire: PendingRequestWire = parse(arguments)?;
                let input = match wire.action {
                    PendingRequestAction::List => PendingRequestInput::List {
                        thread_id: wire.thread_id,
                    },
                    PendingRequestAction::Read => PendingRequestInput::Read {
                        thread_id: wire.thread_id,
                        request_id: match wire
                            .request_id
                            .ok_or_else(|| McpFailure::needs("requestId"))
                        {
                            Ok(id) => id,
                            Err(failure) => return Ok(Err(failure)),
                        },
                    },
                    PendingRequestAction::Respond => {
                        let request_id = match wire
                            .request_id
                            .ok_or_else(|| McpFailure::needs("requestId"))
                        {
                            Ok(id) => id,
                            Err(failure) => return Ok(Err(failure)),
                        };
                        let answers = match wire.answers.ok_or_else(|| McpFailure::needs("answers"))
                        {
                            Ok(answers) => answers,
                            Err(failure) => return Ok(Err(failure)),
                        };
                        PendingRequestInput::Respond {
                            thread_id: wire.thread_id,
                            request_id,
                            answers,
                        }
                    }
                };
                api.pending_request(caller, input).await
            }
            ToolId::ThreadUpdate => {
                let input: ThreadUpdateInput = parse(arguments)?;
                if (input.action == UpdateAction::Rename) != input.title.is_some() {
                    return Err(
                        "rename requires title; regenerate_title does not accept one.".into(),
                    );
                }
                api.thread_update(caller, input).await
            }
            ToolId::ThreadInterrupt => api.thread_interrupt(caller, parse(arguments)?).await,
            ToolId::ThreadWait => {
                let wire: ThreadWaitWire = parse(arguments)?;
                api.thread_wait(caller, wire.into()).await
            }
            ToolId::WorktreeStatus => api.worktree_status(caller).await,
            ToolId::WorktreeList => api.worktree_list(caller, parse(arguments)?).await,
            ToolId::LinkPullRequest
            | ToolId::LinkPullRequests
            | ToolId::UnlinkPullRequest
            | ToolId::UnlinkPullRequests
            | ToolId::ListThreadPullRequests
            | ToolId::WatchPullRequest
            | ToolId::UnwatchPullRequest => {
                let args: PullRequestArguments = parse(arguments)?;
                let thread_id = args.thread_id;
                let call = match self.id {
                    ToolId::LinkPullRequest => PullRequestCall::Link {
                        thread_id,
                        target: args.target,
                    },
                    ToolId::LinkPullRequests => PullRequestCall::LinkMany {
                        thread_id,
                        urls: args.urls.unwrap_or_default(),
                    },
                    ToolId::UnlinkPullRequest => PullRequestCall::Unlink {
                        thread_id,
                        target: args.target,
                    },
                    ToolId::UnlinkPullRequests => PullRequestCall::UnlinkByState {
                        thread_id,
                        states: args.states.unwrap_or_default(),
                    },
                    ToolId::ListThreadPullRequests => PullRequestCall::List {
                        thread_id,
                        states: args.states.unwrap_or_default(),
                        cursor: args.cursor,
                    },
                    ToolId::WatchPullRequest => PullRequestCall::Watch {
                        thread_id,
                        target: args.target,
                        until: args.until,
                    },
                    _ => PullRequestCall::Unwatch {
                        thread_id,
                        target: args.target,
                    },
                };
                api.thread_pull_requests(caller, call).await
            }
            ToolId::ListIssues
            | ToolId::ReadIssue
            | ToolId::CreateIssue
            | ToolId::CommentOnIssue
            | ToolId::SetIssueState
            | ToolId::LinkIssue
            | ToolId::UnlinkIssue
            | ToolId::ListThreadIssues => {
                let args: IssueArguments = parse(arguments)?;
                let state = args.state.clone();
                let missing = |name: &str| format!("{name} is required");
                let call = match self.id {
                    ToolId::ListIssues => IssueCall::List {
                        project_id: args.target.project_id,
                        state: match state.as_deref() {
                            None => IssueListFilter::Open,
                            Some(value) => serde_json::from_value(Value::String(value.into()))
                                .map_err(|e| e.to_string())?,
                        },
                        query: args.query,
                        limit: args.limit,
                        cursors: args.cursors,
                    },
                    ToolId::ReadIssue => IssueCall::Read {
                        target: args.target,
                    },
                    ToolId::CreateIssue => IssueCall::Create {
                        project_id: args.target.project_id,
                        scope: args.scope,
                        title: args.title.ok_or_else(|| missing("title"))?,
                        body: args.body,
                        labels: args.labels.unwrap_or_default(),
                        assignees: args.assignees.unwrap_or_default(),
                    },
                    ToolId::CommentOnIssue => IssueCall::Comment {
                        target: args.target,
                        body: args.body.ok_or_else(|| missing("body"))?,
                    },
                    ToolId::SetIssueState => IssueCall::SetState {
                        target: args.target,
                        state: state.ok_or_else(|| missing("state"))?,
                    },
                    ToolId::LinkIssue => IssueCall::Link {
                        thread_id: args.thread_id,
                        target: args.target,
                    },
                    ToolId::UnlinkIssue => IssueCall::Unlink {
                        thread_id: args.thread_id,
                        target: args.target,
                    },
                    _ => IssueCall::ListThread {
                        thread_id: args.thread_id,
                    },
                };
                api.issues(caller, call).await
            }
        })
    }
}

/// The modes a forwarded `t3_thread_launch` asks for, checked against the caller before it goes.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadLaunchModes {
    runtime_mode: Option<kiln_protocol::orchestration::RuntimeMode>,
    interaction_mode: Option<kiln_protocol::orchestration::InteractionMode>,
}

/// A tool's result as the `tools/call` response body.
///
/// A success carries the encoded result as `structuredContent` and as JSON text; a declared
/// failure is `isError: true` with the failure as JSON text (`Effect` `registerToolkit`).
pub fn tool_result(result: ToolResult) -> Value {
    match result {
        Ok(value) => json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value,
            "isError": false,
        }),
        Err(failure) => json!({
            "content": [{"type": "text", "text": failure.to_json().to_string()}],
            "isError": true,
        }),
    }
}

/// What the writing side of an `either` tool checks before its handler: the access level, then
/// that the calling thread still owns a live run.
async fn check_live_write(
    api: &dyn T3Api,
    caller: &CallerContext,
    access: Access,
    capability: Option<Capability>,
) -> Result<(), McpFailure> {
    access::check(caller, access, capability)?;
    api.assert_live_caller(caller).await
}

async fn check_project_caller(api: &dyn T3Api, caller: &CallerContext) -> Result<(), McpFailure> {
    access::refuse_read_only_client(caller)?;
    access::check(caller, Access::Reads, Some(Capability::Orchestration))?;
    api.assert_live_caller(caller).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_definition_has_a_table_entry_and_compiles() {
        let registry = Registry::builtin();
        let names: Vec<_> = registry.tools.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                "orchestrator_capabilities",
                "delegate_task",
                "task_status",
                "task_cancel",
                "t3_background_wait",
                "request_secret",
                "create_threads",
                "t3_thread_list",
                "t3_thread_read",
                "t3_thread_update",
                "t3_thread_send",
                "t3_thread_wait",
                "t3_thread_interrupt",
                "t3_environment_links",
                "t3_environment_link",
                "t3_environment_unlink",
                "t3_thread_search",
                "t3_thread_configure",
                "t3_thread_transfer",
                "t3_thread_organize",
                "t3_pending_request",
                "t3_queue",
                "t3_thread_launch",
                "t3_project_list",
                "t3_project_read",
                "t3_project_create",
                "t3_project_update",
                "t3_project_delete",
                "t3_project_clone",
                "t3_environment_read",
                "t3_worktree_handoff",
                "t3_worktree_status",
                "t3_worktree_list",
                "link_pull_request",
                "link_pull_requests",
                "unlink_pull_request",
                "unlink_pull_requests",
                "list_thread_pull_requests",
                "watch_pull_request",
                "unwatch_pull_request",
                "list_issues",
                "read_issue",
                "create_issue",
                "comment_on_issue",
                "set_issue_state",
                "link_issue",
                "unlink_issue",
                "list_thread_issues",
                "send_to_user",
                "html_render",
                "html_preview",
            ]
        );
        for tool in &registry.tools {
            assert_eq!(
                tool.definition["inputSchema"]["type"], "object",
                "{}",
                tool.name
            );
        }
    }
}
