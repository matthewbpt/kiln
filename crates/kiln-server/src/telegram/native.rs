//! What approving a request would allow, said from the input the provider's approval callback
//! carried. Approval is offered only when all of it that bears on what runs is shown, so a field
//! this module does not know means there is nothing to say.

use kiln_protocol::orchestration::ProviderRequestKind;
use kiln_providers::events::PrivateDetails;
use serde_json::{Map, Value};

use super::content::Block;

/// What is being approved is shown whole or not offered for approval; more than this, a few
/// messages' worth, is not something to read on a phone.
const SHOWN_LIMIT: usize = 16_000;

/// Everything an approval would allow, or `None` if that cannot be said for certain.
pub(super) fn shown_whole(
    details: &PrivateDetails,
    kind: ProviderRequestKind,
) -> Option<Vec<Block>> {
    let shown = match details {
        PrivateDetails::ClaudeTool { tool, input } => claude(tool, input.as_object()?, kind)?,
        PrivateDetails::CodexApproval { method, params } => {
            // A file change's callback carries no diff, and a permission request or an
            // elicitation grants more than it says.
            if *method != "item/commandExecution/requestApproval" {
                return None;
            }
            codex_command(params.as_object()?)?
        }
        PrivateDetails::AcpPermission { tool_call } => acp(tool_call.as_object()?, kind)?,
        PrivateDetails::CodexQuestions { .. } => return None,
    };
    let length: usize = shown
        .iter()
        .map(|block| match block {
            Block::Text(text) | Block::Code { text, .. } => text.encode_utf16().count(),
        })
        .sum();
    (length <= SHOWN_LIMIT).then_some(shown)
}

fn text(text: impl Into<String>) -> Block {
    Block::Text(text.into())
}

fn only(fields: &Map<String, Value>, known: &[&str]) -> Option<()> {
    fields
        .keys()
        .all(|key| known.contains(&key.as_str()))
        .then_some(())
}

fn string<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fields.get(key)?.as_str()
}

/// An optional flag; anything but a boolean is not understood.
fn flag(fields: &Map<String, Value>, key: &str) -> Option<bool> {
    match fields.get(key) {
        None | Some(Value::Null) => Some(false),
        Some(value) => value.as_bool(),
    }
}

fn json(value: &impl serde::Serialize) -> Option<Block> {
    Some(Block::code(serde_json::to_string_pretty(value).ok()?))
}

fn claude(tool: &str, input: &Map<String, Value>, kind: ProviderRequestKind) -> Option<Vec<Block>> {
    match tool {
        "Bash" => {
            only(
                input,
                &[
                    "command",
                    // The model's own label for the command; it changes nothing.
                    "description",
                    "timeout",
                    "run_in_background",
                    "dangerouslyDisableSandbox",
                ],
            )?;
            let command = string(input, "command").filter(|c| !c.trim().is_empty())?;
            let mut shown = vec![text("Run this command:"), Block::code(command)];
            if flag(input, "run_in_background")? {
                shown.push(text("Runs in the background."));
            }
            if flag(input, "dangerouslyDisableSandbox")? {
                shown.push(text("Runs outside the sandbox."));
            }
            if let Some(timeout) = input.get("timeout").filter(|t| !t.is_null()) {
                shown.push(text(format!("Time limit: {} ms", timeout.as_u64()?)));
            }
            Some(shown)
        }
        "Edit" => {
            only(
                input,
                &["file_path", "old_string", "new_string", "replace_all"],
            )?;
            let mut shown = vec![
                text("Change this file:"),
                Block::code(string(input, "file_path")?),
                text("Replace:"),
                Block::code(string(input, "old_string")?),
                text("With:"),
                Block::code(string(input, "new_string")?),
            ];
            if flag(input, "replace_all")? {
                shown.push(text("Replaces every occurrence."));
            }
            Some(shown)
        }
        "Write" => {
            only(input, &["file_path", "content"])?;
            Some(vec![
                text("Write this file:"),
                Block::code(string(input, "file_path")?),
                text("With:"),
                Block::code(string(input, "content")?),
            ])
        }
        // Any other tool is shown as its whole input. Other ways of changing files are left
        // to Kiln, which can show a diff.
        _ if kind != ProviderRequestKind::FileChange && !input.is_empty() => Some(vec![
            text("Use this tool:"),
            Block::code(tool),
            json(input)?,
        ]),
        _ => None,
    }
}

fn codex_command(params: &Map<String, Value>) -> Option<Vec<Block>> {
    only(
        params,
        &[
            // Which request this is.
            "threadId",
            "turnId",
            "itemId",
            "approvalId",
            "startedAtMs",
            "kind",
            // What runs, and what it may reach.
            "command",
            "cwd",
            "environmentId",
            "networkApprovalContext",
            "additionalPermissions",
            // Shown from the request itself.
            "reason",
            // A reading of the command, and what other decisions than a plain accept would do.
            "commandActions",
            "availableDecisions",
            "proposedExecpolicyAmendment",
            "proposedNetworkPolicyAmendments",
        ],
    )?;
    // `writeStdin` approves input to a running program, not a command.
    if !matches!(
        params.get("kind").unwrap_or(&Value::Null).as_str(),
        None | Some("command")
    ) {
        return None;
    }
    let command = string(params, "command").filter(|c| !c.trim().is_empty())?;
    let mut shown = vec![text("Run this command:"), Block::code(command)];
    if let Some(cwd) = string(params, "cwd") {
        shown.extend([text("In:"), Block::code(cwd)]);
    }
    let set = |key: &str| params.get(key).filter(|value| !value.is_null());
    if let Some(environment) = set("environmentId").filter(|id| *id != "local") {
        shown.extend([text("Environment:"), json(environment)?]);
    }
    if let Some(network) = set("networkApprovalContext") {
        shown.extend([text("Network access:"), json(network)?]);
    }
    if let Some(permissions) = set("additionalPermissions") {
        shown.extend([text("Also grants:"), json(permissions)?]);
    }
    Some(shown)
}

fn acp(tool_call: &Map<String, Value>, kind: ProviderRequestKind) -> Option<Vec<Block>> {
    only(
        tool_call,
        &[
            "toolCallId",
            "sessionUpdate",
            "status",
            "kind",
            "locations",
            "title",
            "name",
            "rawInput",
            "args",
            "content",
        ],
    )?;
    let empty = |value: &Value| match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    // Content can say what will be written in forms that are not rendered here.
    let content = tool_call.get("content").is_none_or(empty);
    let input: Vec<&Value> = ["rawInput", "args"]
        .iter()
        .filter_map(|key| tool_call.get(*key))
        .filter(|value| !empty(value))
        .collect();
    if !content || input.is_empty() || kind == ProviderRequestKind::FileChange {
        return None;
    }
    let mut shown = vec![text("Use this tool:")];
    for key in ["name", "title"] {
        if let Some(named) = string(tool_call, key) {
            shown.push(Block::code(named));
        }
    }
    for value in input {
        shown.push(json(value)?);
    }
    Some(shown)
}
