//! The rows of a Claude Code session's transcript, as far as Kiln has a use for them.
//!
//! The transcript is an undocumented format, recorded here from Claude Code 2.1.358. A Terminal
//! thread reads it only to fill the gaps the hooks leave ([`super::hooks::HookReader::transcript`]),
//! a Chat thread to find turns another program added. Whatever is not understood is ignored.

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{hook_subagents::notification_shaped, text};

/// A row of the thread's own conversation; a subagent's are left out.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub uuid: String,
    pub parent: Option<String>,
    pub session_id: Option<String>,
    /// What the program that wrote it signs its rows with.
    pub entrypoint: Option<String>,
    pub written: Option<DateTime<Utc>>,
    /// Claude writes each block of one of its messages as a row; they share this.
    pub message_id: Option<String>,
    /// The model a reply came from.
    pub model: Option<String>,
    /// Claude's id for the prompt of the turn, as its hooks carry it.
    pub prompt_id: Option<String>,
    pub kind: Kind,
    /// Attribution evidence for a notification-shaped prompt.
    pub notification_prompt: Option<NotificationPrompt>,
    tool_result: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPrompt {
    pub prompt_id: String,
    pub text: String,
    pub origin: NotificationOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationOrigin {
    Human,
    Claude,
    /// Claude attached the notification to a tool result in the running turn.
    Absorbed {
        tool_result_at: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Prompt {
        /// A person typed it, as far as Claude says, and it went to Claude: its `UserPromptSubmit` hook
        /// came before the row was written. Commands that run in the CLI have no hook.
        typed: bool,
    },
    Reply,
    /// A tool's result, or the summary a compaction left.
    Context,
    /// The user stopped the turn, with Esc or Ctrl-C or by refusing a permission (`during_tool`:
    /// while a tool ran).
    Stopped {
        during_tool: bool,
    },
    /// The result a stopped tool was given.
    RefusedTool,
    /// Part of the chain, but nothing said: attachments, commands, Claude's own notes.
    Other,
}

/// The conversation's rows, in file order. A line cut short, and any other, is left out.
pub fn rows(bytes: &[u8]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let (Some(uuid), Some(kind)) = (text(&value, "uuid"), kind(&value)) else {
            continue;
        };
        let parent = if value["subtype"] == "compact_boundary" {
            // It starts a new chain. The `logicalParentUuid` it may name is often a row Claude
            // never wrote; when it did, it is the row before.
            rows.last().map(|row| row.uuid.clone())
        } else {
            text(&value, "parentUuid")
        };
        rows.push(Row {
            uuid,
            parent,
            session_id: text(&value, "sessionId"),
            entrypoint: text(&value, "entrypoint"),
            written: value["timestamp"]
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc)),
            message_id: text(&value["message"], "id"),
            model: text(&value["message"], "model"),
            prompt_id: text(&value, "promptId"),
            notification_prompt: notification_prompt(&value, kind, &rows),
            tool_result: value["type"] == "user"
                && value["message"]["content"][0]["type"] == "tool_result",
            kind,
        });
    }
    rows
}

/// `None`: not a row of the conversation.
fn kind(row: &Value) -> Option<Kind> {
    if row["isSidechain"] == true {
        return None;
    }
    let content = &row["message"]["content"];
    match row["type"].as_str()? {
        "attachment" | "system" => Some(Kind::Other),
        // The placeholder for a request that failed.
        "assistant" if row["message"]["model"] == "<synthetic>" => Some(Kind::Other),
        "assistant" => Some(Kind::Reply),
        "user" if row["isCompactSummary"] == true => Some(Kind::Context),
        "user" if row["isMeta"] == true || content.is_null() => Some(Kind::Other),
        "user" => Some(user_kind(content, row["origin"]["kind"].as_str())),
        _ => None,
    }
}

/// `origin`: who gave Claude the text, where it says.
fn user_kind(content: &Value, origin: Option<&str>) -> Kind {
    let block = &content[0];
    if block["type"] == "tool_result" {
        let refused = block["is_error"] == true
            && block["content"].as_str().is_some_and(|text| {
                text.starts_with("The user doesn't want to proceed with this tool use.")
            });
        return if refused {
            Kind::RefusedTool
        } else {
            Kind::Context
        };
    }
    let note = block["text"].as_str().map(str::trim);
    // The same words typed by the user are the content itself, or have an origin.
    if origin.is_none()
        && let Some(rest) = note.and_then(|note| note.strip_prefix("[Request interrupted by user"))
    {
        return Kind::Stopped {
            during_tool: rest.starts_with(" for tool use"),
        };
    }
    let text = content.as_str().map(str::trim).or(note).unwrap_or("");
    if text.starts_with("<command-name>") || text.starts_with("<local-command-") {
        return Kind::Other;
    }
    Kind::Prompt {
        // Claude does not always say who typed it. `!ls` is a `<bash-input>`, and what Claude
        // tells itself is in tags too.
        typed: matches!(origin, None | Some("human")) && !text.starts_with('<'),
    }
}

fn notification_prompt(row: &Value, kind: Kind, prior: &[Row]) -> Option<NotificationPrompt> {
    let (content, prompt_id, origin) =
        if matches!(kind, Kind::Prompt { .. }) && row["message"]["role"] == "user" {
            (
                &row["message"]["content"],
                text(row, "promptId")?,
                match row["origin"]["kind"].as_str() {
                    Some("task-notification") => NotificationOrigin::Claude,
                    None | Some("human") => NotificationOrigin::Human,
                    _ => return None,
                },
            )
        } else {
            let attachment = &row["attachment"];
            if row["type"] != "attachment"
                || attachment["type"] != "queued_command"
                || attachment["commandMode"] != "task-notification"
                || attachment["origin"]["kind"] != "task-notification"
            {
                return None;
            }
            // The attachment has the queue entry's timestamp and no promptId. Its parent
            // chain leads back to the prompt of the tool result that absorbed it.
            let mut parent = row["parentUuid"].as_str()?;
            let mut tool_result = None;
            for previous in prior.iter().rev() {
                if previous.uuid == parent {
                    if previous.prompt_id.is_some() {
                        if previous.session_id.as_deref() != row["sessionId"].as_str()
                            || !previous.tool_result
                        {
                            return None;
                        }
                        tool_result = Some(previous);
                        break;
                    }
                    parent = previous.parent.as_deref()?;
                }
            }
            let tool_result = tool_result?;
            (
                &attachment["prompt"],
                tool_result.prompt_id.clone()?,
                NotificationOrigin::Absorbed {
                    tool_result_at: tool_result.written?,
                },
            )
        };
    let content = content.as_str()?;
    if !notification_shaped(content) {
        return None;
    }
    Some(NotificationPrompt {
        prompt_id,
        text: content.to_owned(),
        origin,
    })
}
