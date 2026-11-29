//! The tool registry: upstream's definitions, access levels, validation and dispatch.
//!
//! `definitions.json` holds each tool exactly as `t3 serve` advertises it in `tools/list`
//! (name, title, description, `inputSchema`, `outputSchema`, annotations), captured from a real
//! server, so agents see the same descriptions and schemas. Handlers live behind [`T3Api`].

use std::sync::OnceLock;

use jsonschema::Validator;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::access::{self, Access, Visibility};
use crate::api::{T3Api, ToolResult};
use crate::caller::{CallerContext, Capability, Modes};
use crate::delegate;
use crate::error::McpFailure;
use crate::input::*;

const DEFINITIONS: &str = include_str!("definitions.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolId {
    OrchestratorCapabilities,
    DelegateTask,
    TaskStatus,
    TaskCancel,
    CreateThreads,
    ThreadUpdate,
    ThreadOrganize,
    WorktreeHandoff,
    ThreadList,
    ThreadRead,
    ThreadSend,
    ThreadWait,
    ThreadSearch,
    ThreadLaunch,
    ProjectList,
    ProjectRead,
    EnvironmentRead,
    WorktreeStatus,
    WorktreeList,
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
        "t3_thread_search",
        ToolId::ThreadSearch,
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
        Visibility::ThreadsOnly,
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

pub(crate) const LINKED_ENVIRONMENTS_OFF: &str = "Linked environments is off on this machine, so no tool can act on another machine. Leave out environmentId to work here; the user can turn it on in Settings → Labs.";

impl Tool {
    /// Validates `arguments` and runs the tool.
    ///
    /// The outer `Err` is a malformed call (JSON-RPC `-32602`); the inner result is the tool's
    /// own, a success or a declared failure.
    pub async fn call(
        &self,
        api: &dyn T3Api,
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
        let arguments_value = Value::Object(arguments.clone());
        if let Some(error) = self.validator.iter_errors(&arguments_value).next() {
            let path = error.instance_path().to_string();
            let location = path
                .trim_start_matches('/')
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join("][");
            return Err(invalid(if location.is_empty() {
                error.to_string()
            } else {
                format!("{error}\n  at [{location}]")
            }));
        }
        // `environmentId` is routing. The handler never sees it, so it cannot leak into what
        // it writes. Another environment needs peer links, which this server does not serve.
        if let Some(target) = arguments.remove("environmentId")
            && target.as_str() != Some(caller.environment_id.as_str())
        {
            return Ok(Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF)));
        }
        if let Err(denied) = access::check(caller, self.access, self.capability) {
            return Ok(Err(denied));
        }
        self.dispatch(api, caller, Value::Object(arguments))
            .await
            .map_err(invalid)
    }

    async fn dispatch(
        &self,
        api: &dyn T3Api,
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
            ToolId::ProjectList => {
                let mut input: ProjectListInput = parse(arguments)?;
                input.limit = clamp(input.limit, 100);
                api.project_list(caller, input).await
            }
            ToolId::ProjectRead => api.project_read(caller, parse(arguments)?).await,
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
            ToolId::ThreadLaunch => {
                let input: ThreadLaunchInput = parse(arguments)?;
                let modes = match (
                    access::resolve_runtime_mode(caller.limits.runtime_mode, input.runtime_mode),
                    access::resolve_interaction_mode(
                        caller.limits.interaction_mode,
                        input.interaction_mode,
                    ),
                ) {
                    (Ok(runtime_mode), Ok(interaction_mode)) => Modes {
                        runtime_mode,
                        interaction_mode,
                    },
                    (Err(denied), _) | (_, Err(denied)) => return Ok(Err(denied)),
                };
                api.thread_launch(caller, input, modes).await
            }
            ToolId::ThreadSend => api.thread_send(caller, parse(arguments)?).await,
            ToolId::DelegateTask => {
                return delegate::delegate_task(api, caller, parse(arguments)?).await;
            }
            ToolId::TaskStatus => api.task_status(caller, parse(arguments)?).await,
            ToolId::TaskCancel => api.task_cancel(caller, parse(arguments)?).await,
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
                        "`snooze` needs `snoozedUntil`.",
                    )));
                }
                api.thread_organize(caller, input).await
            }
            ToolId::ThreadUpdate => {
                let input: ThreadUpdateInput = parse(arguments)?;
                if input.action == UpdateAction::Rename
                    && input.title.as_deref().is_none_or(|t| t.trim().is_empty())
                {
                    return Ok(Err(McpFailure::invalid_request("`rename` needs `title`.")));
                }
                api.thread_update(caller, input).await
            }
            ToolId::ThreadWait => {
                let wire: ThreadWaitWire = parse(arguments)?;
                api.thread_wait(caller, wire.into()).await
            }
            ToolId::WorktreeStatus => api.worktree_status(caller).await,
            ToolId::WorktreeList => api.worktree_list(caller, parse(arguments)?).await,
        })
    }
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
                "create_threads",
                "t3_thread_list",
                "t3_thread_read",
                "t3_thread_update",
                "t3_thread_send",
                "t3_thread_wait",
                "t3_thread_search",
                "t3_thread_organize",
                "t3_thread_launch",
                "t3_project_list",
                "t3_project_read",
                "t3_environment_read",
                "t3_worktree_handoff",
                "t3_worktree_status",
                "t3_worktree_list",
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
