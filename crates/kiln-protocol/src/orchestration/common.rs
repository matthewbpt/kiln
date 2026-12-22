//! Enums and small records shared across the orchestration model (`orchestrationV2.ts`,
//! `providerPolicy.ts`, `modelSelection.ts`, `chatAttachment.ts`).

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::ids::{
    ChatAttachmentId, EnvironmentId, ProviderDriverKind, ProviderInstanceId, ThreadId,
};

/// Who created a thread, message or subagent (`createdBy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    User,
    Agent,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CreationSource {
    Web,
    Mobile,
    Mcp,
    Provider,
    Server,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadHistoryOrigin {
    Native,
    V1Import,
}

/// Ranked from least to most agent autonomy; `FullAccess` is the default.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    #[default]
    FullAccess,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InteractionMode {
    #[default]
    Default,
    Plan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderRequestKind {
    Command,
    FileRead,
    FileChange,
    McpElicitation,
    Permission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptAlways,
    Decline,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeRefStrength {
    Strong,
    Weak,
    None,
}

/// A reference to a provider-native object (thread, turn, item or request).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRef {
    pub driver: ProviderDriverKind,
    pub native_id: Option<String>,
    pub strength: NativeRefStrength,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<u64>,
}

/// The model a thread or run uses on a provider instance.
///
/// Decoding accepts the legacy `provider` key in place of `instanceId`, trims the text, drops a
/// `null` `options` and turns the legacy object map of options into the array of option
/// selections, as `ModelSelection` in `modelSelection.ts` and `model.ts` do.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub instance_id: ProviderInstanceId,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
}

impl<'de> Deserialize<'de> for ModelSelection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Source {
            provider: Option<Value>,
            instance_id: Option<ProviderInstanceId>,
            model: String,
            options: Option<Value>,
        }
        let source = Source::deserialize(deserializer)?;
        let instance_id = source
            .instance_id
            .or_else(|| match source.provider {
                Some(Value::String(provider)) => Some(provider.into()),
                _ => None,
            })
            .ok_or_else(|| serde::de::Error::missing_field("instanceId"))?;
        Ok(Self {
            instance_id: instance_id.as_str().trim().into(),
            model: source.model.trim().to_owned(),
            options: source
                .options
                .filter(|options| !options.is_null())
                .map(canonical_options),
        })
    }
}

/// The array form of model options with its text trimmed. An object map keeps only its strings
/// and booleans (`coerceLegacyOptionsObjectToArray`).
fn canonical_options(options: Value) -> Value {
    let trim = |value: &mut Value| {
        if let Value::String(text) = value {
            *text = text.trim().to_owned();
        }
    };
    match options {
        Value::Object(map) => map
            .into_iter()
            .filter_map(|(id, mut value)| {
                trim(&mut value);
                let kept = value.is_boolean() || value.as_str().is_some_and(|v| !v.is_empty());
                let id = id.trim();
                (kept && !id.is_empty()).then(|| serde_json::json!({"id": id, "value": value}))
            })
            .collect(),
        Value::Array(mut selections) => {
            for selection in selections.iter_mut().filter_map(Value::as_object_mut) {
                for key in ["id", "value"] {
                    if let Some(value) = selection.get_mut(key) {
                        trim(value);
                    }
                }
            }
            Value::Array(selections)
        }
        other => other,
    }
}

/// `ChatAttachment`: an image, a file, or a type this build does not know. All three share these
/// fields; `source` only appears on images (`SnapShotSource`) and files (pasted text).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAttachment {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: ChatAttachmentId,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
}

/// A thread in a linked environment: the parent that delegated a thread here
/// (`delegatedFrom`) or the agent that sent a message here (`linkedSender`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedThread {
    pub environment_id: EnvironmentId,
    pub thread_id: ThreadId,
    pub title: String,
}

/// The linked environment's MCP client session whose agent created this work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkOrigin {
    pub session_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
}

/// The workflow run a thread is an agent step of.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowOrigin {
    pub environment_id: EnvironmentId,
    pub run_id: String,
    pub workflow: String,
    pub step: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureClass {
    UsageLimit,
    ProviderError,
    TransportError,
    PermissionError,
    ValidationError,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderFailure {
    pub class: ProviderFailureClass,
    pub message: String,
    pub code: Option<String>,
    pub retryable: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_util::double_option"
    )]
    pub reset_at: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRetry {
    pub attempt: u64,
    pub max_attempts: Option<u64>,
    pub retry_delay_ms: Option<u64>,
}

/// Where a launched thread or deferred run gets its workspace
/// (`OrchestrationV2ThreadLaunchWorkspaceStrategy`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WorkspaceStrategy {
    Root {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    ExistingWorktree {
        worktree_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    Worktree {
        base_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_from_origin: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repositories: Option<Vec<WorkspaceRepository>>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRepository {
    pub path: String,
}

/// `{threadId, planId}`: the proposed plan a message implements.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePlanRef {
    pub thread_id: ThreadId,
    pub plan_id: crate::ids::PlanId,
}

/// `delegatedCompletion` on a message or command: the parent run and task cohort it reports on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegatedCompletionRef {
    pub parent_run_id: crate::ids::RunId,
    pub generation: u64,
    pub task_ids: Vec<crate::ids::NodeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IdleCompaction {
    BeforeCacheExpires,
    OnReturn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionWake {
    Always,
    SettledOnly,
}

#[cfg(test)]
mod model_selection_tests {
    use super::ModelSelection;
    use serde_json::{Value, json};

    fn decoded(selection: Value) -> Value {
        serde_json::to_value(serde_json::from_value::<ModelSelection>(selection).unwrap()).unwrap()
    }

    #[test]
    fn a_legacy_options_object_becomes_the_array_form() {
        assert_eq!(
            decoded(json!({"instanceId": "codex", "model": "m",
                           "options": {"reasoningEffort": "high"}}))["options"],
            json!([{"id": "reasoningEffort", "value": "high"}])
        );
        assert_eq!(
            decoded(json!({"instanceId": "codex", "model": "m",
                           "options": {"a": "  x ", "b": true, "c": 3, "d": "  ", " ": "y"}}))["options"],
            json!([{"id": "a", "value": "x"}, {"id": "b", "value": true}])
        );
    }

    #[test]
    fn an_options_array_is_kept_and_a_null_is_absent() {
        let options = json!([{"id": "effort", "value": "high"}, {"id": "fast", "value": false}]);
        assert_eq!(
            decoded(json!({"instanceId": "codex", "model": "m", "options": options}))["options"],
            options
        );
        assert_eq!(
            decoded(json!({"instanceId": "codex", "model": "m",
                           "options": [{"id": " effort ", "value": " high "}]}))["options"],
            json!([{"id": "effort", "value": "high"}])
        );
        assert_eq!(
            decoded(json!({"instanceId": "codex", "model": "m", "options": null})),
            json!({"instanceId": "codex", "model": "m"})
        );
    }

    #[test]
    fn provider_names_the_instance_and_text_is_trimmed() {
        assert_eq!(
            decoded(json!({"provider": "codex", "model": "  gpt-6.2-sol ", "extra": 1})),
            json!({"instanceId": "codex", "model": "gpt-6.2-sol"})
        );
        assert_eq!(
            decoded(json!({"instanceId": " codex ", "model": "m"}))["instanceId"],
            "codex"
        );
    }
}
