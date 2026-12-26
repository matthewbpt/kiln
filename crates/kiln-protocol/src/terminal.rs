//! Terminal RPC wire types (`packages/contracts/src/terminal.ts`): the inputs of `terminal.open`,
//! `.attach`, `.observe`, `.write`, `.resize`, `.clear`, `.close`, the session snapshot and the
//! attach/metadata stream events.
//!
//! Inputs validate on deserialization the way Effect Schema decodes them (ids are trimmed and
//! non-empty, the grid is bounded); a payload that fails is a defect, never a typed error.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

/// The terminal id a thread's first terminal gets (`DEFAULT_TERMINAL_ID`).
pub const DEFAULT_TERMINAL_ID: &str = "term-1";
/// The terminal of a thread that the server runs a program in itself (Kiln only). Clients attach
/// to it, type in it and resize it like any other, but only the server starts, restarts or
/// closes it.
pub const AGENT_TERMINAL_ID: &str = "agent";
/// Longest `data` one `terminal.write` carries, in UTF-16 code units.
pub const TERMINAL_WRITE_MAX_LENGTH: usize = 65_536;
pub const TERMINAL_BRACKETED_PASTE_START: &str = "\x1b[200~";
pub const TERMINAL_BRACKETED_PASTE_END: &str = "\x1b[201~";

fn check_trimmed(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("Expected a non-empty string".into());
    }
    Ok(trimmed.to_owned())
}

fn check_terminal_id(value: &str) -> Result<String, String> {
    let id = check_trimmed(value)?;
    if id.chars().count() > 128 {
        return Err("Expected a string at most 128 characters long".into());
    }
    Ok(id)
}

fn check_range(value: i64, min: i64, max: i64) -> Result<u16, String> {
    if value < min {
        return Err(format!("Expected a value greater than or equal to {min}"));
    }
    if value > max {
        return Err(format!("Expected a value less than or equal to {max}"));
    }
    Ok(value as u16)
}

fn trimmed_non_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check_trimmed(&String::deserialize(d)?).map_err(D::Error::custom)
}

fn terminal_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check_terminal_id(&String::deserialize(d)?).map_err(D::Error::custom)
}

fn opt_terminal_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|id| check_terminal_id(&id))
        .transpose()
        .map_err(D::Error::custom)
}

fn opt_trimmed<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|v| check_trimmed(&v))
        .transpose()
        .map_err(D::Error::custom)
}

fn nullable_trimmed<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Ok(Some(opt_trimmed(d)?))
}

fn cols<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    check_range(i64::deserialize(d)?, 1, 1000).map_err(D::Error::custom)
}

fn rows<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    check_range(i64::deserialize(d)?, 1, 500).map_err(D::Error::custom)
}

fn opt_cols<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    Option::<i64>::deserialize(d)?
        .map(|v| check_range(v, 1, 1000))
        .transpose()
        .map_err(D::Error::custom)
}

fn opt_rows<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    Option::<i64>::deserialize(d)?
        .map(|v| check_range(v, 1, 500))
        .transpose()
        .map_err(D::Error::custom)
}

fn env<'de, D: Deserializer<'de>>(d: D) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    let Some(map) = Option::<BTreeMap<String, String>>::deserialize(d)? else {
        return Ok(None);
    };
    if map.len() > 128 {
        return Err(D::Error::custom(
            "Expected an object with at most 128 properties",
        ));
    }
    for (key, value) in &map {
        let mut chars = key.chars();
        let valid = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            && key.len() <= 128;
        if !valid {
            return Err(D::Error::custom(format!("Invalid environment key {key:?}")));
        }
        if value.chars().count() > 8192 {
            return Err(D::Error::custom("Environment value is too long"));
        }
    }
    Ok(Some(map))
}

/// `terminal.open`: starts the terminal, or returns the running one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOpenInput {
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub thread_id: String,
    #[serde(deserialize_with = "terminal_id")]
    pub terminal_id: String,
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub cwd: String,
    #[serde(default, deserialize_with = "nullable_trimmed")]
    pub worktree_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "opt_cols")]
    pub cols: Option<u16>,
    #[serde(default, deserialize_with = "opt_rows")]
    pub rows: Option<u16>,
    #[serde(default, deserialize_with = "env")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub provider_instance_id: Option<String>,
    #[serde(default)]
    pub stop_on_settle: Option<bool>,
}

/// `terminal.observe`: a read-only view of an existing terminal.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalObserveInput {
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub thread_id: String,
    #[serde(deserialize_with = "terminal_id")]
    pub terminal_id: String,
    #[serde(default)]
    pub supports_snapshot_sequence_state: Option<bool>,
}

/// `terminal.attach`: opens the terminal if needed and streams it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAttachInput {
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub thread_id: String,
    #[serde(deserialize_with = "terminal_id")]
    pub terminal_id: String,
    #[serde(default)]
    pub supports_snapshot_sequence_state: Option<bool>,
    #[serde(default, deserialize_with = "opt_trimmed")]
    pub cwd: Option<String>,
    #[serde(default, deserialize_with = "nullable_trimmed")]
    pub worktree_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "opt_cols")]
    pub cols: Option<u16>,
    #[serde(default, deserialize_with = "opt_rows")]
    pub rows: Option<u16>,
    #[serde(default, deserialize_with = "env")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub provider_instance_id: Option<String>,
    #[serde(default)]
    pub stop_on_settle: Option<bool>,
    #[serde(default)]
    pub restart_if_not_running: Option<bool>,
    /// A resubscription: a terminal closed meanwhile stays closed.
    #[serde(default)]
    pub resume: Option<bool>,
    #[serde(default)]
    pub max_history_bytes: Option<u64>,
}

/// The phases of a write that spans several `terminal.write` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WritePhase {
    Start,
    Continue,
    End,
    Abort,
}

/// `terminal.write`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "WriteWire")]
pub struct TerminalWriteInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub data: String,
    pub bracketed_paste: Option<WritePhase>,
    pub plain_write: Option<WritePhase>,
    /// `data` holds one byte per UTF-16 code unit.
    pub binary: Option<bool>,
    /// A renderer's answer to a terminal query.
    pub reply: Option<bool>,
    /// Reject the write if the process that owns the paste has gone.
    pub expected_pid: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteWire {
    thread_id: String,
    terminal_id: String,
    data: String,
    #[serde(default)]
    bracketed_paste: Option<WritePhase>,
    #[serde(default)]
    plain_write: Option<WritePhase>,
    #[serde(default)]
    binary: Option<bool>,
    #[serde(default)]
    reply: Option<bool>,
    #[serde(default)]
    expected_pid: Option<u32>,
}

impl TryFrom<WriteWire> for TerminalWriteInput {
    type Error = String;

    /// The checks Effect runs on the whole struct once its fields decode.
    fn try_from(wire: WriteWire) -> Result<Self, String> {
        if wire.data.encode_utf16().count() > TERMINAL_WRITE_MAX_LENGTH {
            return Err(format!(
                "Expected a string at most {TERMINAL_WRITE_MAX_LENGTH} characters long"
            ));
        }
        if wire.expected_pid == Some(0) {
            return Err("Expected a value greater than 0".into());
        }
        if (wire.plain_write == Some(WritePhase::Abort)) != wire.data.is_empty() {
            return Err("Expected plainWrite abort exactly when data is empty".into());
        }
        Ok(TerminalWriteInput {
            thread_id: check_trimmed(&wire.thread_id)?,
            terminal_id: check_terminal_id(&wire.terminal_id)?,
            data: wire.data,
            bracketed_paste: wire.bracketed_paste,
            plain_write: wire.plain_write,
            binary: wire.binary,
            reply: wire.reply,
            expected_pid: wire.expected_pid,
        })
    }
}

impl TerminalWriteInput {
    /// The bytes the PTY receives.
    pub fn bytes(&self) -> Vec<u8> {
        if self.binary == Some(true) {
            self.data
                .encode_utf16()
                .map(|unit| (unit & 0xff) as u8)
                .collect()
        } else {
            self.data.clone().into_bytes()
        }
    }
}

/// `terminal.resize`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalResizeInput {
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub thread_id: String,
    #[serde(deserialize_with = "terminal_id")]
    pub terminal_id: String,
    #[serde(deserialize_with = "cols")]
    pub cols: u16,
    #[serde(deserialize_with = "rows")]
    pub rows: u16,
}

/// `terminal.clear`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalClearInput {
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub thread_id: String,
    #[serde(deserialize_with = "terminal_id")]
    pub terminal_id: String,
}

/// `terminal.close`: one terminal, or every terminal of the thread when `terminalId` is absent.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCloseInput {
    #[serde(deserialize_with = "trimmed_non_empty")]
    pub thread_id: String,
    #[serde(default, deserialize_with = "opt_terminal_id")]
    pub terminal_id: Option<String>,
    #[serde(default)]
    pub delete_history: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalSessionStatus {
    Starting,
    Running,
    Exited,
    Error,
}

/// What a client needs to draw a terminal: its process state and the output to replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionSnapshot {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: TerminalSessionStatus,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_conditional_writes: Option<bool>,
    pub history: String,
    /// Parser state of an unfinished prefix omitted after the replayable history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_sequence_state: Option<u32>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub label: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// The PTY grid every renderer of this terminal should draw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    /// Why the shell failed to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One terminal in `subscribeTerminalMetadata`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSummary {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: TerminalSessionStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub has_running_subprocess: bool,
    pub label: String,
    pub updated_at: String,
}

/// `subscribeTerminalMetadata` items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TerminalMetadataStreamEvent {
    #[serde(rename_all = "camelCase")]
    Snapshot {
        terminals: Vec<TerminalSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manager_id: Option<String>,
    },
    Upsert {
        terminal: TerminalSummary,
    },
    #[serde(rename_all = "camelCase")]
    Remove {
        thread_id: String,
        terminal_id: String,
    },
}

/// Items of `terminal.attach` / `terminal.observe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TerminalAttachStreamEvent {
    Snapshot {
        snapshot: TerminalSessionSnapshot,
    },
    #[serde(rename_all = "camelCase")]
    Output {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        data: String,
    },
    #[serde(rename_all = "camelCase")]
    Exited {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        exit_code: Option<i32>,
        exit_signal: Option<i32>,
    },
    #[serde(rename_all = "camelCase")]
    Closed {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    Cleared {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_control_sequence: Option<String>,
    },
    Restarted {
        snapshot: TerminalSessionSnapshot,
    },
    #[serde(rename_all = "camelCase")]
    Activity {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        has_running_subprocess: bool,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
    },
}

impl TerminalAttachStreamEvent {
    /// `(threadId, terminalId)` of the terminal this event is about.
    pub fn key(&self) -> (&str, &str) {
        match self {
            Self::Snapshot { snapshot } | Self::Restarted { snapshot } => {
                (&snapshot.thread_id, &snapshot.terminal_id)
            }
            Self::Output {
                thread_id,
                terminal_id,
                ..
            }
            | Self::Exited {
                thread_id,
                terminal_id,
                ..
            }
            | Self::Closed {
                thread_id,
                terminal_id,
                ..
            }
            | Self::Error {
                thread_id,
                terminal_id,
                ..
            }
            | Self::Cleared {
                thread_id,
                terminal_id,
                ..
            }
            | Self::Activity {
                thread_id,
                terminal_id,
                ..
            } => (thread_id, terminal_id),
        }
    }

    /// The per-terminal event counter, when the event carries one.
    pub fn sequence(&self) -> Option<u64> {
        match self {
            Self::Snapshot { snapshot } | Self::Restarted { snapshot } => snapshot.sequence,
            Self::Output { sequence, .. }
            | Self::Exited { sequence, .. }
            | Self::Closed { sequence, .. }
            | Self::Error { sequence, .. }
            | Self::Cleared { sequence, .. }
            | Self::Activity { sequence, .. } => *sequence,
        }
    }
}

/// The typed errors of the terminal methods (`TerminalError`), encoded with their `_tag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "_tag")]
pub enum TerminalError {
    #[error(
        "Terminal folder does not exist: {cwd}. Restore the folder at this path before retrying."
    )]
    TerminalCwdNotFoundError { cwd: String },
    #[error("Terminal cwd is not a directory: {cwd}")]
    TerminalCwdNotDirectoryError { cwd: String },
    #[error("Failed to access terminal cwd: {cwd}")]
    TerminalCwdStatError { cwd: String, cause: String },
    #[error("Unknown terminal thread: {thread_id}, terminal: {terminal_id}")]
    #[serde(rename_all = "camelCase")]
    TerminalSessionLookupError {
        thread_id: String,
        terminal_id: String,
    },
    #[error("Terminal is not running for thread: {thread_id}, terminal: {terminal_id}")]
    #[serde(rename_all = "camelCase")]
    TerminalNotRunningError {
        thread_id: String,
        terminal_id: String,
    },
    #[error("The terminal process changed")]
    TerminalProcessChangedError {},
    #[error(
        "Failed to write to terminal for thread: {thread_id}, terminal: {terminal_id}, PID: {terminal_pid}"
    )]
    #[serde(rename_all = "camelCase")]
    TerminalWriteError {
        thread_id: String,
        terminal_id: String,
        terminal_pid: u32,
        cause: String,
    },
    #[error(
        "Failed to resize terminal for thread: {thread_id}, terminal: {terminal_id}, PID: {terminal_pid} to {cols}x{rows}"
    )]
    #[serde(rename_all = "camelCase")]
    TerminalResizeError {
        thread_id: String,
        terminal_id: String,
        terminal_pid: u32,
        cols: u16,
        rows: u16,
        cause: String,
    },
    /// A client asked to open or close [`AGENT_TERMINAL_ID`]. Kiln only: T3's clients could not
    /// decode another error, so this one has no encoding and is sent as a defect with its text.
    #[error("This terminal runs the thread's agent. Only Kiln can start, restart or close it.")]
    #[serde(skip)]
    TerminalReserved,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn open_input_trims_ids_and_checks_the_grid() {
        let input: TerminalOpenInput = serde_json::from_value(json!({
            "threadId": " t-1 ", "terminalId": "term-1", "cwd": "/tmp", "cols": 80, "rows": 24,
            "worktreePath": null, "env": {"A_B": "1"},
        }))
        .unwrap();
        assert_eq!(input.thread_id, "t-1");
        assert_eq!(input.worktree_path, Some(None));
        assert_eq!(input.cols, Some(80));

        for bad in [
            json!({"threadId": "t", "terminalId": "x", "cwd": "/", "cols": 0}),
            json!({"threadId": "t", "terminalId": "x", "cwd": "/", "rows": 501}),
            json!({"threadId": "  ", "terminalId": "x", "cwd": "/"}),
            json!({"threadId": "t", "terminalId": "x", "cwd": "/", "env": {"1A": "x"}}),
        ] {
            assert!(serde_json::from_value::<TerminalOpenInput>(bad).is_err());
        }
    }

    #[test]
    fn write_input_enforces_the_abort_rule_and_decodes_binary() {
        let try_write = |value| serde_json::from_value::<TerminalWriteInput>(value);
        let write = |value| try_write(value).unwrap();
        let input = write(json!({"threadId": "t", "terminalId": "x", "data": "é", "binary": true}));
        assert_eq!(input.bytes(), vec![0xe9]);
        let utf8 = write(json!({"threadId": "t", "terminalId": "x", "data": "é"}));
        assert_eq!(utf8.bytes(), "é".as_bytes());
        assert!(
            try_write(
                json!({"threadId": "t", "terminalId": "x", "data": "x", "plainWrite": "abort"})
            )
            .is_err()
        );
        assert!(try_write(json!({"threadId": "t", "terminalId": "x", "data": ""})).is_err());
        assert!(
            try_write(
                json!({"threadId": "t", "terminalId": "x", "data": "", "plainWrite": "abort"})
            )
            .is_ok()
        );
    }

    #[test]
    fn events_serialize_like_t3() {
        let event = TerminalAttachStreamEvent::Output {
            thread_id: "t".into(),
            terminal_id: "x".into(),
            sequence: Some(3),
            data: "hi".into(),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({"type": "output", "threadId": "t", "terminalId": "x", "sequence": 3, "data": "hi"})
        );
        let error = TerminalError::TerminalSessionLookupError {
            thread_id: "t".into(),
            terminal_id: "x".into(),
        };
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({"_tag": "TerminalSessionLookupError", "threadId": "t", "terminalId": "x"})
        );
    }
}
