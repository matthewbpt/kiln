//! The rows of a Claude Code session's transcript that say what no hook does.
//!
//! The transcript is an undocumented format, recorded here from Claude Code 2.1.358. It is read
//! only to fill the gaps the hooks leave ([`super::hooks::HookReader::transcript`]): whatever is
//! not understood is ignored, and then a turn only ends later, with the next prompt or the CLI.

use chrono::{DateTime, Utc};
use serde_json::Value;

/// A row Kiln has a use for.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Row {
    /// Claude's id for the prompt of the turn, as its hooks carry it.
    pub prompt_id: Option<String>,
    pub written: Option<DateTime<Utc>>,
    pub kind: RowKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowKind {
    /// The user stopped the turn: with Esc or Ctrl-C, or by refusing a permission.
    Interrupted,
    /// A person gave Claude a prompt, which its `UserPromptSubmit` hook reports before the row
    /// is written.
    Prompt,
}

/// Reads one line. `None`: nothing of use, or not understood.
pub(super) fn read(line: &[u8]) -> Option<Row> {
    let row: Value = serde_json::from_slice(line).ok()?;
    // A subagent's conversation, and what Claude notes for itself.
    if row["type"] != "user" || row["isSidechain"] == true || row["isMeta"] == true {
        return None;
    }
    let content = &row["message"]["content"];
    let kind = match row["origin"]["kind"].as_str() {
        // Commands (`/model`, `<command-name>`) run in the CLI, without a hook.
        Some("human") if !content.as_str().is_some_and(|text| text.starts_with('<')) => {
            RowKind::Prompt
        }
        // The same words typed by the user have an origin.
        None if content[0]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("[Request interrupted by user")) =>
        {
            RowKind::Interrupted
        }
        _ => return None,
    };
    Some(Row {
        prompt_id: row["promptId"].as_str().map(str::to_owned),
        written: row["timestamp"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc)),
        kind,
    })
}
